//! Line-in capture backends:
//! - **cpal** (feature `cpal`): CoreAudio on macOS, WASAPI/Pulse elsewhere — fast local loop
//! - **alsa** (feature `alsa`): Linux / Raspberry Pi hardware path
//! - **silence**: fallback when no audio feature or open fails
//!
//! Produces interleaved little-endian PCM and RMS dBFS for the signal gate
//! (same role as `i2s_capture` on ESP).

use crate::audio_devices::Combo;
use crate::config::Config;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    S16Le,
    #[cfg_attr(not(test), allow(dead_code))]
    S24Le3,
    S24LeMsbIn32,
    S32Le,
}

impl Container {
    pub fn bytes(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::S24Le3 => 3,
            Self::S24LeMsbIn32 | Self::S32Le => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits: u16,
    pub container: Container,
}

impl PcmFormat {
    pub fn capture(sample_rate: u32, channels: u16, bits: u16) -> Self {
        let (bits, container) = match bits {
            16 => (16, Container::S16Le),
            32 => (32, Container::S32Le),
            _ => (24, Container::S24LeMsbIn32),
        };
        Self { sample_rate, channels, bits, container }
    }

    pub fn frame_bytes(&self) -> usize {
        self.channels as usize * self.container.bytes()
    }

    fn pad(&self) -> u32 {
        self.container.bytes() as u32 * 8 - self.bits as u32
    }

    pub fn encode(&self, samples: &[i32]) -> Vec<u8> {
        let width = self.container.bytes();
        let mut out = Vec::with_capacity(samples.len() * width);
        for &s in samples {
            out.extend_from_slice(&(s << self.pad()).to_le_bytes()[..width]);
        }
        out
    }

    pub fn decode(&self, pcm: &[u8]) -> Vec<i32> {
        let width = self.container.bytes();
        pcm.chunks_exact(width)
            .map(|c| {
                let mut b = [0u8; 4];
                b[4 - width..].copy_from_slice(c);
                i32::from_le_bytes(b) >> (32 - self.bits as u32)
            })
            .collect()
    }

    pub fn rms_dbfs(&self, pcm: &[u8]) -> f64 {
        let samples = self.decode(pcm);
        if samples.is_empty() {
            return -120.0;
        }
        let full = (1u64 << (self.bits - 1)) as f64;
        let sum: f64 = samples.iter().map(|&s| (s as f64 / full).powi(2)).sum();
        let rms = (sum / samples.len() as f64).sqrt();
        if rms < 1e-12 {
            -120.0
        } else {
            20.0 * rms.log10()
        }
    }
}

/// One capture block: interleaved little-endian PCM.
#[derive(Clone, Debug)]
pub struct PcmBlock {
    pub samples: bytes::Bytes,
    pub format: PcmFormat,
    pub epoch: u64,
    pub first_frame: u64,
    /// Frames (per channel) in this block.
    pub frames: u32,
    pub rms_dbfs: f64,
}

impl PcmBlock {
    pub fn end_frame(&self) -> u64 {
        self.first_frame + self.frames as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub expected: Option<(u64, u64)>,
    pub resumed: (u64, u64),
}

#[derive(Debug)]
pub enum PcmEvent {
    Block(PcmBlock),
    Gap(Gap),
}

pub struct PcmSubscriber {
    rx: broadcast::Receiver<PcmBlock>,
    next: Option<(u64, u64)>,
    lagged: bool,
    pending: Option<PcmBlock>,
}

impl PcmSubscriber {
    fn accept(&mut self, block: PcmBlock) -> PcmEvent {
        let at = (block.epoch, block.first_frame);
        let expected = self.next.replace((block.epoch, block.end_frame()));
        if std::mem::take(&mut self.lagged) || expected.is_some_and(|e| e != at) {
            self.pending = Some(block);
            PcmEvent::Gap(Gap { expected, resumed: at })
        } else {
            PcmEvent::Block(block)
        }
    }

