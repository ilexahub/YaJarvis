//! Громкость внешнего приёмника в режиме «Передача».
//! Кнопки, ползунок и голос двигают ALSA Master, но на Bluetooth-поток он сам не действует.
//! После появления A2DP PCM ядро включает программную громкость BlueALSA и переносит уровень Станции.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct A2dpSink {
    pub path: String,
    pub mac: String,
    pub soft_volume: Option<bool>,
    pub volume: Option<PcmVolume>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PcmVolume {
    Packed(u16),
    Channels(Vec<u8>),
}

/// Уровень BlueALSA 0..=127 с округлением, как у шкалы 0..=100.
pub(crate) fn level_from_percent(percent: u8) -> u8 {
    ((u16::from(percent.min(100)) * 127 + 50) / 100) as u8
}

pub(crate) fn packed_volume(percent: u8) -> u16 {
    let level = level_from_percent(percent);
    u16::from_be_bytes([level, level])
}

pub(crate) fn parse_a2dp_sinks(raw: &str) -> Vec<A2dpSink> {
    let mut sinks = Vec::new();
    let mut current: Option<A2dpSink> = None;
    let mut pending: Option<&'static str> = None;
    let mut collecting_bytes = false;
    let mut bytes = Vec::new();

    let flush = |sinks: &mut Vec<A2dpSink>, current: &mut Option<A2dpSink>| {
        if let Some(sink) = current.take() {
            sinks.push(sink);
        }
    };

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if let Some(path) = object_path(line) {
            flush(&mut sinks, &mut current);
            pending = None;
            collecting_bytes = false;
            bytes.clear();
            if let Some(mac) = a2dp_sink_mac(path) {
                current = Some(A2dpSink {
                    path: path.to_owned(),
                    mac,
                    soft_volume: None,
                    volume: None,
                });
            }
            continue;
        }

        let Some(sink) = current.as_mut() else {
            continue;
        };

        if collecting_bytes {
            if line.starts_with(']') {
                sink.volume = Some(PcmVolume::Channels(std::mem::take(&mut bytes)));
                collecting_bytes = false;
            } else {
                bytes.extend(parse_byte_tokens(line));
            }
            continue;
        }

        if let Some(key) = pending.take() {
            if let Some(rest) = line.strip_prefix("variant") {
                let rest = rest.trim();
                match key {
                    "SoftVolume" => sink.soft_volume = parse_bool_variant(rest),
                    "Volume" => {
                        if rest.starts_with("array of bytes") {
                            collecting_bytes = true;
                            bytes = parse_byte_tokens(rest);
                            if rest.contains(']') {
                                sink.volume = Some(PcmVolume::Channels(std::mem::take(&mut bytes)));
                                collecting_bytes = false;
                            }
                        } else {
                            sink.volume = parse_packed_volume(rest).map(PcmVolume::Packed);
                        }
                    }
                    _ => {}
                }
                continue;
            }
        }

        pending = match line {
            "string \"SoftVolume\"" => Some("SoftVolume"),
            "string \"Volume\"" => Some("Volume"),
            _ => None,
        };
    }
    flush(&mut sinks, &mut current);
    sinks
}

pub(crate) fn sink_needs_soft_volume(sink: &A2dpSink) -> bool {
    sink.soft_volume != Some(true)
}

pub(crate) fn sink_needs_volume(sink: &A2dpSink, percent: u8) -> bool {
    match &sink.volume {
        Some(PcmVolume::Packed(value)) => *value != packed_volume(percent),
        Some(PcmVolume::Channels(channels)) => {
            let level = level_from_percent(percent);
            channels.is_empty() || channels.iter().any(|&ch| ch != level)
        }
        None => true,
    }
}

pub(crate) fn volume_set_arg(current: &PcmVolume, percent: u8) -> Option<String> {
    match current {
        PcmVolume::Packed(_) => Some(format!("variant:uint16:{}", packed_volume(percent))),
        PcmVolume::Channels(channels) if !channels.is_empty() => {
            let level = level_from_percent(percent);
            let values = vec![level.to_string(); channels.len()].join(",");
            Some(format!("variant:array:byte:{values}"))
        }
        PcmVolume::Channels(_) => None,
    }
}

