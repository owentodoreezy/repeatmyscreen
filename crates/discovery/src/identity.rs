//! Идентичность приёмника: псевдо-MAC (`deviceid`) и ключ Ed25519 (`pk`).
//!
//! Создаётся один раз при первом запуске и хранится в файле. Если ключ
//! поменяется, iPhone увидит «другое» устройство и потребует сопряжение
//! заново, поэтому файл пишем атомарно.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;

/// Имя файла с идентичностью внутри каталога данных (`%APPDATA%\RepeatMyScreen`).
pub const IDENTITY_FILE: &str = "identity.bin";

const MAGIC: &[u8; 4] = b"AMID";
const FORMAT_VERSION: u8 = 1;
/// MAGIC + версия + 6 байт MAC + 32 байта seed Ed25519.
const FILE_LEN: usize = 4 + 1 + 6 + 32;

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("ошибка ввода-вывода: {0}")]
    Io(#[from] io::Error),
    #[error("файл идентичности повреждён: {0}")]
    Corrupt(&'static str),
}

#[derive(Clone)]
pub struct DeviceIdentity {
    hw_addr: [u8; 6],
    signing_key: SigningKey,
}

impl std::fmt::Debug for DeviceIdentity {
    // Секретный ключ в журнал не попадает.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id())
            .field("pk", &self.public_key_hex())
            .finish()
    }
}

impl DeviceIdentity {
    /// Новая случайная идентичность.
    pub fn generate() -> Self {
        let mut hw_addr = [0u8; 6];
        OsRng.fill_bytes(&mut hw_addr);
        // Локально администрируемый (бит 1) unicast-адрес (бит 0 сброшен):
        // такой не совпадёт с MAC реальной сетевой карты.
        hw_addr[0] = (hw_addr[0] | 0x02) & !0x01;
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);
        Self {
            hw_addr,
            signing_key: SigningKey::from_bytes(&seed),
        }
    }

    pub fn from_parts(hw_addr: [u8; 6], seed: [u8; 32]) -> Self {
        Self {
            hw_addr,
            signing_key: SigningKey::from_bytes(&seed),
        }
    }

    /// Читает идентичность из `dir`, а если файла нет – создаёт и сохраняет.
    pub fn load_or_create(dir: &Path) -> Result<Self, IdentityError> {
        let path = dir.join(IDENTITY_FILE);
        match fs::read(&path) {
            Ok(bytes) => Self::decode(&bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let id = Self::generate();
                id.save(dir)?;
                Ok(id)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Атомарная запись: во временный файл, затем переименование.
    pub fn save(&self, dir: &Path) -> Result<(), IdentityError> {
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!("{IDENTITY_FILE}.tmp"));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&self.encode())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, dir.join(IDENTITY_FILE))?;
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(FILE_LEN);
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_VERSION);
        out.extend_from_slice(&self.hw_addr);
        out.extend_from_slice(&self.signing_key.to_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, IdentityError> {
        if bytes.len() != FILE_LEN {
            return Err(IdentityError::Corrupt("неверная длина"));
        }
        if &bytes[..4] != MAGIC {
            return Err(IdentityError::Corrupt("неверная сигнатура"));
        }
        if bytes[4] != FORMAT_VERSION {
            return Err(IdentityError::Corrupt("неизвестная версия формата"));
        }
        let hw_addr: [u8; 6] = bytes[5..11].try_into().expect("длина проверена");
        let seed: [u8; 32] = bytes[11..43].try_into().expect("длина проверена");
        Ok(Self::from_parts(hw_addr, seed))
    }

    pub fn hw_addr(&self) -> [u8; 6] {
        self.hw_addr
    }

    /// `deviceid` для `_airplay._tcp`: `aa:bb:cc:dd:ee:ff`
    /// (строчные, через двоеточие – как `utils_hwaddr_airplay` в UxPlay).
    pub fn device_id(&self) -> String {
        self.hw_addr
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// Префикс имени службы `_raop._tcp`: `AABBCCDDEEFF`
    /// (заглавные, без разделителей – как `utils_hwaddr_raop`).
    pub fn raop_prefix(&self) -> String {
        self.hw_addr.iter().map(|b| format!("{b:02X}")).collect()
    }

    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    /// `pk` для TXT-записей: открытый ключ Ed25519, 64 hex-символа.
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.verifying_key().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> DeviceIdentity {
        DeviceIdentity::from_parts([0x02, 0x1a, 0xb3, 0x4c, 0xd5, 0xef], [7u8; 32])
    }

    #[test]
    fn formats_device_ids_like_uxplay() {
        let id = fixed();
        assert_eq!(id.device_id(), "02:1a:b3:4c:d5:ef");
        assert_eq!(id.raop_prefix(), "021AB34CD5EF");
        assert_eq!(id.public_key_hex().len(), 64);
    }

    #[test]
    fn generated_mac_is_local_unicast() {
        for _ in 0..100 {
            let mac = DeviceIdentity::generate().hw_addr();
            assert_eq!(mac[0] & 0x03, 0x02, "{mac:02x?}");
        }
    }

    #[test]
    fn load_or_create_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let a = DeviceIdentity::load_or_create(dir.path()).unwrap();
        let b = DeviceIdentity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.hw_addr(), b.hw_addr());
        assert_eq!(a.public_key_hex(), b.public_key_hex());
        assert!(!dir.path().join(format!("{IDENTITY_FILE}.tmp")).exists());
    }

    #[test]
    fn rejects_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(IDENTITY_FILE), b"garbage").unwrap();
        assert!(matches!(
            DeviceIdentity::load_or_create(dir.path()),
            Err(IdentityError::Corrupt(_))
        ));
    }

    /// Сохранённое зерно даёт тот же открытый ключ при любой версии
    /// ed25519-dalek: иначе сопряжённые телефоны перестанут узнавать ПК.
    /// Вектор 1 из RFC 8032, раздел 7.1.
    #[test]
    fn seed_gives_rfc8032_public_key() {
        let seed: [u8; 32] =
            hex::decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
                .unwrap()
                .try_into()
                .unwrap();
        let id = DeviceIdentity::from_parts([2, 0, 0, 0, 0, 1], seed);
        assert_eq!(
            id.public_key_hex(),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
    }

    #[test]
    fn debug_hides_secret() {
        let id = fixed();
        let secret = hex::encode(id.signing_key().to_bytes());
        assert!(!format!("{id:?}").contains(&secret));
    }
}