    pub async fn recv(&mut self) -> Option<PcmEvent> {
        if let Some(block) = self.pending.take() {
            return Some(PcmEvent::Block(block));
        }
        loop {
            match self.rx.recv().await {
                Ok(block) => return Some(self.accept(block)),
                Err(broadcast::error::RecvError::Lagged(_)) => self.lagged = true,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    pub fn try_recv(&mut self) -> Result<PcmEvent, broadcast::error::TryRecvError> {
        if let Some(block) = self.pending.take() {
            return Ok(PcmEvent::Block(block));
        }
        loop {
            match self.rx.try_recv() {
                Ok(block) => return Ok(self.accept(block)),
                Err(broadcast::error::TryRecvError::Lagged(_)) => self.lagged = true,
                Err(e) => return Err(e),
            }
        }
    }
}

#[derive(Clone)]
struct Publisher {
    tx: broadcast::Sender<PcmBlock>,
    last_rms: Arc<RwLock<f64>>,
    format: PcmFormat,
    epoch: u64,
    next_frame: u64,
}

impl Publisher {
    fn publish(&mut self, pcm: Vec<u8>) {
        let frames = pcm.len() / self.format.frame_bytes();
        if frames == 0 || !pcm.len().is_multiple_of(self.format.frame_bytes()) {
            tracing::error!(bytes = pcm.len(), "capture block is not frame aligned; restarting epoch");
            self.restart();
            return;
        }
        let rms = self.format.rms_dbfs(&pcm);
        *self.last_rms.write() = rms;
        let block = PcmBlock {
            samples: pcm.into(),
            format: self.format,
            epoch: self.epoch,
            first_frame: self.next_frame,
            frames: frames as u32,
            rms_dbfs: rms,
        };
        self.next_frame = block.end_frame();
        let _ = self.tx.send(block);
    }

    fn restart(&mut self) {
        self.epoch += 1;
        self.next_frame = 0;
    }
}

#[derive(Clone)]
pub struct CaptureHandle {
    pub tx: broadcast::Sender<PcmBlock>,
    pub last_rms_dbfs: Arc<RwLock<f64>>,
    pub running: Arc<AtomicBool>,
    pub backend: Arc<RwLock<&'static str>>,
    pub negotiated: Arc<RwLock<Option<Combo>>>,
}

impl CaptureHandle {
    pub fn subscribe(&self) -> PcmSubscriber {
        PcmSubscriber { rx: self.tx.subscribe(), next: None, lagged: false, pending: None }
    }

    pub fn rms_dbfs(&self) -> f64 {
        *self.last_rms_dbfs.read()
    }

    pub fn backend(&self) -> &'static str {
        *self.backend.read()
    }

    pub fn negotiated(&self) -> Option<Combo> {
        self.negotiated.read().clone()
    }
}

pub fn start(cfg: &Config) -> CaptureHandle {
    let (tx, _) = broadcast::channel(64);
    let last_rms_dbfs = Arc::new(RwLock::new(-120.0));
    let running = Arc::new(AtomicBool::new(true));
    let backend = Arc::new(RwLock::new("starting"));
    let negotiated = Arc::new(RwLock::new(None));

    let handle = CaptureHandle {
        tx: tx.clone(),
        last_rms_dbfs: last_rms_dbfs.clone(),
        running: running.clone(),
        backend: backend.clone(),
        negotiated: negotiated.clone(),
    };

    let mut publisher = Publisher {
        tx,
        last_rms: last_rms_dbfs,
        format: PcmFormat::capture(cfg.sample_rate, cfg.channels, cfg.bits),
        epoch: 0,
        next_frame: 0,
    };
    // Used by ALSA path; kept in scope for all targets so macOS cpal builds stay clean.
    #[cfg_attr(
        not(all(feature = "alsa", target_os = "linux")),
        allow(unused_variables)
    )]
    let (capture_gain_db, negotiated) = (cfg.capture_gain_db, negotiated);
    let device = cfg.capture_device.clone();

    std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            // Prefer ALSA on Linux when enabled (Pi shipping path).
            #[cfg(all(feature = "alsa", target_os = "linux"))]
            {
                // Label before the blocking read loop so /api/status shows "alsa"
                // while capture is live (run_alsa only returns on stop/error).
                *backend.write() = "alsa";
                match run_alsa(&device, capture_gain_db, &mut publisher, &running, &negotiated) {
                    Ok(()) => return,
                    Err(e) => {
                        tracing::error!(error = %e, "ALSA capture failed; trying next backend");
                        *backend.write() = "starting";
                        *negotiated.write() = None;
                        publisher.restart();
                    }
                }
            }

            // cpal: CoreAudio (macOS), etc.
            #[cfg(feature = "cpal")]
            {
                match run_cpal(&device, publisher.clone(), &running) {
                    Ok(()) => {
                        *backend.write() = "cpal";
                        return;
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "cpal capture failed; falling back to silence");
                        publisher.restart();
                    }
                }
            }

