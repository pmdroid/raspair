//! Apple TV Now Playing uses binary plist commands on the existing AirPlay
//! control connection. DEVICE_INFO and NowPlayingClient contain protobufs.
use crate::audio::QueueEntry;
use crate::player::Command;
use plist::{Dictionary, Value};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Press {
    Toggle,
    Transport(Command),
}

pub(crate) fn parse_press(value: &Value, since_attach: Duration) -> Option<Press> {
    let d = value.as_dictionary()?;
    if d.get("type")?.as_string()? != "sendMediaRemoteCommand" {
        return None;
    }
    let name = d
        .get("value")
        .and_then(Value::as_string)
        .filter(|s| !s.is_empty())
        .or_else(|| d.get("modernMediaRemoteCommand")?.as_string())?;
    // tvOS can emit a senderless pause when HDMI wakes. A remote press
    // carries its origin in params.
    if name == "paus" && !d.contains_key("params") && since_attach < Duration::from_secs(30) {
        return None;
    }
    Some(Press::Transport(match name {
        "play" | "0" => Command::Resume,
        "paus" | "1" => Command::Pause,
        "plps" | "2" => return Some(Press::Toggle),
        "stop" | "3" => Command::Stop,
        "nitm" | "4" => Command::Next,
        "pitm" | "5" => Command::Previous,
        "spos" | "24" => {
            let pos = d
                .get("params")?
                .as_dictionary()?
                .get("kMRMediaRemoteOptionPlaybackPosition")?;
            let seconds = pos.as_real().or_else(|| pos.as_unsigned_integer().map(|n| n as f64))?;
            if !(0.0..=86400.0).contains(&seconds) {
                return None;
            }
            Command::Seek(Duration::from_secs_f64(seconds))
        }
        _ => return None,
    }))
}

