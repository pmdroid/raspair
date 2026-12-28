//! Optional tvOS UI navigation via a separately paired Companion remote.
//! An AirPlay success response says nothing about which screen is visible.
use crate::Device;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT: &str = "up,left,left,left,left,left,down,select";

#[derive(Default)]
pub(super) struct Foreground {
    attempted: bool,
    running: Option<(Child, Instant)>,
}

fn remote(device: &Device, setting: &str) -> anyhow::Result<Option<Command>> {
    let steps = match setting.trim() {
        "" | "0" => return Ok(None),
        "1" => DEFAULT,
        other => other,
    };
    let ip = device.ip().ok_or_else(|| anyhow::anyhow!("no TV address"))?;
    let id = &device.record.device_id;
    anyhow::ensure!(!id.is_empty(), "missing Apple TV device ID");
    let mut cmd = Command::new("atvremote");
    cmd.args(["--protocol", "companion", "--scan-hosts", &ip])
        .arg(format!("--id={id}"))
        .args(["control_center", "delay=700"]);
    let mut buttons = steps.split(',').map(str::trim).peekable();
    for index in 0..12 {
        match buttons.next() {
            Some("select") if buttons.peek().is_none() => {
                cmd.arg("select");
                return Ok(Some(cmd));
            }
            Some(key @ ("left" | "right" | "up" | "down")) if index < 11 => {
                cmd.arg(key).arg("delay=200");
            }
            _ => break,
        }
    }
    anyhow::bail!("AP2_TV_NOW_PLAYING expects 1 or up to 11 comma-separated directions followed by select")
}

impl Foreground {
    // Called after the first successful publication, never once per song.
    pub(super) fn start(&mut self, device: &Device, playing: bool) {
        if !playing || self.attempted {
            return;
        }
        self.attempted = true;
        let Ok(setting) = std::env::var("AP2_TV_NOW_PLAYING") else {
            return;
        };
        match remote(device, &setting) {
            Ok(Some(cmd)) => self.spawn(cmd),
            Ok(None) => {}
            Err(e) => log::warn!("Skipping Apple TV navigation: {e}"),
        }
    }

    fn spawn(&mut self, mut cmd: Command) {
        // Do not give the helper access to the TUI or the player's JSON stream.
        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                log::info!("Opening Apple TV Now Playing via Companion");
                self.running = Some((child, Instant::now()));
            }
            Err(e) => log::warn!("Cannot start atvremote for Now Playing: {e}"),
        }
    }

    pub(super) fn poll(&mut self, playing: bool) {
        let Some((child, started)) = self.running.as_mut() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(status)) if status.success() => log::info!("Sent Apple TV Now Playing navigation"),
            Ok(Some(status)) => log::warn!("atvremote exited with {status}. Check Companion pairing"),
            Ok(None) if playing && started.elapsed() < TIMEOUT => return,
            _ => {
                log::warn!("Cancelling Apple TV navigation");
                self.cancel();
                return;
            }
        }
        self.running = None;
    }

    pub(super) fn cancel(&mut self) {
        if let Some((mut child, _)) = self.running.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tv() -> Device {
        let mut device = Device {
            name: "Entertainment Room".into(),
            host: "tv.local".into(),
            port: 7000,
            ipv4: Some([192, 0, 2, 9].into()),
            ipv6: None,
            record: Default::default(),
            last_seen: 0,
        };
        device.record.device_id = "AA:BB:CC:DD:EE:FF".into();
        device
    }

    #[test]
    fn targets_the_selected_tv_and_only_sends_navigation() {
        let device = tv();
        let cmd = remote(&device, "up,left,down,select").unwrap().unwrap();
        assert_eq!(cmd.get_program(), "atvremote");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--protocol",
                "companion",
                "--scan-hosts",
                "192.0.2.9",
                "--id=AA:BB:CC:DD:EE:FF",
                "control_center",
                "delay=700",
                "up",
                "delay=200",
                "left",
                "delay=200",
                "down",
                "delay=200",
                "select",
            ]
        );
        let default = remote(&device, "1").unwrap().unwrap();
        assert_eq!(default.get_args().filter(|&s| s == "select").count(), 1);
        assert!(remote(&device, "0").unwrap().is_none());
        for bad in [
            "turn_off,select",
            "select,select",
            "up",
            "left,play",
            &format!("{}select", "up,".repeat(12)),
        ] {
            assert!(remote(&device, bad).is_err());
        }
    }

    #[test]
    fn only_start_on_first_playing_update() {
        let mut screen = Foreground::default();
        let mut device = tv();
        device.ipv4 = None; // Never contact a TV, even if enabled in the test environment.
        screen.start(&device, false);
        assert!(!screen.attempted);
        screen.start(&device, true);
        assert!(screen.attempted);
        screen.cancel();
        assert!(screen.attempted);
    }

    #[cfg(unix)]
    #[test]
    fn pause_and_timeout_reap_the_helper() {
        for playing in [false, true] {
            let mut screen = Foreground::default();
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            screen.spawn(cmd);
            if playing {
                screen.running.as_mut().unwrap().1 -= TIMEOUT;
            }
            assert!(screen.running.is_some());
            screen.poll(playing);
            assert!(screen.running.is_none());
        }
    }
}