            #[cfg(not(any(feature = "cpal", feature = "alsa")))]
            {
                let _ = device;
                tracing::info!(
                    "capture: silence (build with --features cpal on macOS, or --features alsa on Linux)"
                );
            }
            #[cfg(any(feature = "cpal", feature = "alsa"))]
            {
                let _ = device;
            }

            *backend.write() = "silence";
            run_silence(&mut publisher, &running);
        })
        .expect("spawn capture thread");

    // Give the thread a moment to set backend label for /api/status.
    std::thread::sleep(Duration::from_millis(50));
    handle
}

fn frames_per_block(sample_rate: u32) -> u32 {
    // ~10 ms blocks
    (sample_rate / 100).max(48)
}

fn run_silence(publisher: &mut Publisher, running: &Arc<AtomicBool>) {
    let format = publisher.format;
    let frames = frames_per_block(format.sample_rate);
    let block_bytes = frames as usize * format.frame_bytes();
    let period = Duration::from_secs_f64(frames as f64 / format.sample_rate as f64);

    tracing::info!(?format, "capture: silence generator");
    while running.load(Ordering::Relaxed) {
        publisher.publish(vec![0u8; block_bytes]);
        std::thread::sleep(period);
    }
}

// -------------------- cpal (macOS CoreAudio / portable) --------------------

#[cfg(feature = "cpal")]
fn run_cpal(
    device_hint: &str,
    publisher: Publisher,
    running: &Arc<AtomicBool>,
) -> anyhow::Result<()> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, StreamConfig};

    let host = cpal::default_host();
    let device = if device_hint.is_empty() || device_hint == "default" {
        host.default_input_device()
            .ok_or_else(|| anyhow::anyhow!("no default input device (CoreAudio/cpal)"))?
    } else {
        host.input_devices()?
            .find(|d| {
                d.name()
                    .map(|n| n.to_ascii_lowercase().contains(&device_hint.to_ascii_lowercase()))
                    .unwrap_or(false)
            })
            .ok_or_else(|| anyhow::anyhow!("no input device matching '{device_hint}'"))?
    };

    let name = device.name().unwrap_or_else(|_| "unknown".into());
    let supported = device.default_input_config()?;
    tracing::info!(
        device = %name,
        hint = device_hint,
        default_rate = supported.sample_rate().0,
        default_channels = supported.channels(),
        default_format = ?supported.sample_format(),
        "cpal: opening input (CoreAudio on macOS)"
    );

    let format = publisher.format;
    let config = StreamConfig {
        channels: format.channels,
        sample_rate: cpal::SampleRate(format.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let stream = match supported.sample_format() {
        SampleFormat::F32 => cpal_input(&device, &config, publisher, running, |s: f32, bits| {
            (s.clamp(-1.0, 1.0) as f64 * ((1i64 << (bits - 1)) - 1) as f64).round() as i32
        })?,
        SampleFormat::I16 => cpal_input(&device, &config, publisher, running, |s: i16, bits| {
            (s as i32) << (bits - 16)
        })?,
        other => {
            anyhow::bail!("unsupported cpal sample format: {other:?}");
        }
    };

    stream.play()?;
    tracing::info!("cpal capture running");
    while running.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(stream);
    Ok(())
}

#[cfg(feature = "cpal")]
fn cpal_input<T: cpal::SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut publisher: Publisher,
    running: &Arc<AtomicBool>,
    convert: fn(T, u16) -> i32,
) -> anyhow::Result<cpal::Stream> {
    use cpal::traits::DeviceTrait;

    let format = publisher.format;
    // Buffer accumulate to ~10 ms blocks.
    let need = frames_per_block(format.sample_rate) as usize * format.channels as usize;
    let mut buf = Vec::<i32>::with_capacity(need * 2);
    let run = running.clone();
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            if !run.load(Ordering::Relaxed) {
                return;
            }
            buf.extend(data.iter().map(|&s| convert(s, format.bits)));
            while buf.len() >= need {
                let pcm = format.encode(&buf[..need]);
                buf.drain(..need);
                publisher.publish(pcm);
            }
        },
        |e| tracing::error!(error = %e, "cpal stream error"),
        None,
    )?)
}

// -------------------- ALSA (Linux / Pi) --------------------