fn object_path(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("object path ")?;
    let start = rest.find('"')? + 1;
    let end = rest[start..].find('"')? + start;
    Some(&rest[start..end])
}

fn a2dp_sink_mac(path: &str) -> Option<String> {
    let tail = path.strip_prefix("/org/bluealsa/hci0/dev_")?;
    let (address, endpoint) = tail.split_once('/')?;
    if endpoint != "a2dpsrc/sink" {
        return None;
    }
    super::normalize_mac(address)
}

fn parse_bool_variant(rest: &str) -> Option<bool> {
    match rest.strip_prefix("boolean")?.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_packed_volume(rest: &str) -> Option<u16> {
    rest.strip_prefix("uint16")?.trim().parse().ok()
}

fn parse_byte_tokens(line: &str) -> Vec<u8> {
    line.split(|c: char| !c.is_ascii_hexdigit())
        .filter(|tok| !tok.is_empty())
        .filter_map(|tok| tok.parse().ok())
        .collect()
}

/// Подтянуть программную громкость и уровень выбранного A2DP-приёмника к Master.
pub fn sync_source_volume() {
    #[cfg(unix)]
    unix::sync();
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static LAST: Mutex<Option<(String, u8, Instant)>> = Mutex::new(None);

    pub(super) fn sync() {
        let (mode, route_music, preferred) = {
            let rt = super::super::RUNTIME.read().unwrap();
            (
                rt.mode.clone(),
                rt.route_music,
                rt.connected_mac
                    .clone()
                    .unwrap_or_else(|| rt.active_mac.clone()),
            )
        };
        if mode != "source" || !route_music {
            return;
        }
        let Some(percent) = crate::speakervol::playback_percent() else {
            return;
        };
        let Some(raw) = managed_objects() else { return };
        let sinks = parse_a2dp_sinks(&raw);
        let Some(sink) = select_sink(&sinks, &preferred) else {
            return;
        };

        if let Ok(last) = LAST.lock()
            && last.as_ref().is_some_and(|(path, pct, at)| {
                path == &sink.path
                    && *pct == percent
                    && at.elapsed() < Duration::from_secs(4)
                    && !sink_needs_soft_volume(sink)
                    && !sink_needs_volume(sink, percent)
            })
        {
            return;
        }

        if sink_needs_soft_volume(sink) && !set_soft_volume(&sink.path, true) {
            log::info!("bluetooth: не удалось включить SoftVolume у {}", sink.mac);
            return;
        }
        if sink_needs_volume(sink, percent) || sink_needs_soft_volume(sink) {
            let current = sink.volume.clone().unwrap_or(PcmVolume::Packed(0));
            let Some(arg) = volume_set_arg(&current, percent) else {
                return;
            };
            if set_volume(&sink.path, &arg) {
                log::info!("bluetooth: громкость {}% на {}", percent, sink.mac);
            } else {
                log::info!("bluetooth: не удалось выставить громкость у {}", sink.mac);
                return;
            }
        }
        if let Ok(mut last) = LAST.lock() {
            *last = Some((sink.path.clone(), percent, Instant::now()));
        }
    }

    fn select_sink<'a>(sinks: &'a [A2dpSink], preferred: &str) -> Option<&'a A2dpSink> {
        let preferred = super::super::normalize_mac(preferred);
        sinks
            .iter()
            .find(|s| preferred.as_ref() == Some(&s.mac))
            .or_else(|| sinks.first())
    }

    fn managed_objects() -> Option<String> {
        let out = Command::new("dbus-send")
            .args([
                "--system",
                "--print-reply",
                "--reply-timeout=1500",
                "--dest=org.bluealsa",
                "/org/bluealsa",
                "org.freedesktop.DBus.ObjectManager.GetManagedObjects",
            ])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn set_soft_volume(path: &str, enable: bool) -> bool {
        let value = if enable {
            "variant:boolean:true"
        } else {
            "variant:boolean:false"
        };
        dbus_set(path, "SoftVolume", value)
    }

    fn set_volume(path: &str, value: &str) -> bool {
        dbus_set(path, "Volume", value)
    }

    fn dbus_set(path: &str, property: &str, value: &str) -> bool {
        Command::new("dbus-send")
            .args([
                "--system",
                "--print-reply",
                "--reply-timeout=1500",
                "--dest=org.bluealsa",
                path,
                "org.freedesktop.DBus.Properties.Set",
                "string:org.bluealsa.PCM1",
                &format!("string:{property}"),
                value,
            ])
            .output()
            .is_ok_and(|out| out.status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_UGREEN: &str = r#"
method return time=1.0 sender=:1.9 -> destination=:1.2 serial=3 reply_serial=2
   array [
      dict entry(
         object path "/org/bluealsa/hci0/dev_41_42_57_44_E5_7B/a2dpsrc/sink"
         array [
            dict entry(
               string "org.bluealsa.PCM1"
               array [
                  dict entry(
                     string "Transport"
                     variant                         string "A2DP-source"
                  )
                  dict entry(
                     string "Mode"
                     variant                         string "sink"
                  )
                  dict entry(
                     string "SoftVolume"
                     variant                         boolean false
                  )
                  dict entry(
                     string "Volume"
                     variant                         uint16 32639
                  )
               ]
            )
         ]
      )
      dict entry(
         object path "/org/bluealsa/hci0/dev_41_42_57_44_E5_7B/hfpag/source"
         array [
            dict entry(
               string "org.bluealsa.PCM1"
               array [
                  dict entry(
                     string "SoftVolume"
                     variant                         boolean false
                  )
               ]
            )
         ]
      )
   ]
"#;

    const BLUEALSAD_BYTES: &str = r#"
      dict entry(
         object path "/org/bluealsa/hci0/dev_AA_BB_CC_DD_EE_FF/a2dpsrc/sink"
         array [
            dict entry(
               string "org.bluealsa.PCM1"
               array [
                  dict entry(
                     string "SoftVolume"
                     variant                         boolean true
                  )
                  dict entry(
                     string "Volume"
                     variant                         array of bytes [
                           127 127
                        ]
                  )
               ]
            )
         ]
      )
"#;

    #[test]
    fn maps_station_percent_to_bluealsa_level() {
        assert_eq!(level_from_percent(0), 0);
        assert_eq!(level_from_percent(60), 76);
        assert_eq!(level_from_percent(100), 127);
        assert_eq!(packed_volume(60), 19532);
        assert_eq!(packed_volume(100), 32639);
        assert_eq!(packed_volume(0), 0);
    }

    #[test]
    fn reads_legacy_bluealsa_sink_and_ignores_hfp() {
        let sinks = parse_a2dp_sinks(LIVE_UGREEN);
        assert_eq!(sinks.len(), 1);
        assert_eq!(
            sinks[0].path,
            "/org/bluealsa/hci0/dev_41_42_57_44_E5_7B/a2dpsrc/sink"
        );
        assert_eq!(sinks[0].mac, "41:42:57:44:E5:7B");
        assert_eq!(sinks[0].soft_volume, Some(false));
        assert_eq!(sinks[0].volume, Some(PcmVolume::Packed(32639)));
        assert!(sink_needs_soft_volume(&sinks[0]));
        assert!(sink_needs_volume(&sinks[0], 60));
        assert!(!sink_needs_volume(&sinks[0], 100));
    }

    #[test]
    fn reads_bluealsad_byte_volume() {
        let sinks = parse_a2dp_sinks(BLUEALSAD_BYTES);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].soft_volume, Some(true));
        assert_eq!(sinks[0].volume, Some(PcmVolume::Channels(vec![127, 127])));
        assert!(!sink_needs_soft_volume(&sinks[0]));
        assert!(sink_needs_volume(&sinks[0], 60));
        assert_eq!(
            volume_set_arg(&PcmVolume::Channels(vec![127, 127]), 60).as_deref(),
            Some("variant:array:byte:76,76")
        );
        assert_eq!(
            volume_set_arg(&PcmVolume::Packed(32639), 60).as_deref(),
            Some("variant:uint16:19532")
        );
    }
}
