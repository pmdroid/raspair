# airplay-rs

A Rust AirPlay 2 audio client, ported from this project's Go and C references.
Split into a reusable core library and a thin discover-and-play CLI.

```
apps/airplay-rs/
├── core/   airplay-core — pairing, RTSP, realtime + buffered audio, PTP/NTP timing, discovery
├── cli/    airplay      — `discover`, `pair`, `play`
└── docs/   ENTERTAINMENT_GROUPS.md — reverse-engineering notes on home-theater group streaming
```

The [home theater trial](#home-theater-trial) sends audio directly to the two
HomePods. See [entertainment groups](docs/ENTERTAINMENT_GROUPS.md) for research
on the separate Apple TV multicast path.

## What's implemented

**Pairing modes**
- Transient pair-setup (HomePods) — fixed PIN `3939`, SRP session key is the
  channel secret, no identity saved.
- Persistent pair-setup (Apple TV) — SRP + Ed25519 controller identity saved as
  PKCS#8 PEM under `~/.airplay/<deviceid>.pem` (interchangeable with the Go
  reference).
- pair-verify — Curve25519 ECDH re-auth on the RTSP connection that then
  carries the encrypted session.

**Audio streams**
- Realtime (type 96, NTP-timed): UDP audio + per-second sync packets, a local
  timing responder, `/feedback` keepalive. 16-bit PCM.
- Buffered (type 103, PTP-timed): TCP framed audio, a software PTP clock
  (UDP 319/320), SETPEERS + RECORD + FLUSHBUFFERED + SETRATEANCHORTIME anchor
  handshake. Lossy AAC-LC and **lossless** 24-bit PCM (LE/BE) and ALAC.

**Stereo pairs**
- Two receivers sharing a `tsid` are detected automatically and driven in
  lockstep: both speakers join one PTP timing group and share a single anchor,
  so the same rtpTime maps to the same network time on each. Works for realtime
  and every buffered format (including the lossless ones).

**Plus**: mDNS discovery with a JSON device cache, the AirPlay 2 channel/event
ChaCha20-Poly1305 cipher, stereo-pair detection, and ffmpeg-backed decoding for
FLAC/MP3/M4A/etc.

## CLI usage

```sh
cargo build --release        # binary at target/release/airplay

# list receivers on the LAN (cached in ~/.airplay/devices.json)
airplay discover

# pair an Apple TV (enter the on-screen PIN); HomePods need no pairing
airplay pair --device "Entertainment Room"

# play files and folders as strict buffered PCM 24-bit/48 kHz; explicit files
# keep argument order, folders play in natural order (--recursive for subfolders)
airplay play song.flac ~/Music/Album --device AA:BB:CC:DD:EE:FF
airplay play --device "Living Room" --file song.flac        # --file still works

# lossless ALAC instead of PCM; --lossless is shorthand for --codec alac
airplay play song.flac --device "Living Room" --codec alac

# allow another lossless codec if the receiver rejects the requested one;
# --json writes one event object per line
airplay play song.flac --device "Living Room" --fallback alac --json

# a HomePod stereo pair is detected and driven in lockstep automatically;
# add --no-stereo to play only the named speaker
airplay play song.flac --device "Living Room" --no-stereo
```

Codecs: `pcm`, `pcm-be`, `alac` (legacy `--format pcm24-48|pcm24-48be|alac48000-24`
is accepted). Exit status: 2 pairing required, 3 unsupported profile, 64 invalid
invocation, 130 cancelled with Ctrl-C, 1 playback failure.

### Home theater trial

Configure the HomePod stereo pair as the Apple TV's default output. Run discovery
with all three devices awake on the same network. Look for the TV row marked
`[room: …]` with both speaker names. Choose that row in the terminal picker or run

```sh
airplay discover
airplay pair --device "Entertainment Room"
airplay play song.flac --device "Entertainment Room" --codec alac --debug
```

Pair once with the TV's PIN. Substitute the TV device ID if names collide.
The player checks for two distinct reachable HomePods in the TV's advertised
speaker group. An incomplete group fails before playback. Use `--no-stereo`
to target the selected device alone.

The speakers receive synchronized buffered audio. A separate silent session
opens on the TV after audio submission and leaves TV volume alone. The TV
receives track tags, elapsed time and embedded JPEG artwork or a nearby
`cover.jpg` or `folder.jpg` up to 1 MiB. Try play/pause, seek and previous/next
with a multi-track queue. If the display disconnects, the player retries once
while speaker playback continues. Check the debug log for
`Apple TV display connected`. This is experimental and needs testing on tvOS.

#### Room startup timing