#[cfg(feature = "alsa")]
fn run_alsa(
    device: &str,
    gain_db: f64,
    publisher: &mut Publisher,
    running: &Arc<AtomicBool>,
    negotiated_out: &RwLock<Option<Combo>>,
) -> anyhow::Result<()> {
    use alsa::pcm::{Access, Format, HwParams, PCM};
    use alsa::{Direction, ValueOr};

    let format = publisher.format;
    // bcm2835 I2S: use S32_LE for 24/32-bit (left-justified 24 in 32-bit slots).
    // S24_3LE is unavailable; S24_LE packing is ambiguous on this link.
    let alsa_format = match format.container {
        Container::S16Le => Format::s16(),
        _ => Format::s32(),
    };
    let pcm = PCM::new(device, Direction::Capture, false)?;
    {
        let hwp = HwParams::any(&pcm)?;
        hwp.set_channels(format.channels as u32)?;
        hwp.set_rate(format.sample_rate, ValueOr::Nearest)?;
        hwp.set_format(alsa_format)?;
        hwp.set_access(Access::RWInterleaved)?;
        pcm.hw_params(&hwp)?;
    }
    {
        let hwp = pcm.hw_params_current()?;
        let negotiated = (hwp.get_rate()?, hwp.get_channels()?, hwp.get_format()?);
        let requested = (format.sample_rate, format.channels as u32, alsa_format);
        anyhow::ensure!(
            negotiated == requested,
            "ALSA negotiated {negotiated:?} instead of {requested:?}"
        );
        let name = if negotiated.2 == Format::s16() { "S16_LE" } else { "S32_LE" };
        *negotiated_out.write() = Some(Combo { rate: negotiated.0, channels: negotiated.1, bits: format.bits as u32, format: name });
    }
    pcm.prepare()?;

    let frames = frames_per_block(format.sample_rate);
    let mut buf = vec![0u8; frames as usize * format.frame_bytes()];
    let io = pcm.io_bytes();
    let gain = if gain_db.abs() < 0.01 {
        1.0
    } else {
        10f64.powf(gain_db / 20.0)
    };

    tracing::info!(device, ?format, gain_db, "ALSA capture started");

    while running.load(Ordering::Relaxed) {
        match io.readi(&mut buf) {
            Ok(n) if n > 0 => {
                let used = n * format.frame_bytes();
                if (gain - 1.0).abs() > 1e-6 {
                    apply_gain_inplace(&mut buf[..used], &format, gain);
                }
                publisher.publish(buf[..used].to_vec());
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "ALSA read error; re-prepare");
                publisher.restart();
                let _ = pcm.prepare();
            }
        }
    }
    Ok(())
}