fn dict(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Dictionary {
    fields.into_iter().map(|(key, v)| (key.to_owned(), v)).collect()
}

fn command(kind: &str, params: Dictionary) -> Dictionary {
    dict([("type", kind.into()), ("params", params.into())])
}

fn varint(buf: &mut Vec<u8>, mut n: u64) {
    while n > 127 {
        buf.push((n as u8) | 128);
        n >>= 7;
    }
    buf.push(n as u8);
}

fn number(buf: &mut Vec<u8>, field: u64, n: u64) {
    varint(buf, field << 3);
    varint(buf, n);
}

fn bytes(buf: &mut Vec<u8>, field: u64, data: &[u8]) {
    varint(buf, (field << 3) | 2);
    varint(buf, data.len() as u64);
    buf.extend_from_slice(data);
}

pub(crate) fn registration(session: &str, group: &str, id: u64, message: &str) -> Dictionary {
    let mut info = Vec::new();
    for (key, text) in [
        (1, session),
        (2, "Raspair"),
        (3, "iPhone"),
        (4, "21F90"),
        (5, "com.apple.mediaremoted"),
        (12, "com.apple.Music"),
        (19, &format!("{id:016X}")),
        (39, "iPhone17,1"),
        (41, session),
        (42, group),
    ] {
        bytes(&mut info, key, text.as_bytes());
    }
    for (key, n) in [
        (7, 1),
        (8, 139),
        (9, 1),
        (10, 1),
        (13, 1),
        (14, 1),
        (15, 1),
        (17, 2),
        (21, 1),
        (22, 1),
    ] {
        number(&mut info, key, n);
    }
    let mut envelope = Vec::new();
    number(&mut envelope, 1, 15);
    bytes(&mut envelope, 20, &info);
    bytes(&mut envelope, 85, message.as_bytes());
    let mut framed = Vec::new();
    varint(&mut framed, envelope.len() as u64);
    framed.extend(envelope);
    dict([("params", dict([("data", Value::Data(framed))]).into())])
}

pub(crate) fn client() -> Dictionary {
    let mut data = Vec::new();
    number(&mut data, 1, std::process::id().into());
    bytes(&mut data, 7, b"Raspair");
    command(
        "updateMRNowPlayingClient",
        dict([("mrNowPlayingClient", Value::Data(data))]),
    )
}

pub(crate) fn controls(previous: bool, next: bool) -> anyhow::Result<Dictionary> {
    let mut commands = Vec::new();
    for (id, enabled) in [
        (24, true),
        (5, previous),
        (4, next),
        (3, true),
        (2, true),
        (1, true),
        (0, true),
    ] {
        if !enabled {
            continue;
        }
        let mut fields = dict([
            ("kCommandInfoCommandKey", Value::from(id as i64)),
            ("kCommandInfoEnabledKey", true.into()),
        ]);
        if id == 24 {
            fields.insert(
                "kCommandInfoOptionsKey".into(),
                dict([
                    ("kMRMediaRemoteCommandInfoCanBeControlledByScrubbingKey", true.into()),
                    ("kMRMediaRemoteCommandInfoSupportsReferencePosition", false.into()),
                ])
                .into(),
            );
        }
        let mut payload = Vec::new();
        plist::to_writer_binary(&mut payload, &fields)?;
        commands.push(Value::Data(payload));
    }
    Ok(command(
        "updateMRSupportedCommands",
        dict([("mrSupportedCommandsFromSender", Value::Array(commands))]),
    ))
}

pub(crate) fn state(playing: Option<bool>) -> Dictionary {
    let value: i64 = match playing {
        Some(true) => 1,
        Some(false) => 2,
        None => 3,
    };
    command("updateMRPlaybackState", dict([("mrPlaybackState", value.into())]))
}

pub(crate) fn info(
    entry: &QueueEntry,
    elapsed: f64,
    playing: bool,
    replace: bool,
    artwork: Option<Vec<u8>>,
) -> Dictionary {
    let mut fields = Dictionary::new();
    let mut add = |key: &str, value: Value| {
        fields.insert(format!("kMRMediaRemoteNowPlayingInfo{key}"), value);
    };
    add("Timestamp", Value::Date(SystemTime::now().into()));
    add("ElapsedTime", elapsed.into());
    add("PlaybackRate", Value::Real(if playing { 1.0 } else { 0.0 }));
    add("DefaultPlaybackRate", Value::Real(1.0));
    if replace {
        let tags = &entry.metadata;
        add("Title", tags.title.clone().into());
        add("Artist", tags.artist.as_deref().unwrap_or("").into());
        add("Album", tags.album.as_deref().unwrap_or("").into());
        add("MediaType", "MRMediaRemoteMediaTypeMusic".into());
        add("UniqueIdentifier", entry.id.get().into());
        if let Some(duration) = tags.duration {
            add("Duration", duration.as_secs_f64().into());
        } else {
            add("IsAlwaysLive", true.into());
        }
        if let Some(data) = artwork {
            add("ArtworkIdentifier", format!("raspair-{}", entry.id.get()).into());
            add("ArtworkMIMEType", "image/jpeg".into());
            add("ArtworkData", Value::Data(data));
        }
    }
    command(
        "updateMRNowPlayingInfo",
        dict([
            ("type", "npi-text".into()),
            ("mergePolicy", Value::from(if replace { "replace" } else { "update" })),
            ("params", fields.into()),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_events_only_accept_media_transport_and_valid_offsets() {
        for (value, expected) in [
            ("play", Press::Transport(Command::Resume)),
            ("paus", Press::Transport(Command::Pause)),
            ("plps", Press::Toggle),
            ("nitm", Press::Transport(Command::Next)),
            ("pitm", Press::Transport(Command::Previous)),
            ("stop", Press::Transport(Command::Stop)),
        ] {
            let body = dict([
                ("type", "sendMediaRemoteCommand".into()),
                ("value", value.into()),
                ("params", Dictionary::new().into()),
            ]);
            assert_eq!(parse_press(&body.into(), Duration::ZERO), Some(expected));
        }
        let wake = Value::Dictionary(dict([
            ("type", "sendMediaRemoteCommand".into()),
            ("value", "paus".into()),
        ]));
        assert_eq!(parse_press(&wake, Duration::ZERO), None);
        assert_eq!(
            parse_press(&wake, Duration::from_secs(35)),
            Some(Press::Transport(Command::Pause))
        );
        for (pos, expected) in [
            (1.5, Some(Press::Transport(Command::Seek(Duration::from_millis(1500))))),
            (-1., None),
            (f64::NAN, None),
        ] {
            let params = dict([("kMRMediaRemoteOptionPlaybackPosition", Value::Real(pos))]);
            let body = dict([
                ("type", "sendMediaRemoteCommand".into()),
                ("modernMediaRemoteCommand", "24".into()),
                ("params", params.into()),
            ]);
            assert_eq!(parse_press(&body.into(), Duration::ZERO), expected);
        }
        assert_eq!(parse_press(&Value::Dictionary(state(Some(true))), Duration::ZERO), None);
    }

    #[test]
    fn registration_is_length_delimited_and_controls_match_queue_bounds() {
        let reg = registration("SESSION", "GROUP", 123, "MSG");
        let data = reg["params"].as_dictionary().unwrap()["data"].as_data().unwrap();
        assert_eq!(data.len() - 2, (data[0] & 127) as usize + ((data[1] as usize) << 7));
        assert_eq!(&data[2..6], &[8, 15, 162, 1]);
        assert!(data.windows(7).any(|w| w == b"SESSION"));
        assert!(data.windows(5).any(|w| w == b"GROUP"));
        let ctrl = controls(false, true).unwrap();
        let commands = ctrl["params"].as_dictionary().unwrap()["mrSupportedCommandsFromSender"]
            .as_array()
            .unwrap();
        let ids: Vec<_> = commands
            .iter()
            .map(|v| {
                let d: Dictionary = plist::from_bytes(v.as_data().unwrap()).unwrap();
                d["kCommandInfoCommandKey"].as_signed_integer().unwrap()
            })
            .collect();
        assert_eq!(ids, [24, 4, 3, 2, 1, 0]);
    }
}
