//! Ключи потока (этап 3), как в `raop_handlers.h` и `mirror_buffer.c` UxPlay.
//!
//! 1. playfair расшифровывает `ekey` из первого SETUP → 16 байт.
//! 2. Если было сопряжение: ключ = первые 16 байт SHA-512(ключ ‖ общий секрет X25519).
//!    Это ключ звука (AES-128-CBC с IV = `eiv`), см. [`AudioCipher`].
//! 3. Видео: SHA-512(`"AirPlayStreamKey<id>"` ‖ ключ) и SHA-512(`"AirPlayStreamIV<id>"` ‖ ключ),
//!    по 16 байт, где `<id>` – `streamConnectionID` десятичным беззнаковым числом.

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, KeyIvInit, StreamCipher};
use sha2::{Digest, Sha512};

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;

fn sha512_16(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finalize()[..16]
        .try_into()
        .expect("SHA-512 длиннее 16 байт")
}

/// Ключ сессии из ключа FairPlay и общего секрета pair-verify.
/// Без сопряжения (секрета нет) ключ используется как есть.
pub fn session_key(fairplay_key: &[u8; 16], ecdh_secret: Option<&[u8; 32]>) -> [u8; 16] {
    match ecdh_secret {
        Some(s) => sha512_16(&[fairplay_key, s]),
        None => *fairplay_key,
    }
}

/// `streamConnectionID` из plist. Телефон может прислать отрицательное число;
/// UxPlay читает его как беззнаковое 64-битное (те же биты), так же делаем и мы.
pub fn stream_connection_id(signed_or_unsigned: i128) -> Option<u64> {
    if signed_or_unsigned < 0 {
        i64::try_from(signed_or_unsigned).ok().map(|v| v as u64)
    } else {
        u64::try_from(signed_or_unsigned).ok()
    }
}

/// Ключ и IV AES-CTR видеопотока.
pub fn video_key_iv(session_key: &[u8; 16], stream_connection_id: u64) -> ([u8; 16], [u8; 16]) {
    let key = sha512_16(&[
        format!("AirPlayStreamKey{stream_connection_id}").as_bytes(),
        session_key,
    ]);
    let iv = sha512_16(&[
        format!("AirPlayStreamIV{stream_connection_id}").as_bytes(),
        session_key,
    ]);
    (key, iv)
}

/// Расшифровка видео. Поток AES-CTR непрерывен через все пакеты
/// одного соединения: недоиспользованный остаток блока переходит в следующий пакет.
pub struct VideoDecryptor {
    cipher: Aes128Ctr,
}

impl VideoDecryptor {
    pub fn new(session_key: &[u8; 16], stream_connection_id: u64) -> Self {
        let (key, iv) = video_key_iv(session_key, stream_connection_id);
        Self {
            cipher: Aes128Ctr::new(&key.into(), &iv.into()),
        }
    }

    pub fn decrypt(&mut self, payload: &mut [u8]) {
        self.cipher.apply_keystream(payload);
    }
}

/// Шифр звука, как `raop_buffer_decrypt` в UxPlay: AES-128-CBC заново с IV
/// в каждом пакете, шифруются только целые блоки по 16 байт, хвост открыт.
pub struct AudioCipher {
    aes: aes::Aes128,
    iv: [u8; 16],
}

impl AudioCipher {
    pub fn new(session_key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            aes: aes::Aes128::new(session_key.into()),
            iv: *iv,
        }
    }

    pub fn decrypt(&self, payload: &mut [u8]) {
        let mut prev = self.iv;
        for block in payload.as_chunks_mut::<16>().0 {
            let cipher = *block;
            self.aes.decrypt_block(block.into());
            block.iter_mut().zip(prev).for_each(|(b, p)| *b ^= p);
            prev = cipher;
        }
    }

    /// Обратное к [`Self::decrypt`]: для имитатора телефона и тестов.
    pub fn encrypt(&self, payload: &mut [u8]) {
        let mut prev = self.iv;
        for block in payload.as_chunks_mut::<16>().0 {
            block.iter_mut().zip(prev).for_each(|(b, p)| *b ^= p);
            self.aes.encrypt_block(block.into());
            prev = *block;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // Эталоны посчитаны независимо: Python hashlib.
    #[test]
    fn session_key_matches_reference() {
        let ecdh: [u8; 32] = core::array::from_fn(|i| 100 + i as u8);
        assert_eq!(
            hex(&session_key(&[0xaa; 16], Some(&ecdh))),
            "39aa31de6e2858ec98413dd6e522e815"
        );
        assert_eq!(session_key(&[0xaa; 16], None), [0xaa; 16]);
    }

    #[test]
    fn video_keys_match_reference() {
        let k: [u8; 16] = core::array::from_fn(|i| i as u8);
        let (key, iv) = video_key_iv(&k, 1_234_567_890_123);
        assert_eq!(hex(&key), "69801fdd13292287b75a4d6d9cc8bb08");
        assert_eq!(hex(&iv), "f8d1b846b198406b71dc3b187220b6e7");
        let (key, iv) = video_key_iv(&k, stream_connection_id(-1).unwrap());
        assert_eq!(hex(&key), "0f41b45422b2a9fa3970b7dea5121a9d");
        assert_eq!(hex(&iv), "8dc9a97f111cbe9acf908231e24856e4");
    }

    #[test]
    fn connection_id_conversion() {
        assert_eq!(stream_connection_id(5), Some(5));
        assert_eq!(stream_connection_id(-1), Some(u64::MAX));
        assert_eq!(stream_connection_id(i128::from(u64::MAX)), Some(u64::MAX));
        assert_eq!(stream_connection_id(i128::from(u64::MAX) + 1), None);
        assert_eq!(stream_connection_id(i128::from(i64::MIN) - 1), None);
    }

    /// Расшифровка кусками разной длины даёт то же, что и целиком:
    /// так ведёт себя `mirror_buffer_decrypt` в UxPlay с переносом остатка блока.
    #[test]
    fn keystream_continues_across_packets() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mut whole = data.clone();
        VideoDecryptor::new(&[1; 16], 42).decrypt(&mut whole);
        let mut parts = data.clone();
        let mut d = VideoDecryptor::new(&[1; 16], 42);
        let mut off = 0;
        for len in [5, 16, 17, 1, 300, 661] {
            d.decrypt(&mut parts[off..off + len]);
            off += len;
        }
        assert_eq!(off, data.len());
        assert_eq!(parts, whole);
    }

    /// Эталон – `openssl enc -aes-128-cbc -nopad`; хвост из 8 байт не шифруется.
    #[test]
    fn audio_cbc_matches_openssl() {
        let key: [u8; 16] = core::array::from_fn(|i| i as u8);
        let iv: [u8; 16] = core::array::from_fn(|i| 0xf0 + i as u8);
        let plain: Vec<u8> = (0..40u32).map(|i| (i * 13 + 5) as u8).collect();
        let c = AudioCipher::new(&key, &iv);
        let mut data = plain.clone();
        c.encrypt(&mut data);
        assert_eq!(
            hex(&data[..32]),
            "64ebb50e1fbd0dcafe48e0cdef1de54aa0b7d18a1c3da7f7152da292721573c9"
        );
        assert_eq!(data[32..], plain[32..]);
        c.decrypt(&mut data);
        assert_eq!(data, plain);
        // Каждый пакет начинается с того же IV.
        let mut again = plain.clone();
        c.encrypt(&mut again);
        assert_eq!(hex(&again[..16]), "64ebb50e1fbd0dcafe48e0cdef1de54a");
    }
}
