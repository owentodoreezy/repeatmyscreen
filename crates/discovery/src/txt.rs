//! TXT-записи mDNS для `_raop._tcp` и `_airplay._tcp`.
//!
//! Значения и порядок ключей взяты из UxPlay (`lib/dnssdint.h`,
//! `lib/dns_sd/dns_sd.c`): с ними iPhone принимает приёмник за Apple TV
//! и включает «устаревший» режим протокола (бит 27 в `features`).

use crate::identity::DeviceIdentity;

/// Порт RTSP/HTTP. Обе службы объявляются на нём, как в UxPlay.
pub const DEFAULT_PORT: u16 = 7000;

pub const SERVICE_RAOP: &str = "_raop._tcp";
pub const SERVICE_AIRPLAY: &str = "_airplay._tcp";

/// Биты возможностей. Бит 27 = «поддерживает legacy pairing».
pub const FEATURES_LO: u32 = 0x5A7F_FEE6;
pub const FEATURES_HI: u32 = 0x0;
const _: () = assert!(FEATURES_LO & (1 << 27) != 0);

pub const MODEL: &str = "AppleTV3,2";
pub const SOURCE_VERSION: &str = "220.68";
const AIRPLAY_PI: &str = "2e388006-13ba-4041-9a67-25dd4a43d536";

/// Имя по умолчанию, если пользователь оставил поле пустым.
pub const DEFAULT_NAME: &str = "RepeatMyScreen";

/// Предел длины имени в байтах UTF-8: метка DNS – 63 байта, из них
/// 13 занимает префикс `AABBCCDDEEFF@` у `_raop._tcp`.
pub const MAX_NAME_BYTES: usize = 63 - 13;

/// Делает из введённого имени допустимое имя экземпляра службы:
/// убирает пробелы по краям, заменяет точки и управляющие символы на `-`
/// (DNS-SD API Windows считает точку разделителем меток) и обрезает
/// до [`MAX_NAME_BYTES`] по границе символа.
pub fn sanitize_device_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c == '.' || c == '\\' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let mut end = cleaned.len().min(MAX_NAME_BYTES);
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let out = cleaned[..end].trim_end();
    if out.is_empty() {
        DEFAULT_NAME.to_owned()
    } else {
        out.to_owned()
    }
}

/// Как приёмник требует подтверждения подключения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PinMode {
    /// Без PIN (по умолчанию в версии 1.0).
    #[default]
    None,
    /// ПК показывает четырёхзначный код, пользователь вводит его на iPhone.
    OnscreenPin,
}

/// Упорядоченный набор пар `ключ=значение`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TxtRecord(Vec<(&'static str, String)>);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("запись TXT «{0}» длиннее 255 байт")]
pub struct TxtTooLong(pub &'static str);

impl TxtRecord {
    fn push(&mut self, key: &'static str, value: impl Into<String>) {
        self.0.push((key, value.into()));
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (*k, v.as_str()))
    }

    /// Формат RDATA записи TXT (RFC 6763 §6): строки `ключ=значение`,
    /// перед каждой – байт длины.
    pub fn to_wire(&self) -> Result<Vec<u8>, TxtTooLong> {
        let mut out = Vec::new();
        for (k, v) in &self.0 {
            let len = k.len() + 1 + v.len();
            let len = u8::try_from(len).map_err(|_| TxtTooLong(k))?;
            out.push(len);
            out.extend_from_slice(k.as_bytes());
            out.push(b'=');
            out.extend_from_slice(v.as_bytes());
        }
        Ok(out)
    }
}

fn features() -> String {
    format!("0x{FEATURES_LO:X},0x{FEATURES_HI:X}")
}

/// Всё, что нужно для регистрации одной службы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    pub instance_name: String,
    pub service_type: &'static str,
    pub port: u16,
    pub txt: TxtRecord,
}

impl ServiceInfo {
    /// `_raop._tcp`: имя экземпляра `AABBCCDDEEFF@<имя>`.
    pub fn raop(id: &DeviceIdentity, name: &str, port: u16, pin: PinMode) -> Self {
        let name = sanitize_device_name(name);
        let mut t = TxtRecord::default();
        t.push("ch", "2"); // каналов звука
        t.push("cn", "0,1,2,3"); // кодеки: PCM, ALAC, AAC, AAC-ELD
        t.push("da", "true");
        t.push("et", "0,3,5"); // шифрование: нет, FairPlay, FairPlay SAPv2.5
        t.push("vv", "2");
        t.push("ft", features());
        t.push("am", MODEL);
        t.push("md", "0,1,2"); // метаданные: текст, обложка, прогресс
        t.push("rhd", "5.6.0.0");
        match pin {
            PinMode::None => {
                t.push("pw", "false");
                t.push("sf", "0x4");
            }
            PinMode::OnscreenPin => {
                t.push("pw", "true");
                t.push("sf", "0x8c"); // бит 3 = «нужен PIN»
            }
        }
        t.push("sr", "44100");
        t.push("ss", "16");
        t.push("sv", "false");
        t.push("tp", "UDP");
        t.push("txtvers", "1");
        t.push("vs", SOURCE_VERSION);
        t.push("vn", "65537");
        t.push("pk", id.public_key_hex());
        Self {
            instance_name: format!("{}@{}", id.raop_prefix(), name),
            service_type: SERVICE_RAOP,
            port,
            txt: t,
        }
    }

