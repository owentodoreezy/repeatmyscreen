//! FairPlay (`POST /fp-setup`), этапы 2–3.
//!
//! Обмен из двух сообщений, как в `fairplay_playfair.c` UxPlay:
//! 1. 16 байт → один из четырёх готовых ответов по 142 байта (по режиму в байте 14);
//! 2. 164 байта → 12 байт заголовка + последние 20 байт запроса.
//!    Само сообщение (keymsg) сохраняем: на этапе 3 C-код playfair
//!    расшифрует им `ekey` из SETUP.
//!
//! Расшифровку `ekey` делает C-код playfair (`third_party/playfair`).
//! В него попадает только keymsg, прошедший проверку режима (байт 12 < 4):
//! при режиме 4 и выше playfair читает за границей своей таблицы.
//!
//! FairPlay v2 (байт 4 = 0x02) нужен только приложению «Музыка» на macOS,
//! для повтора экрана с iPhone он не используется.

mod tables;

use std::sync::Mutex;

pub const EKEY_LEN: usize = 72;
pub const AES_KEY_LEN: usize = 16;

extern "C" {
    fn playfair_decrypt(message3: *mut u8, cipher_text: *mut u8, key_out: *mut u8);
}

/// Глобальные таблицы playfair объявлены изменяемыми: вызываем по одному.
static PLAYFAIR: Mutex<()> = Mutex::new(());

pub const SETUP_LEN: usize = 16;
pub const HANDSHAKE_LEN: usize = 164;
pub const KEYMSG_LEN: usize = HANDSHAKE_LEN;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FairPlayError {
    #[error("неверная длина fp-setup: {0} байт (ожидалось 16 или 164)")]
    BadLength(usize),
    #[error("версия FairPlay {0:#04x} не поддерживается")]
    UnsupportedVersion(u8),
    #[error("неизвестный режим FairPlay {0}")]
    BadMode(u8),
    #[error("ekey пришёл до завершения обмена fp-setup")]
    NoKeyMessage,
}

#[derive(Default)]
pub struct FairPlay {
    keymsg: Option<[u8; KEYMSG_LEN]>,
}

impl FairPlay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Обрабатывает тело `POST /fp-setup` и возвращает тело ответа.
    pub fn fp_setup(&mut self, req: &[u8]) -> Result<Vec<u8>, FairPlayError> {
        match req.len() {
            SETUP_LEN => self.setup(req),
            HANDSHAKE_LEN => self.handshake(req),
            n => Err(FairPlayError::BadLength(n)),
        }
    }

    fn setup(&mut self, req: &[u8]) -> Result<Vec<u8>, FairPlayError> {
        self.keymsg = None;
        if req[4] != 0x03 {
            return Err(FairPlayError::UnsupportedVersion(req[4]));
        }
        let mode = req[14];
        let reply = tables::REPLY_MESSAGE
            .get(usize::from(mode))
            .ok_or(FairPlayError::BadMode(mode))?;
        Ok(reply.to_vec())
    }

    fn handshake(&mut self, req: &[u8]) -> Result<Vec<u8>, FairPlayError> {
        self.keymsg = None;
        if req[4] != 0x03 {
            return Err(FairPlayError::UnsupportedVersion(req[4]));
        }
        if req[12] >= 4 {
            return Err(FairPlayError::BadMode(req[12]));
        }
        let mut keymsg = [0u8; KEYMSG_LEN];
        keymsg.copy_from_slice(req);
        self.keymsg = Some(keymsg);

        let mut reply = Vec::with_capacity(32);
        reply.extend_from_slice(&tables::FP_HEADER);
        reply.extend_from_slice(&req[144..164]);
        Ok(reply)
    }

    /// Сообщение второго шага; нужно для расшифровки `ekey`.
    pub fn key_message(&self) -> Option<&[u8; KEYMSG_LEN]> {
        self.keymsg.as_ref()
    }

    /// Расшифровывает `ekey` (72 байта из первого SETUP) в 16-байтный ключ AES.
    pub fn decrypt_key(&self, ekey: &[u8; EKEY_LEN]) -> Result<[u8; AES_KEY_LEN], FairPlayError> {
        let keymsg = self.keymsg.as_ref().ok_or(FairPlayError::NoKeyMessage)?;
        Ok(decrypt_raw(keymsg, ekey))
    }
}

