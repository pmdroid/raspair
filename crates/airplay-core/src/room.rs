//! A room plays through two HomePods. Its Apple TV joins separately for
//! Now Playing and remote events, without owning speaker volume or timing.
mod foreground;

use crate::audio::{EntryId, Queue};
use crate::media_remote as mr;
use crate::player::{Command, PlayerState, PlayerStatus, OUTPUT_RATE};
use crate::{Cancellation, Device, Session, SessionOptions, SessionProfile};
use std::time::Duration;

pub struct Display {
    pub(crate) device: Device,
    pub(crate) pin: String,
    pub(crate) options: SessionOptions,
    pub(crate) group: String,
}

impl Display {
    pub(crate) fn new(device: Device, pin: String, mut options: SessionOptions, group: String) -> Self {
        options.profile = SessionProfile::Realtime { sample_rate: 48000 };
        options.fallback = crate::FallbackPolicy::Forbid;
        options.cancellation = Cancellation::default();
        options.shutdown_timeout = Duration::from_secs(2);
        Self {
            device,
            pin,
            options,
            group,
        }
    }

    pub(crate) fn run(&self, queue: &Queue, status: impl Fn() -> PlayerStatus, command: impl Fn(Command)) {
        let cancel = &self.options.cancellation;
        // A HomePod SETUP can reset an existing TV session. Wait for speaker
        // frames to be submitted before trying to join, including on retry.
        let mut screen = foreground::Foreground::default();
        for attempt in 0..2 {
            while !cancel.is_cancelled() && status().position.submitted_frames == 0 {
                std::thread::sleep(Duration::from_millis(25));
            }
            if cancel.is_cancelled() {
                return;
            }
            if let Err(error) = self.present(queue, &status, &command, &mut screen) {
                screen.cancel();
                if cancel.is_cancelled() {
                    return;
                }
                log::warn!(
                    "Apple TV display {} unavailable: {error:#}. HomePods continue playing.",
                    self.device.name
                );
                if attempt == 0 {
                    for _ in 0..20 {
                        if cancel.is_cancelled() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            } else {
                return;
            }
        }
    }

    fn present(
        &self,
        queue: &Queue,
        status: &impl Fn() -> PlayerStatus,
        command: &impl Fn(Command),
        screen: &mut foreground::Foreground,
    ) -> anyhow::Result<()> {
        let mut tv = Session::display_session(self)?;
        let mut last = None;
        tv.primary().register_display()?;
        log::info!("Apple TV display connected to {}", self.device.name);
        while !self.options.cancellation.is_cancelled() {
            tv.write_realtime_samples(&[0.0; 704])?;
            let current = status();
            let playing = matches!(current.state, PlayerState::Playing);
            let held = matches!(current.state, PlayerState::Held { .. });
            screen.poll(playing);
            if playing || held {
                if let Some(id) = current.position.entry {
                    // A seek while paused changes the position without starting
                    // a new epoch. During playback the TV advances its own clock.
                    let paused_at = held.then_some(current.position.audible_frames);
                    let key = (id, current.position.epoch, paused_at);
                    if last != Some(key) {
                        publish(
                            tv.primary(),
                            queue,
                            id,
                            &current,
                            last.map(|(entry, _, _)| entry) != Some(id),
                        )?;
                        screen.start(&self.device, playing);
                        last = Some(key);
                    }
                }
            }
            while let Some(press) = tv.primary().remote_press() {
                if let Some(action) = action(press, &current.state) {
                    command(action);
                }
            }
        }
        let _ = tv.primary().post_display(mr::state(None));
        Ok(())
    }
}

fn action(press: mr::Press, state: &PlayerState) -> Option<Command> {
    let held = matches!(state, PlayerState::Held { .. });
    match press {
        mr::Press::Toggle => Some(if held { Command::Resume } else { Command::Pause }),
        mr::Press::Transport(Command::Resume) if !held => None,
        mr::Press::Transport(Command::Pause) if held => None,
        mr::Press::Transport(cmd) => Some(cmd),
    }
}

pub(crate) fn publish(
    tv: &mut crate::Client,
    queue: &Queue,
    id: EntryId,
    status: &PlayerStatus,
    changed: bool,
) -> anyhow::Result<()> {
    let Some(entry) = queue.get(id) else { return Ok(()) };
    let playing = status.state == PlayerState::Playing;
    let elapsed = status.position.audible_frames as f64 / OUTPUT_RATE as f64;
    tv.post_display(mr::info(entry, elapsed, playing, changed, None))?;
    if changed {
        let index = queue.position(id).unwrap();
        tv.post_display(mr::controls(index > 0, index + 1 < queue.len())?)?;
    }
    tv.post_display(mr::state(Some(playing)))?;
    if changed {
        tv.post_display(mr::client())?;
        // tvOS needs the new item before the artwork-bearing replacement.
        if let Some(jpeg) = crate::audio::decode::cover(&entry.path) {
            if let Err(error) = tv.post_display(mr::info(entry, elapsed, playing, true, Some(jpeg))) {
                log::warn!("Apple TV artwork rejected: {error}");
            }
        }
    }
    Ok(())
}