    /// `_airplay._tcp`: имя экземпляра – имя устройства как есть.
    pub fn airplay(id: &DeviceIdentity, name: &str, port: u16, pin: PinMode) -> Self {
        let name = sanitize_device_name(name);
        let mut t = TxtRecord::default();
        t.push("deviceid", id.device_id());
        t.push("features", features());
        t.push(
            "pw",
            if pin == PinMode::None {
                "false"
            } else {
                "true"
            },
        );
        t.push("flags", "0x4");
        t.push("model", MODEL);
        t.push("pk", id.public_key_hex());
        t.push("pi", AIRPLAY_PI);
        t.push("srcvers", SOURCE_VERSION);
        t.push("vv", "2");
        Self {
            instance_name: name.to_owned(),
            service_type: SERVICE_AIRPLAY,
            port,
            txt: t,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> DeviceIdentity {
        DeviceIdentity::from_parts([0x02, 0x1a, 0xb3, 0x4c, 0xd5, 0xef], [7u8; 32])
    }

    #[test]
    fn raop_matches_uxplay() {
        let s = ServiceInfo::raop(&id(), "Мой ПК", DEFAULT_PORT, PinMode::None);
        assert_eq!(s.instance_name, "021AB34CD5EF@Мой ПК");
        assert_eq!(s.service_type, "_raop._tcp");
        assert_eq!(s.port, 7000);
        let keys: Vec<_> = s.txt.entries().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            [
                "ch", "cn", "da", "et", "vv", "ft", "am", "md", "rhd", "pw", "sf", "sr", "ss",
                "sv", "tp", "txtvers", "vs", "vn", "pk"
            ]
        );
        assert_eq!(s.txt.get("ft"), Some("0x5A7FFEE6,0x0"));
        assert_eq!(s.txt.get("pw"), Some("false"));
        assert_eq!(s.txt.get("sf"), Some("0x4"));
        assert_eq!(s.txt.get("pk"), Some(id().public_key_hex().as_str()));
    }

    #[test]
    fn airplay_matches_uxplay() {
        let s = ServiceInfo::airplay(&id(), "Мой ПК", DEFAULT_PORT, PinMode::None);
        assert_eq!(s.instance_name, "Мой ПК");
        assert_eq!(s.txt.get("deviceid"), Some("02:1a:b3:4c:d5:ef"));
        assert_eq!(s.txt.get("features"), Some("0x5A7FFEE6,0x0"));
        assert_eq!(s.txt.get("flags"), Some("0x4"));
        assert_eq!(s.txt.get("model"), Some("AppleTV3,2"));
        assert_eq!(s.txt.get("srcvers"), Some("220.68"));
    }

    #[test]
    fn pin_mode_changes_flags() {
        let r = ServiceInfo::raop(&id(), "x", DEFAULT_PORT, PinMode::OnscreenPin);
        assert_eq!(r.txt.get("pw"), Some("true"));
        assert_eq!(r.txt.get("sf"), Some("0x8c"));
        let a = ServiceInfo::airplay(&id(), "x", DEFAULT_PORT, PinMode::OnscreenPin);
        assert_eq!(a.txt.get("pw"), Some("true"));
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_device_name("  Мой ПК  "), "Мой ПК");
        assert_eq!(sanitize_device_name("v1.0 box"), "v1-0 box");
        assert_eq!(sanitize_device_name("a\\b\tc"), "a-b-c");
        assert_eq!(sanitize_device_name("   "), DEFAULT_NAME);
        // 30 кириллических букв = 60 байт: обрезка до 50 байт ровно по букве.
        let long = "Ж".repeat(30);
        let s = sanitize_device_name(&long);
        assert_eq!(s, "Ж".repeat(25));
        let r = ServiceInfo::raop(&id(), &long, DEFAULT_PORT, PinMode::None);
        assert!(r.instance_name.len() <= 63);
    }

    #[test]
    fn wire_format_is_length_prefixed() {
        let mut t = TxtRecord::default();
        t.push("ch", "2");
        t.push("pw", "false");
        assert_eq!(t.to_wire().unwrap(), b"\x04ch=2\x08pw=false");
    }

    #[test]
    fn wire_rejects_long_values() {
        let mut t = TxtRecord::default();
        t.push("pk", "a".repeat(300));
        assert_eq!(t.to_wire(), Err(TxtTooLong("pk")));
    }

    #[test]
    fn real_records_fit_wire_format() {
        for pin in [PinMode::None, PinMode::OnscreenPin] {
            ServiceInfo::raop(&id(), "Мой ПК", DEFAULT_PORT, pin)
                .txt
                .to_wire()
                .unwrap();
            ServiceInfo::airplay(&id(), "Мой ПК", DEFAULT_PORT, pin)
                .txt
                .to_wire()
                .unwrap();
        }
    }
}