fn decrypt_raw(keymsg: &[u8; KEYMSG_LEN], ekey: &[u8; EKEY_LEN]) -> [u8; AES_KEY_LEN] {
    debug_assert!(keymsg[12] < 4, "режим проверяется в handshake");
    // C-функция принимает изменяемые указатели: отдаём ей копии.
    let mut msg = *keymsg;
    let mut cipher = *ekey;
    let mut out = [0u8; AES_KEY_LEN];
    let _guard = PLAYFAIR.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: буферы ровно тех размеров, которые читает и пишет playfair
    // (164, 72 и 16 байт), режим в msg[12] проверен (< 4).
    unsafe { playfair_decrypt(msg.as_mut_ptr(), cipher.as_mut_ptr(), out.as_mut_ptr()) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_req(version: u8, mode: u8) -> [u8; 16] {
        let mut r = [
            0x46, 0x50, 0x4c, 0x59, version, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, mode, 0xbb,
        ];
        r[4] = version;
        r
    }

    fn handshake_req(mode: u8) -> [u8; 164] {
        let mut r = [0u8; 164];
        r[..12].copy_from_slice(&[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x03, 0, 0, 0, 0, 0x98]);
        r[12] = mode;
        for (i, b) in r[144..].iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        r
    }

    #[test]
    fn setup_returns_table_for_each_mode() {
        let mut fp = FairPlay::new();
        for mode in 0..4u8 {
            let reply = fp.fp_setup(&setup_req(3, mode)).unwrap();
            assert_eq!(reply.len(), 142);
            assert_eq!(&reply[..4], b"FPLY");
            // Номер режима повторяется в 14-м байте ответа.
            assert_eq!(reply[13], mode);
        }
    }

    #[test]
    fn handshake_echoes_tail_and_keeps_keymsg() {
        let mut fp = FairPlay::new();
        fp.fp_setup(&setup_req(3, 1)).unwrap();
        let req = handshake_req(1);
        let reply = fp.fp_setup(&req).unwrap();
        assert_eq!(reply.len(), 32);
        assert_eq!(&reply[..12], &tables::FP_HEADER);
        assert_eq!(&reply[12..], &req[144..]);
        assert_eq!(fp.key_message().unwrap(), &req);
    }

    /// Псевдослучайные данные как в эталонной программе на C.
    fn lcg_bytes(seed: u32) -> ([u8; 164], [u8; 72]) {
        let mut st = seed;
        let mut next = || {
            st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (st >> 24) as u8
        };
        let mut km = [0u8; 164];
        km.iter_mut().for_each(|b| *b = next());
        km[12] &= 3;
        let mut ek = [0u8; 72];
        ek.iter_mut().for_each(|b| *b = next());
        (km, ek)
    }

    /// Эталон получен оригинальным C-кодом UxPlay, собранным отдельно
    /// (gcc, AddressSanitizer + UBSan). Тест ловит ошибки в обёртке:
    /// перепутанные аргументы, не те длины, не та сборка.
    #[test]
    fn playfair_matches_uxplay_reference() {
        let expected = [
            "67ab58d38c2f1b6824dee8f34f281e50",
            "645a8466286bad0baeac21e0c5a66d15",
            "0554c5bcdf153e992124ffff46430c78",
        ];
        for (seed, want) in (1..=3).zip(expected) {
            let (km, ek) = lcg_bytes(seed);
            let got: String = decrypt_raw(&km, &ek)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(got, want, "seed {seed}");
        }
    }

    #[test]
    fn decrypt_needs_handshake() {
        let mut fp = FairPlay::new();
        assert_eq!(fp.decrypt_key(&[0; 72]), Err(FairPlayError::NoKeyMessage));
        fp.fp_setup(&setup_req(3, 1)).unwrap();
        fp.fp_setup(&handshake_req(1)).unwrap();
        assert!(fp.decrypt_key(&[0; 72]).is_ok());
    }

    #[test]
    fn decrypt_from_many_threads() {
        let (km, ek) = lcg_bytes(1);
        let want = decrypt_raw(&km, &ek);
        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(move || decrypt_raw(&km, &ek)))
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), want);
        }
    }

    #[test]
    fn rejects_bad_input() {
        let mut fp = FairPlay::new();
        assert_eq!(fp.fp_setup(&[0; 15]), Err(FairPlayError::BadLength(15)));
        assert_eq!(
            fp.fp_setup(&setup_req(2, 0)),
            Err(FairPlayError::UnsupportedVersion(2))
        );
        assert_eq!(
            fp.fp_setup(&setup_req(3, 4)),
            Err(FairPlayError::BadMode(4))
        );
        assert_eq!(
            fp.fp_setup(&handshake_req(9)),
            Err(FairPlayError::BadMode(9))
        );
        assert!(fp.key_message().is_none());
    }
}
