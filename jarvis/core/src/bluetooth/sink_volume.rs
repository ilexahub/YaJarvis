//! В режиме «Колонка» громкость телефона или приставки ведёт Master станции.
//! Пока поток играет, YaJarvis уже шлёт кнопки на источник. На паузе кнопки
//! снова крутят Master, и этот модуль передаёт тот же уровень источнику.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SinkLink {
    pub device: String,
    pub transport: String,
    pub level: u8,
    pub playing: bool,
}

#[derive(Default)]
struct Session {
    saved_percent: Option<i64>,
    link: Option<SinkLink>,
    soft_volume_off: Option<String>,
}

static SESSION: Mutex<Session> = Mutex::new(Session {
    saved_percent: None,
    link: None,
    soft_volume_off: None,
});
static APPLYING: AtomicBool = AtomicBool::new(false);

pub(crate) fn phone_level_to_percent(level: u8) -> i64 {
    (i64::from(level.min(127)) * 100 + 63) / 127
}

pub(crate) fn percent_to_phone_level(pct: i64) -> u8 {
    ((pct.clamp(0, 100) * 127 + 50) / 100) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SinkVolumeAction {
    FollowPhone,
    PushMaster,
    Restore,
    Hold,
}

pub(crate) fn sink_volume_action(
    connected: bool,
    playing: bool,
    phone_changed: bool,
    master_changed: bool,
) -> SinkVolumeAction {
    if !connected {
        return SinkVolumeAction::Restore;
    }
    if phone_changed || playing {
        return SinkVolumeAction::FollowPhone;
    }
    if master_changed {
        return SinkVolumeAction::PushMaster;
    }
    SinkVolumeAction::Hold
}

/// Снимок входящего потока приходит из наблюдателя BlueZ. Пока он есть,
/// станция живёт по громкости источника; когда поток пропал, возвращаем прежний Master.
pub(crate) fn update_link(link: Option<SinkLink>) {
    let Some(link) = link else {
        let (saved, had_link) = {
            let mut session = SESSION.lock().unwrap();
            let had_link = session.link.take().is_some();
            session.soft_volume_off = None;
            (session.saved_percent.take(), had_link)
        };
        if had_link && let Some(pct) = saved {
            restore_master(pct);
        }
        return;
    };

    let first = SESSION.lock().unwrap().link.is_none();
    if first {
        // Запоминаем уровень станции до подчинения источнику. Читаем его без блокировки.
        let saved = crate::speakervol::speaker_percent();
        let mut session = SESSION.lock().unwrap();
        if session.saved_percent.is_none() {
            session.saved_percent = saved;
        }
    }

    let phone_changed = {
        let session = SESSION.lock().unwrap();
        session
            .link
            .as_ref()
            .is_none_or(|prev| prev.level != link.level || prev.transport != link.transport)
    };
    let playing = link.playing;
    SESSION.lock().unwrap().link = Some(link.clone());

    // Программная громкость BlueALSA стала бы второй ступенью: звук тише дважды.
    disable_sink_soft_volume(&link.transport, &link.device);

    if sink_volume_action(true, playing, phone_changed, false) == SinkVolumeAction::FollowPhone {
        follow_phone(link.level);
    }
}

/// Вызывается из speakervol на каждое изменение Master (кнопки, ползунок, голос).
pub(crate) fn master_changed(pct: i64) {
    if APPLYING.load(Ordering::Acquire) {
        return;
    }
    let session = SESSION.lock().unwrap();
    let Some(link) = session.link.clone() else {
        return;
    };
    drop(session);
    match sink_volume_action(true, link.playing, false, true) {
        SinkVolumeAction::FollowPhone => follow_phone(link.level),
        SinkVolumeAction::PushMaster => push_master(pct, &link),
        _ => {}
    }
}

fn follow_phone(level: u8) {
    if crate::speakervol::is_ducked() {
        return;
    }
    let pct = normalize_percent(phone_level_to_percent(level));
    if crate::speakervol::speaker_percent() == Some(pct) {
        return;
    }
    apply_master(pct);
}

fn restore_master(pct: i64) {
    apply_master(pct);
}

fn apply_master(pct: i64) {
    APPLYING.store(true, Ordering::Release);
    let _ = crate::speakervol::set_volume_percent_from_sync(pct);
    APPLYING.store(false, Ordering::Release);
}

fn normalize_percent(pct: i64) -> i64 {
    (pct.clamp(0, 100) as f64 / 5.0).round() as i64 * 5
}

fn push_master(pct: i64, link: &SinkLink) {
    let want = percent_to_phone_level(pct);
    if want == link.level {
        return;
    }
    if set_transport_volume(&link.transport, want) {
        let mut session = SESSION.lock().unwrap();
        if let Some(current) = session.link.as_mut()
            && current.transport == link.transport
        {
            current.level = want;
        }
    }
}

/// Один вызов на новый транспорт: повторять его на каждый опрос незачем.
fn disable_sink_soft_volume(transport: &str, device: &str) {
    {
        let session = SESSION.lock().unwrap();
        if session.soft_volume_off.as_deref() == Some(transport) {
            return;
        }
    }
    if bluealsa_soft_volume_off(device) {
        let mut session = SESSION.lock().unwrap();
        session.soft_volume_off = Some(transport.to_owned());
    }
}

fn bluealsa_soft_volume_off(device: &str) -> bool {
    #[cfg(unix)]
    {
        let Some(token) = device.rsplit('/').next().and_then(|v| v.strip_prefix("dev_")) else {
            return false;
        };
        let path = format!("/org/bluealsa/hci0/dev_{token}/a2dpsnk/source");
        std::process::Command::new("dbus-send")
            .args([
                "--system",
                "--print-reply",
                "--reply-timeout=900",
                "--dest=org.bluealsa",
                &path,
                "org.freedesktop.DBus.Properties.Set",
                "string:org.bluealsa.PCM1",
                "string:SoftVolume",
                "variant:boolean:false",
            ])
            .output()
            .is_ok_and(|out| out.status.success())
    }
    #[cfg(not(unix))]
    {
        let _ = device;
        false
    }
}

fn set_transport_volume(path: &str, level: u8) -> bool {
    #[cfg(unix)]
    {
        let value = format!("variant:uint16:{level}");
        std::process::Command::new("dbus-send")
            .args([
                "--system",
                "--print-reply",
                "--reply-timeout=900",
                "--dest=org.bluez",
                path,
                "org.freedesktop.DBus.Properties.Set",
                "string:org.bluez.MediaTransport1",
                "string:Volume",
                &value,
            ])
            .output()
            .is_ok_and(|out| out.status.success())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, level);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_phone_level_onto_station_percent() {
        assert_eq!(phone_level_to_percent(127), 100);
        assert_eq!(phone_level_to_percent(0), 0);
        assert_eq!(phone_level_to_percent(63), 50);
        assert_eq!(percent_to_phone_level(100), 127);
        assert_eq!(percent_to_phone_level(0), 0);
        assert_eq!(percent_to_phone_level(50), 64);
    }

    #[test]
    fn follows_phone_while_playing_and_pushes_master_while_paused() {
        assert_eq!(
            sink_volume_action(true, true, true, false),
            SinkVolumeAction::FollowPhone
        );
        assert_eq!(
            sink_volume_action(true, true, false, true),
            SinkVolumeAction::FollowPhone
        );
        assert_eq!(
            sink_volume_action(true, false, false, true),
            SinkVolumeAction::PushMaster
        );
        assert_eq!(
            sink_volume_action(true, false, true, false),
            SinkVolumeAction::FollowPhone
        );
        assert_eq!(
            sink_volume_action(false, false, false, true),
            SinkVolumeAction::Restore
        );
    }

    #[test]
    fn rounds_station_percent_to_its_scale() {
        assert_eq!(normalize_percent(50), 50);
        assert_eq!(normalize_percent(63), 65);
        assert_eq!(normalize_percent(2), 0);
        assert_eq!(normalize_percent(98), 100);
    }
}