/// Scale interleaved PCM in place. Clamps to full-scale to avoid wrap distortion.
#[cfg(feature = "alsa")]
fn apply_gain_inplace(pcm: &mut [u8], format: &PcmFormat, gain: f64) {
    let max = ((1i64 << (format.bits - 1)) - 1) as f64;
    let scaled: Vec<i32> = format
        .decode(pcm)
        .iter()
        .map(|&s| (s as f64 * gain).round().clamp(-max - 1.0, max) as i32)
        .collect();
    pcm.copy_from_slice(&format.encode(&scaled));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publisher(format: PcmFormat, capacity: usize) -> Publisher {
        let (tx, _) = broadcast::channel(capacity);
        Publisher { tx, last_rms: Arc::new(RwLock::new(-120.0)), format, epoch: 0, next_frame: 0 }
    }

    fn handle(p: &Publisher) -> CaptureHandle {
        CaptureHandle {
            tx: p.tx.clone(),
            last_rms_dbfs: p.last_rms.clone(),
            running: Arc::new(AtomicBool::new(true)),
            backend: Arc::new(RwLock::new("test")),
            negotiated: Default::default(),
        }
    }

    fn block(event: PcmEvent) -> PcmBlock {
        match event {
            PcmEvent::Block(b) => b,
            PcmEvent::Gap(g) => panic!("unexpected gap {g:?}"),
        }
    }

    #[test]
    fn extreme_vectors_round_trip_in_every_container() {
        let cases = [
            (16, Container::S16Le, vec![0x00, 0x80], vec![0xff, 0x7f]),
            (24, Container::S24Le3, vec![0x00, 0x00, 0x80], vec![0xff, 0xff, 0x7f]),
            (24, Container::S24LeMsbIn32, vec![0x00, 0x00, 0x00, 0x80], vec![0x00, 0xff, 0xff, 0x7f]),
        ];
        for (bits, container, min_bytes, max_bytes) in cases {
            let format = PcmFormat { sample_rate: 48_000, channels: 2, bits, container };
            let (min, max) = (-(1i32 << (bits - 1)), (1i32 << (bits - 1)) - 1);
            let samples = vec![min, max, max, min, 0, -1, 1, min + 1, max - 1, 0];
            let pcm = format.encode(&samples);
            assert_eq!(pcm.len(), samples.len() / 2 * format.frame_bytes(), "{container:?}");
            assert_eq!(&pcm[..container.bytes()], &min_bytes[..], "{container:?}");
            assert_eq!(&pcm[container.bytes()..2 * container.bytes()], &max_bytes[..], "{container:?}");
            assert_eq!(format.decode(&pcm), samples, "{container:?}");
            assert!(format.rms_dbfs(&format.encode(&[min, min])).abs() < 1e-9, "{container:?}");
        }
        assert_eq!(PcmFormat::capture(48_000, 2, 24).container, Container::S24LeMsbIn32);
        assert_eq!(PcmFormat::capture(48_000, 2, 16).container, Container::S16Le);
    }

    #[test]
    fn frame_positions_follow_frames_at_every_rate() {
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let format = PcmFormat::capture(rate, 2, 24);
            let mut p = publisher(format, 64);
            let mut sub = handle(&p).subscribe();
            let sizes = [frames_per_block(rate), 1, 7, frames_per_block(rate) * 3];
            let mut expected = 0u64;
            for frames in sizes {
                p.publish(vec![0u8; frames as usize * format.frame_bytes()]);
                let b = block(sub.try_recv().unwrap());
                assert_eq!((b.epoch, b.first_frame, b.frames, b.format), (0, expected, frames, format), "{rate}");
                expected = b.end_frame();
            }
            assert_eq!(expected, sizes.iter().map(|&f| f as u64).sum::<u64>());
        }
    }

    #[test]
    fn restart_and_misaligned_blocks_are_gaps_for_every_subscriber() {
        let format = PcmFormat::capture(48_000, 2, 16);
        let mut p = publisher(format, 64);
        let h = handle(&p);
        let mut subs = [h.subscribe(), h.subscribe()];
        p.publish(vec![0u8; 480 * 4]);
        p.restart();
        p.publish(vec![0u8; 480 * 4]);
        p.publish(vec![0u8; 3]);
        p.publish(vec![0u8; 480 * 4]);
        for sub in &mut subs {
            assert_eq!(block(sub.try_recv().unwrap()).first_frame, 0);
            assert!(matches!(sub.try_recv().unwrap(), PcmEvent::Gap(Gap { expected: Some((0, 480)), resumed: (1, 0) })));
            assert_eq!(block(sub.try_recv().unwrap()).epoch, 1);
            assert!(matches!(sub.try_recv().unwrap(), PcmEvent::Gap(Gap { expected: Some((1, 480)), resumed: (2, 0) })));
            assert_eq!(block(sub.try_recv().unwrap()).epoch, 2);
            assert!(sub.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn lagging_subscriber_sees_gap_instead_of_spliced_audio() {
        let format = PcmFormat::capture(48_000, 2, 16);
        let mut p = publisher(format, 2);
        let mut sub = handle(&p).subscribe();
        for _ in 0..5 {
            p.publish(vec![0u8; 480 * 4]);
        }
        match sub.recv().await.unwrap() {
            PcmEvent::Gap(gap) => assert_eq!(gap, Gap { expected: None, resumed: (0, 3 * 480) }),
            PcmEvent::Block(b) => panic!("lag hidden; got block at {}", b.first_frame),
        }
        assert_eq!(block(sub.recv().await.unwrap()).first_frame, 3 * 480);
        assert_eq!(block(sub.recv().await.unwrap()).first_frame, 4 * 480);
        for _ in 0..4 {
            p.publish(vec![0u8; 480 * 4]);
        }
        match sub.recv().await.unwrap() {
            PcmEvent::Gap(gap) => assert_eq!(gap, Gap { expected: Some((0, 5 * 480)), resumed: (0, 7 * 480) }),
            PcmEvent::Block(b) => panic!("lag hidden; got block at {}", b.first_frame),
        }
    }
}
