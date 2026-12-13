use crate::capture::{PcmEvent, PcmSubscriber};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;

pub const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
pub const CHANNELS: [u32; 2] = [1, 2];
pub const FORMATS: [&str; 4] = ["S32_LE", "S24_LE", "S24_3LE", "S16_LE"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Combo { pub rate: u32, pub channels: u32, pub bits: u32, pub format: &'static str }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card { pub index: i32, pub id: String, pub name: String }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pcm { pub device: u32, pub name: String, pub capture: bool }

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Control {
    pub kind: &'static str,
    pub name: String,
    pub index: u32,
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub channels: u32,
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub unit: &'static str,
    pub db: Option<(f64, f64)>,
    pub items: Vec<String>,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(not(all(feature = "alsa", target_os = "linux")), allow(dead_code))]
pub enum Status { Available, Busy, Unavailable }

pub trait Alsa {
    fn cards(&self) -> Vec<Card>;
    fn pcms(&self, card: &Card) -> Vec<Pcm>;
    fn probe(&self, id: &str, wants: &[Combo]) -> Result<Vec<Option<Combo>>, Status>;
    fn controls(&self, card: &Card) -> Vec<Control>;
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CaptureDevice {
    pub id: String,
    pub card: String,
    pub device: u32,
    pub name: String,
    pub status: Status,
    pub active: bool,
    pub formats: Vec<Combo>,
    pub default: Option<Combo>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CardControls { pub card: String, pub name: String, pub index: i32, pub controls: Vec<Control> }

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Inventory { pub configured: String, pub active: Option<String>, pub negotiated: Option<Combo>, pub capture: Vec<CaptureDevice>, pub cards: Vec<CardControls> }

pub fn stable_id(card: &Card, device: u32) -> String { format!("hw:CARD={},DEV={device}", card.id) }

pub fn resolve(cards: &[Card], spec: &str) -> Option<String> {
    let args = spec.strip_prefix("hw:").or_else(|| spec.strip_prefix("plughw:"))?;
    let mut parts = args.split(',').map(|p| p.split_once('=').map_or(p, |(_, v)| v));
    let card = parts.next().filter(|c| !c.is_empty())?;
    let device = parts.next().map_or(Some(0), |d| d.parse().ok())?;
    let card = cards.iter().find(|c| c.id == card).or_else(|| cards.iter().find(|c| c.index.to_string() == card))?;
    Some(stable_id(card, device))
}

fn wanted() -> Vec<Combo> {
    RATES.iter().flat_map(|&rate| CHANNELS.iter().flat_map(move |&channels| FORMATS.map(|format| Combo { rate, channels, bits: 0, format }))).collect()
}

fn classify(mut c: Control) -> Option<Control> {
    let n = c.name.to_ascii_lowercase();
    c.kind = match c.ty {
        _ if n.contains("bias") => "mic_bias",
        "enumerated" if ["input", "source", "mux", "select"].iter().any(|k| n.contains(k)) => "input_routing",
        "boolean" if n.contains("capture switch") || n.contains("playback switch") => "mute",
        "integer" if n.contains("playback volume") => "dac_volume",
        "integer" if ["capture", "pga", "gain", "adc"].iter().any(|k| n.contains(k)) => "gain",
        _ => return None,
    };
    c.unit = if c.db.is_some() { "dB" } else { [("boolean", "switch"), ("enumerated", "item")].iter().find(|t| t.0 == c.ty).map_or("step", |t| t.1) };
    Some(c)
}

pub fn inventory(alsa: &dyn Alsa, known: &mut HashMap<String, Vec<Combo>>, configured: &str, negotiated: Option<Combo>) -> Inventory {
    let cards = alsa.cards();
    let active = resolve(&cards, configured);
    let wants = wanted();
    let mut capture = Vec::new();
    for card in &cards {
        for pcm in alsa.pcms(card).into_iter().filter(|p| p.capture) {
            let id = stable_id(card, pcm.device);
            let (status, formats) = match alsa.probe(&id, &wants) {
                Ok(got) => {
                    let formats: Vec<Combo> = wants.iter().zip(got).filter_map(|(w, g)| g.filter(|g| (g.rate, g.channels, g.format) == (w.rate, w.channels, w.format))).collect();
                    known.insert(id.clone(), formats.clone());
                    (Status::Available, formats)
                }
                Err(Status::Busy) => (Status::Busy, known.get(&id).cloned().unwrap_or_default()),
                Err(s) => (s, Vec::new()),
            };
            let default = formats.iter().find(|c| (c.rate, c.channels, c.bits) == (48_000, 2, 24)).cloned();
            let active = active.as_deref() == Some(id.as_str());
            capture.push(CaptureDevice { id, card: card.id.clone(), device: pcm.device, name: pcm.name, status, active, formats, default });
        }
    }
    let cards = cards.iter().map(|c| CardControls { card: c.id.clone(), name: c.name.clone(), index: c.index, controls: alsa.controls(c).into_iter().filter_map(classify).collect() }).collect();
    Inventory { configured: configured.into(), active, negotiated, capture, cards }
}

static KNOWN: Mutex<Option<HashMap<String, Vec<Combo>>>> = Mutex::new(None);

pub fn system_inventory(configured: &str, negotiated: Option<Combo>) -> Inventory {
    let mut known = KNOWN.lock();
    inventory(&sys::System, known.get_or_insert_with(HashMap::new), configured, negotiated)
}

pub fn system_resolve(spec: &str) -> Option<String> {
    resolve(&sys::System.cards(), spec)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Level { pub frames: u64, pub peak_dbfs: f64, pub rms_dbfs: f64, pub clipped: u64, pub gaps: u32 }

fn dbfs(x: f64) -> f64 { if x < 1e-12 { -120.0 } else { (20.0 * x.log10()).max(-120.0) } }

pub async fn measure(sub: &mut PcmSubscriber, window: Duration) -> Level {
    let deadline = tokio::time::Instant::now() + window;
    let (mut frames, mut gaps, mut clipped, mut peak, mut sum, mut n) = (0u64, 0u32, 0u64, 0f64, 0f64, 0u64);
    while let Ok(Some(event)) = tokio::time::timeout_at(deadline, sub.recv()).await {
        let PcmEvent::Block(block) = event else {
            gaps += 1;
            continue;
        };
        let full = (1i64 << (block.format.bits - 1)) as f64;
        for s in block.format.decode(&block.samples) {
            let v = (s as f64 / full).abs();
            clipped += (v >= (full - 1.0) / full) as u64;
            peak = peak.max(v);
            sum += v * v;
            n += 1;
        }
        frames += block.frames as u64;
    }
    let rms = if n == 0 { 0.0 } else { (sum / n as f64).sqrt() };
    Level { frames, peak_dbfs: dbfs(peak), rms_dbfs: dbfs(rms), clipped, gaps }
}

#[cfg(not(all(feature = "alsa", target_os = "linux")))]
mod sys {
    use super::*;

    pub struct System;

    impl Alsa for System {
        fn cards(&self) -> Vec<Card> { Vec::new() }
        fn pcms(&self, _: &Card) -> Vec<Pcm> { Vec::new() }
        fn probe(&self, _: &str, _: &[Combo]) -> Result<Vec<Option<Combo>>, Status> { Err(Status::Unavailable) }
        fn controls(&self, _: &Card) -> Vec<Control> { Vec::new() }
    }
}

#[cfg(all(feature = "alsa", target_os = "linux"))]
mod sys {
    use super::*;
    use alsa_sys as a;
    use std::ffi::{c_char, CStr, CString};
    use std::ptr::null_mut;

    pub struct System;

    const CODES: [(&str, a::snd_pcm_format_t); 4] = [("S32_LE", a::SND_PCM_FORMAT_S32_LE), ("S24_LE", a::SND_PCM_FORMAT_S24_LE), ("S24_3LE", a::SND_PCM_FORMAT_S24_3LE), ("S16_LE", a::SND_PCM_FORMAT_S16_LE)];

    fn text(p: *const c_char) -> String {
        if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    }

    struct Ctl(*mut a::snd_ctl_t);

    impl Drop for Ctl {
        fn drop(&mut self) { unsafe { a::snd_ctl_close(self.0) }; }
    }

    fn ctl(index: i32) -> Option<Ctl> {
        let name = CString::new(format!("hw:{index}")).ok()?;
        let mut c = null_mut();
        (unsafe { a::snd_ctl_open(&mut c, name.as_ptr(), 0) } == 0).then_some(Ctl(c))
    }

    impl Alsa for System {
        fn cards(&self) -> Vec<Card> {
            let (mut out, mut index) = (Vec::new(), -1);
            while unsafe { a::snd_card_next(&mut index) } == 0 && index >= 0 {
                let Some(c) = ctl(index) else { continue };
                unsafe {
                    let mut info = null_mut();
                    a::snd_ctl_card_info_malloc(&mut info);
                    if a::snd_ctl_card_info(c.0, info) == 0 {
                        out.push(Card { index, id: text(a::snd_ctl_card_info_get_id(info)), name: text(a::snd_ctl_card_info_get_name(info)) });
                    }
                    a::snd_ctl_card_info_free(info);
                }
            }
            out
        }

        fn pcms(&self, card: &Card) -> Vec<Pcm> {
            let (mut out, mut device) = (Vec::new(), -1);
            let Some(c) = ctl(card.index) else { return out };
            unsafe {
                let mut info = null_mut();
                a::snd_pcm_info_malloc(&mut info);
                while a::snd_ctl_pcm_next_device(c.0, &mut device) == 0 && device >= 0 {
                    a::snd_pcm_info_set_device(info, device as u32);
                    a::snd_pcm_info_set_subdevice(info, 0);
                    a::snd_pcm_info_set_stream(info, a::SND_PCM_STREAM_CAPTURE);
                    let capture = a::snd_ctl_pcm_info(c.0, info) == 0;
                    out.push(Pcm { device: device as u32, name: text(a::snd_pcm_info_get_name(info)), capture });
                }
                a::snd_pcm_info_free(info);
            }
            out
        }

        fn probe(&self, id: &str, wants: &[Combo]) -> Result<Vec<Option<Combo>>, Status> {
            let name = CString::new(id).map_err(|_| Status::Unavailable)?;
            let mut pcm = null_mut();
            match unsafe { a::snd_pcm_open(&mut pcm, name.as_ptr(), a::SND_PCM_STREAM_CAPTURE, 1) } {
                0 => {}
                rc if rc == -libc::EBUSY => return Err(Status::Busy),
                _ => return Err(Status::Unavailable),
            }
            unsafe {
                let mut hw = null_mut();
                a::snd_pcm_hw_params_malloc(&mut hw);
                let out = wants.iter().map(|w| {
                        let code = CODES.iter().find(|(n, _)| *n == w.format)?.1;
                        let set = a::snd_pcm_hw_params_any(pcm, hw) >= 0
                            && a::snd_pcm_hw_params_set_access(pcm, hw, a::SND_PCM_ACCESS_RW_INTERLEAVED) == 0
                            && a::snd_pcm_hw_params_set_format(pcm, hw, code) == 0
                            && a::snd_pcm_hw_params_set_channels(pcm, hw, w.channels) == 0
                            && a::snd_pcm_hw_params_set_rate(pcm, hw, w.rate, 0) == 0
                            && a::snd_pcm_hw_params(pcm, hw) == 0;
                        if !set {
                            return None;
                        }
                        let (mut rate, mut dir, mut channels, mut format) = (0, 0, 0, 0);
                        a::snd_pcm_hw_params_get_rate(hw, &mut rate, &mut dir);
                        a::snd_pcm_hw_params_get_channels(hw, &mut channels);
                        a::snd_pcm_hw_params_get_format(hw, &mut format);
                        let bits = a::snd_pcm_hw_params_get_sbits(hw);
                        a::snd_pcm_hw_free(pcm);
                        let format = CODES.iter().find(|(_, c)| *c == format)?.0;
                        Some(Combo { rate, channels, bits: bits.max(0) as u32, format })
                    }).collect();
                a::snd_pcm_hw_params_free(hw);
                a::snd_pcm_close(pcm);
                Ok(out)
            }
        }

        fn controls(&self, card: &Card) -> Vec<Control> {
            let mut out = Vec::new();
            let Some(c) = ctl(card.index) else { return out };
            unsafe {
                let (mut list, mut id, mut info) = (null_mut(), null_mut(), null_mut());
                a::snd_ctl_elem_list_malloc(&mut list);
                a::snd_ctl_elem_id_malloc(&mut id);
                a::snd_ctl_elem_info_malloc(&mut info);
                if a::snd_ctl_elem_list(c.0, list) == 0 && a::snd_ctl_elem_list_alloc_space(list, a::snd_ctl_elem_list_get_count(list)) == 0 && a::snd_ctl_elem_list(c.0, list) == 0 {
                    for i in 0..a::snd_ctl_elem_list_get_used(list) {
                        a::snd_ctl_elem_list_get_id(list, i, id);
                        a::snd_ctl_elem_info_set_id(info, id);
                        if a::snd_ctl_elem_id_get_interface(id) != a::SND_CTL_ELEM_IFACE_MIXER || a::snd_ctl_elem_info(c.0, info) < 0 {
                            continue;
                        }
                        let types = [(a::SND_CTL_ELEM_TYPE_INTEGER, "integer"), (a::SND_CTL_ELEM_TYPE_BOOLEAN, "boolean"), (a::SND_CTL_ELEM_TYPE_ENUMERATED, "enumerated")];
                        let Some(&(_, ty)) = types.iter().find(|t| t.0 == a::snd_ctl_elem_info_get_type(info)) else { continue };
                        let (writable, channels) = (a::snd_ctl_elem_info_is_writable(info) != 0, a::snd_ctl_elem_info_get_count(info));
                        let (mut lo, mut hi) = (0, 0);
                        let db = (ty == "integer" && a::snd_ctl_get_dB_range(c.0, id, &mut lo, &mut hi) == 0).then(|| (lo as f64 / 100.0, hi as f64 / 100.0));
                        let (mut min, mut max, step) = match ty {
                            "integer" => (a::snd_ctl_elem_info_get_min(info) as i64, a::snd_ctl_elem_info_get_max(info) as i64, (a::snd_ctl_elem_info_get_step(info) as i64).max(1)),
                            _ => (0, 1, 1),
                        };
                        let mut items = Vec::new();
                        if ty == "enumerated" {
                            for k in 0..a::snd_ctl_elem_info_get_items(info) {
                                a::snd_ctl_elem_info_set_item(info, k);
                                if a::snd_ctl_elem_info(c.0, info) == 0 {
                                    items.push(text(a::snd_ctl_elem_info_get_item_name(info)));
                                }
                            }
                            (min, max) = (0, items.len() as i64 - 1);
                        }
                        let name = text(a::snd_ctl_elem_id_get_name(id));
                        out.push(Control { kind: "", name, index: a::snd_ctl_elem_id_get_index(id), ty, channels, min, max, step, unit: "", db, items, writable });
                    }
                }
                a::snd_ctl_elem_list_free_space(list);
                a::snd_ctl_elem_list_free(list);
                a::snd_ctl_elem_id_free(id);
                a::snd_ctl_elem_info_free(info);
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureHandle, PcmBlock, PcmFormat};
    use parking_lot::RwLock;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[derive(Default)]
    struct Fake {
        cards: Vec<(Card, bool, Vec<Control>)>,
        hw: HashMap<String, Result<Vec<Combo>, Status>>,
    }

    impl Fake {
        fn card(mut self, index: i32, id: &str, capture: bool, controls: Vec<Control>) -> Self {
            self.cards.push((Card { index, id: id.into(), name: "USB Audio Device".into() }, capture, controls));
            self
        }
        fn hw(mut self, id: &str, hw: Result<Vec<Combo>, Status>) -> Self {
            self.hw.insert(id.into(), hw);
            self
        }
        fn find(&self, card: &Card) -> &(Card, bool, Vec<Control>) {
            self.cards.iter().find(|c| c.0 == *card).unwrap()
        }
    }

    impl Alsa for Fake {
        fn cards(&self) -> Vec<Card> { self.cards.iter().map(|c| c.0.clone()).collect() }
        fn pcms(&self, card: &Card) -> Vec<Pcm> { vec![Pcm { device: 0, name: "pcm0".into(), capture: self.find(card).1 }] }
        fn controls(&self, card: &Card) -> Vec<Control> { self.find(card).2.clone() }
        fn probe(&self, id: &str, wants: &[Combo]) -> Result<Vec<Option<Combo>>, Status> {
            let hw = self.hw.get(id).cloned().unwrap_or(Err(Status::Unavailable))?;
            Ok(wants.iter().map(|w| hw.iter().find(|h| (h.rate, h.channels) == (w.rate, w.channels) && (h.format == w.format || h.format == "S16_LE")).cloned()).collect())
        }
    }

    fn combo(rate: u32, channels: u32, bits: u32, format: &'static str) -> Combo {
        Combo { rate, channels, bits, format }
    }

    fn control(name: &str, ty: &'static str, db: Option<(f64, f64)>, writable: bool) -> Control {
        Control { kind: "", name: name.into(), index: 0, ty, channels: 2, min: 0, max: 104, step: 1, unit: "", db, items: vec![], writable }
    }

    fn hifiberry() -> Vec<Combo> {
        vec![combo(48_000, 2, 24, "S32_LE"), combo(96_000, 2, 24, "S32_LE"), combo(192_000, 2, 24, "S32_LE")]
    }

    fn cards(swapped: bool) -> Fake {
        let (a, b) = if swapped { (1, 0) } else { (0, 1) };
        let ctl = vec![control("ADC Capture Volume", "integer", Some((-12.0, 40.0)), true), control("Digital Playback Volume", "integer", Some((-103.5, 0.0)), true), control("PCM Capture Switch", "boolean", None, false), control("Deemphasis Switch", "boolean", None, true)];
        Fake::default()
            .card(a, "sndrpihifiberry", true, ctl)
            .card(b, "Device", true, vec![])
            .card(2, "Device_1", true, vec![])
            .card(3, "vc4hdmi0", false, vec![control("PCM Playback Volume", "integer", None, true)])
            .hw("hw:CARD=sndrpihifiberry,DEV=0", Ok(hifiberry()))
            .hw("hw:CARD=Device,DEV=0", Ok(vec![combo(44_100, 2, 24, "S24_3LE"), combo(48_000, 2, 24, "S24_3LE"), combo(48_000, 1, 16, "S16_LE")]))
    }

    #[test]
    fn stable_ids_survive_reordered_indices_and_duplicate_names() {
        let mut known = HashMap::new();
        for swapped in [false, true] {
            let inv = inventory(&cards(swapped), &mut known, &format!("hw:{}", swapped as i32), None);
            let ids: Vec<&str> = inv.capture.iter().map(|d| d.id.as_str()).collect();
            assert_eq!(ids, ["hw:CARD=sndrpihifiberry,DEV=0", "hw:CARD=Device,DEV=0", "hw:CARD=Device_1,DEV=0"]);
            assert_eq!(inv.active.as_deref(), Some("hw:CARD=sndrpihifiberry,DEV=0"));
            assert!(inv.capture[0].active && !inv.capture[1].active);
            assert_eq!(inv.capture[0].formats, hifiberry());
        }
        let cards = cards(true).cards();
        assert_eq!(resolve(&cards, "plughw:CARD=Device_1,DEV=0").as_deref(), Some("hw:CARD=Device_1,DEV=0"));
        assert_eq!(resolve(&cards, "hw:0,0").as_deref(), Some("hw:CARD=Device,DEV=0"));
        assert_eq!(resolve(&cards, "hw:CARD=gone,DEV=0"), None);
        assert_eq!(resolve(&cards, "default"), None);
    }

    #[test]
    fn reported_formats_are_the_negotiated_hardware_params() {
        let inv = inventory(&cards(false), &mut HashMap::new(), "default", None);
        assert_eq!(inv.capture[0].default, Some(combo(48_000, 2, 24, "S32_LE")));
        assert_eq!(inv.capture[1].formats, [combo(44_100, 2, 24, "S24_3LE"), combo(48_000, 1, 16, "S16_LE"), combo(48_000, 2, 24, "S24_3LE")]);
        assert_eq!(inv.capture[1].default, Some(combo(48_000, 2, 24, "S24_3LE")));
        assert!(inv.capture.iter().flat_map(|d| &d.formats).all(|c| RATES.contains(&c.rate) && FORMATS.contains(&c.format)));
        assert_eq!((inv.capture[2].status, inv.capture[2].formats.len(), inv.capture[2].default.clone()), (Status::Unavailable, 0, None));
        assert_eq!(inv.active, None);
    }

    #[test]
    fn dac_only_cards_expose_controls_but_never_a_capture_source() {
        let inv = inventory(&cards(false), &mut HashMap::new(), "hw:CARD=vc4hdmi0,DEV=0", None);
        assert!(inv.capture.iter().all(|d| d.card != "vc4hdmi0"));
        assert!(inv.capture.iter().all(|d| !d.active));
        let hdmi = inv.cards.iter().find(|c| c.card == "vc4hdmi0").unwrap();
        assert_eq!((hdmi.controls[0].kind, hdmi.controls[0].unit), ("dac_volume", "step"));
        let board: Vec<_> = inv.cards[0].controls.iter().map(|c| (c.kind, c.unit, c.writable)).collect();
        assert_eq!(board, [("gain", "dB", true), ("dac_volume", "dB", true), ("mute", "switch", false)]);
    }

    #[test]
    fn busy_and_unplugged_devices_keep_last_probe_and_are_not_selectable() {
        let mut known = HashMap::new();
        inventory(&cards(false), &mut known, "hw:CARD=sndrpihifiberry", None);
        let negotiated = Some(combo(48_000, 2, 24, "S32_LE"));
        let busy = cards(false).hw("hw:CARD=sndrpihifiberry,DEV=0", Err(Status::Busy)).hw("hw:CARD=Device,DEV=0", Err(Status::Unavailable));
        let inv = inventory(&busy, &mut known, "hw:CARD=sndrpihifiberry", negotiated.clone());
        assert_eq!((inv.capture[0].status, inv.capture[0].formats.clone(), inv.negotiated), (Status::Busy, hifiberry(), negotiated));
        assert_eq!((inv.capture[1].status, inv.capture[1].formats.len()), (Status::Unavailable, 0));
        let unplugged = Fake { cards: cards(false).cards.into_iter().skip(1).collect(), ..cards(false) };
        let inv = inventory(&unplugged, &mut known, "hw:CARD=sndrpihifiberry", None);
        assert_eq!((inv.active, inv.capture.len()), (None, 2));
    }

    #[tokio::test]
    async fn level_test_reports_peak_rms_clipping_and_gaps() {
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let handle = CaptureHandle { tx: tx.clone(), last_rms_dbfs: Arc::new(RwLock::new(-120.0)), running: Arc::new(AtomicBool::new(true)), backend: Arc::new(RwLock::new("alsa")), negotiated: Default::default() };
        let mut sub = handle.subscribe();
        let format = PcmFormat::capture(48_000, 2, 16);
        let block = |first_frame, samples: &[i32]| PcmBlock { samples: format.encode(samples).into(), format, epoch: 0, first_frame, frames: samples.len() as u32 / 2, rms_dbfs: 0.0 };
        tx.send(block(0, &[16_384, -16_384, 16_384, -16_384])).unwrap();
        tx.send(block(5, &[32_767, 0])).unwrap();
        let level = measure(&mut sub, Duration::from_millis(50)).await;
        assert_eq!((level.frames, level.clipped, level.gaps), (3, 1, 1));
        assert!(level.peak_dbfs.abs() < 0.01 && (level.rms_dbfs + 4.77).abs() < 0.01, "{level:?}");
    }
}