Following [Music Assistant's buffered group approach](https://github.com/music-assistant/server/blob/dev/music_assistant/providers/airplay/constants.py#L203-L229),
the room player waits for decoded audio and PTP readiness instead of sleeping
1.5 seconds. On a fresh connection, it asks both speakers to accept a start
9 seconds ahead, then immediately replaces that schedule with one 2.5 seconds
ahead. It sends no audio between those commands. Seek and resume reuse the
connection with a 500 ms lead. Discovery, setup and clock acquisition take
additional time.

If either speaker returns a nonzero scheduling status or the final
acknowledgements leave less than 250 ms, both speakers get a new shared
12.5 second lead before audio starts. Later restarts keep conservative timing.
Use `--debug` to see device lookup, scanning, setup and the selected lead.

If a speaker accepts the shorter schedule but stays silent, set
`AP2_ANCHOR_LEAD_MS=12500 AP2_SEND_LEAD_MS=12500` to restore the original
startup path. Explicit anchor overrides bypass automatic retry at the longer
lead. Standalone devices and directly selected stereo pairs keep their
existing timing.

#### Automatically open Now Playing on the room TV

This optional trial sends remote presses through [pyatv](https://pyatv.dev/).
Install its CLI on the sender, ensure `atvremote` is on PATH, and pair
Companion once as the user who runs the player. This pairing is separate from
AirPlay. Use the Apple TV device ID from `airplay discover` if names collide.

```sh
pipx install 'pyatv>=0.18.0'
atvremote --name "Entertainment Room" --protocol companion pair
export AP2_TV_NOW_PLAYING=1
airplay play song.flac --device "Entertainment Room" --codec alac --debug
```

Start with Control Center closed. Once the TV accepts the first playing
metadata, the player opens Control Center, presses Up, moves Left five times
to reach the leftmost tab, then presses Down and Select. Watch the first run.
This assumes Now Playing is leftmost and focus starts on the tabs or the first
row. The player cannot see the screen. If focus differs, Select may activate
a different control. To match your layout, set the exact presses you use
**after** opening Control Center, for example

```sh
export AP2_TV_NOW_PLAYING=left,left,down,select
```

The sequence accepts up to eleven directions and a final `select`. The same
setting works in the terminal picker. The player attempts navigation once per
room session, skips repeats on track changes and resumes, and stops the helper
on pause, disconnect, shutdown or timeout. Use `unset AP2_TV_NOW_PLAYING` to
disable it. A successful debug log confirms the presses were sent. If pairing
fails, run `atvremote --name "Entertainment Room" --protocol companion control_center`
on its own to check the remote connection.

### Standalone Apple TV or HomePod trial

Use a standalone receiver with buffered audio and PTP support. For the first
Apple TV test, select the TV's HDMI audio output. A TV distributing audio to
HomePods is a separate home-theater group configuration.

Build with `cargo build --release -p airplay-cli` at the repository root.
Run both commands as the same user with access to UDP 319/320. Substitute the
discovered receiver name and a local audio file.

```sh
target/release/airplay pair --device "Living Room"
AP2_ALAC_PRIMER=1 AP2_ANCHOR_LEAD_MS=2000 AP2_SEND_LEAD_MS=2000 \
  target/release/airplay play song.flac --device "Living Room" --codec alac --debug
```

The trial sends RECORD and the peer list before type 103 stream SETUP, opens TCP,
waits for a PTP timeline, then sends an empty packet before SETRATEANCHORTIME.
It uses 23-bit sequences and skips the startup FLUSHBUFFERED. Look for
`buffered ALAC trial` in the log. Verify audible playback, since an accepted
anchor alone cannot confirm that audio rendered. Repeat without
`AP2_ALAC_PRIMER=1` to compare startup with the same timing settings.

The switch applies only to buffered 48 kHz/24-bit ALAC outside group mode
on devices without a tight-sync ID. Other formats and stereo pairs retain
their existing startup sequence.

#### Apple TV timing

On standalone Apple TV, the trial sends a sender-first `SETPEERSX` list.
The sender's clock ID matches the PTP packets and the session SETUP.
Status 400, 404, 405 or 501 triggers a retry with plain `SETPEERS`. A
HomePod continues to use plain `SETPEERS` in this trial.

The sender offers its clock first and answers unicast timing requests. Look
for `Apple TV PTP: receiver is measuring the sender clock` in the debug log.
If no delay probes arrive in three seconds, the sender switches to following
the TV and waits for its Announce and Sync messages. To test the TV as the
grandmaster immediately, add `AP2_TV_CLOCK=receiver` alongside
`AP2_ALAC_PRIMER=1` in the playback command. The trial requires IPv4 and
fails startup without a usable timeline. This is a startup decision, so a
clock change during playback requires reconnecting.

### Notes

- **Buffered mode binds privileged PTP ports 319/320** — run under `sudo` (or
  grant the capability), same as the Go/C references. Realtime mode does not.
- **ffmpeg** is required for non-WAV input and for AAC encoding.
- Tunables: `AP2_ANCHOR_LEAD_MS` (default 12500), `AP2_SEND_LEAD_MS` (default
  12500), `AIRPLAY_CONFIG_DIR` (default `~/.airplay`).

## Library usage

```rust
use airplay_core::{audio, client::Client, discovery};
use std::time::Duration;

let devices = discovery::load_or_discover("Living Room", Duration::from_secs(5), Duration::ZERO)?;
let dev = discovery::find_device(&devices, "Living Room").unwrap();

let mut client = Client::new();
client.connect(dev, "3939")?;            // transient pairing for HomePod
client.setup_realtime(48000, 2)?;
let (samples, sr, ch) = audio::load_audio("song.flac", 48000, 2)?;
client.play_pcm(&samples, sr, ch)?;
client.stop()?;
```

## Tests

```sh
cargo test
```

Covers the HomeKit SRP-6a/SHA-512 test vector, the channel-cipher round trip,
TLV fragment reassembly, buffered SSRC codec tagging, and binary-plist SETUP
serialization.
