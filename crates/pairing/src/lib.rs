//! «Устаревшее» сопряжение AirPlay (legacy pairing), как в `pairing.c` UxPlay.
//!
//! 1. `POST /pair-setup`: телефон шлёт свой ключ Ed25519 (32 байта),
//!    приёмник отвечает своим постоянным ключом Ed25519.
//! 2. `POST /pair-verify`, шаг 1 (`01 00 00 00` + X25519 телефона + Ed25519 телефона):
//!    приёмник создаёт временный ключ X25519, считает общий секрет, подписывает
//!    `свой X25519 ‖ X25519 телефона` и шифрует подпись AES-128-CTR.
//!    Ответ: свой X25519 (32) + зашифрованная подпись (64).
//! 3. `POST /pair-verify`, шаг 2 (`00 00 00 00` + 64 байта): подпись телефона над
//!    `X25519 телефона ‖ свой X25519`, зашифрованная тем же потоком CTR после
//!    первых 64 байт. Приёмник проверяет её ключом Ed25519 из шага 1.
//!
//! Ключ и IV AES: первые 16 байт `SHA-512(соль ‖ общий секрет)` с солями
//! `Pair-Verify-AES-Key` и `Pair-Verify-AES-IV`.
//!
//! Общий секрет X25519 дальше нужен FairPlay (этап 3) для ключей потока.

pub mod pin;

use aes::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha512};
use x25519_dalek::{PublicKey, StaticSecret};

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;

const SALT_KEY: &[u8] = b"Pair-Verify-AES-Key";
const SALT_IV: &[u8] = b"Pair-Verify-AES-IV";
pub const KEY_LEN: usize = 32;
pub const SIG_LEN: usize = 64;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("неверная длина данных: {got} байт, ожидалось {expected}")]
    BadLength { got: usize, expected: usize },
    #[error("неизвестный шаг pair-verify: {0:#04x}")]
    UnknownStep(u8),
    #[error("{0} не к месту: сопряжение в состоянии {1:?}")]
    OutOfOrder(&'static str, State),
    #[error("ключ Ed25519 телефона некорректен")]
    BadPeerKey,
    #[error("подпись телефона не прошла проверку")]
    BadSignature,
}

/// Состояние сопряжения в рамках одного RTSP-соединения.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Initial,
    Setup,
    Handshake,
    Verified,
}

/// Сопряжение одного соединения. Создаётся заново на каждое TCP-соединение.
pub struct PairSession {
    identity: SigningKey,
    state: State,
    ours: Option<(StaticSecret, PublicKey)>,
    theirs_x: Option<PublicKey>,
    theirs_ed: Option<VerifyingKey>,
    secret: Option<[u8; KEY_LEN]>,
    /// Ключ телефона, с которым обязан прийти pair-verify: из сопряжения по
    /// коду или из pair-setup запомненного телефона.
    pin_peer: Option<[u8; KEY_LEN]>,
}

fn check_len(data: &[u8], expected: usize) -> Result<(), PairingError> {
    if data.len() == expected {
        Ok(())
    } else {
        Err(PairingError::BadLength {
            got: data.len(),
            expected,
        })
    }
}

/// Первые 16 байт SHA-512(соль ‖ секрет).
fn derive16(salt: &[u8], secret: &[u8; KEY_LEN]) -> [u8; 16] {
    let hash = Sha512::new()
        .chain_update(salt)
        .chain_update(secret)
        .finalize();
    hash[..16].try_into().expect("SHA-512 длиннее 16 байт")
}

/// Поток AES-128-CTR для pair-verify.
pub fn verify_cipher(secret: &[u8; KEY_LEN]) -> impl StreamCipher {
    Aes128Ctr::new(
        &derive16(SALT_KEY, secret).into(),
        &derive16(SALT_IV, secret).into(),
    )
}

impl PairSession {
    pub fn new(identity: SigningKey) -> Self {
        Self {
            identity,
            state: State::Initial,
            ours: None,
            theirs_x: None,
            theirs_ed: None,
            secret: None,
            pin_peer: None,
        }
    }

    /// Сопряжение по коду прошло: дальше pair-verify с ключом `peer`.
    pub fn pin_paired(&mut self, peer: [u8; KEY_LEN]) {
        self.pin_peer = Some(peer);
        self.state = State::Setup;
    }

    /// pair-verify примем только с ключом `peer` (pair-setup запомненного
    /// телефона, когда нужен код).
    pub fn expect_peer(&mut self, peer: [u8; KEY_LEN]) {
        self.pin_peer = Some(peer);
    }

    /// Телефон уже сопряжён раньше (его ключ в списке): pair-verify без
    /// pair-setup, как в UxPlay с запомненными телефонами.
    pub fn allow_verify(&mut self) {
        if self.state == State::Initial {
            self.state = State::Setup;
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Общий секрет X25519; есть после шага 1 pair-verify.
    pub fn shared_secret(&self) -> Option<&[u8; KEY_LEN]> {
        self.secret.as_ref()
    }

    /// Ключ Ed25519 телефона (после шага 1 pair-verify).
    pub fn peer_ed25519(&self) -> Option<&VerifyingKey> {
        self.theirs_ed.as_ref()
    }

    /// `POST /pair-setup`: возвращает наш открытый ключ Ed25519.
    pub fn pair_setup(&mut self, body: &[u8]) -> Result<[u8; KEY_LEN], PairingError> {
        check_len(body, KEY_LEN)?;
        self.state = State::Setup;
        Ok(self.identity.verifying_key().to_bytes())
    }

    /// `POST /pair-verify`. Ответ на шаг 1 – 96 байт, на шаг 2 – пустой.
    pub fn pair_verify(&mut self, body: &[u8]) -> Result<Vec<u8>, PairingError> {
        match body.first() {
            None => Err(PairingError::BadLength {
                got: 0,
                expected: 4 + 2 * KEY_LEN,
            }),
            Some(1) => self.verify_step1(body).map(|r| r.to_vec()),
            Some(0) => self.verify_step2(body).map(|()| Vec::new()),
            Some(&b) => Err(PairingError::UnknownStep(b)),
        }
    }

    fn verify_step1(&mut self, body: &[u8]) -> Result<[u8; KEY_LEN + SIG_LEN], PairingError> {
        if !matches!(self.state, State::Setup | State::Handshake) {
            return Err(PairingError::OutOfOrder("pair-verify 1", self.state));
        }
        check_len(body, 4 + 2 * KEY_LEN)?;
        let theirs_x =
            PublicKey::from(<[u8; 32]>::try_from(&body[4..36]).expect("длина проверена"));
        let theirs_ed = VerifyingKey::from_bytes(body[36..68].try_into().expect("длина проверена"))
            .map_err(|_| PairingError::BadPeerKey)?;
        if self.pin_peer.is_some_and(|p| p != theirs_ed.to_bytes()) {
            return Err(PairingError::BadPeerKey);
        }

        let mut seed = [0u8; KEY_LEN];
        OsRng.fill_bytes(&mut seed);
        let our_secret = StaticSecret::from(seed);
        let our_x = PublicKey::from(&our_secret);
        let shared = our_secret.diffie_hellman(&theirs_x).to_bytes();

        let mut msg = [0u8; 2 * KEY_LEN];
        msg[..32].copy_from_slice(our_x.as_bytes());
        msg[32..].copy_from_slice(theirs_x.as_bytes());
        let mut sig = self.identity.sign(&msg).to_bytes();
        verify_cipher(&shared).apply_keystream(&mut sig);

        let mut reply = [0u8; KEY_LEN + SIG_LEN];
        reply[..32].copy_from_slice(our_x.as_bytes());
        reply[32..].copy_from_slice(&sig);

        self.ours = Some((our_secret, our_x));
        self.theirs_x = Some(theirs_x);
        self.theirs_ed = Some(theirs_ed);
        self.secret = Some(shared);
        self.state = State::Handshake;
        Ok(reply)
    }

    fn verify_step2(&mut self, body: &[u8]) -> Result<(), PairingError> {
        if self.state != State::Handshake {
            return Err(PairingError::OutOfOrder("pair-verify 2", self.state));
        }
        check_len(body, 4 + SIG_LEN)?;
        let (Some((_, our_x)), Some(theirs_x), Some(theirs_ed), Some(secret)) =
            (&self.ours, &self.theirs_x, &self.theirs_ed, &self.secret)
        else {
            return Err(PairingError::OutOfOrder("pair-verify 2", self.state));
        };

        let mut cipher = verify_cipher(secret);
        // Первые 64 байта потока ушли на нашу подпись в шаге 1.
        cipher.apply_keystream(&mut [0u8; SIG_LEN]);
        let mut sig = [0u8; SIG_LEN];
        sig.copy_from_slice(&body[4..]);
        cipher.apply_keystream(&mut sig);

        let mut msg = [0u8; 2 * KEY_LEN];
        msg[..32].copy_from_slice(theirs_x.as_bytes());
        msg[32..].copy_from_slice(our_x.as_bytes());
        theirs_ed
            .verify(&msg, &Signature::from_bytes(&sig))
            .map_err(|_| PairingError::BadSignature)?;
        self.state = State::Verified;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Клиент pair-verify, написанный по описанию протокола, – роль iPhone.
    struct Phone {
        ed: SigningKey,
        x_secret: StaticSecret,
    }

    impl Phone {
        fn new() -> Self {
            Self {
                ed: SigningKey::from_bytes(&rand::random()),
                x_secret: StaticSecret::from(rand::random::<[u8; 32]>()),
            }
        }
        fn x_pub(&self) -> PublicKey {
            PublicKey::from(&self.x_secret)
        }
        fn step1(&self) -> Vec<u8> {
            let mut b = vec![1, 0, 0, 0];
            b.extend_from_slice(self.x_pub().as_bytes());
            b.extend_from_slice(self.ed.verifying_key().as_bytes());
            b
        }
        /// Проверяет ответ приёмника и готовит шаг 2.
        fn step2(&self, reply: &[u8], receiver_ed: &VerifyingKey) -> Vec<u8> {
            assert_eq!(reply.len(), 96);
            let server_x = PublicKey::from(<[u8; 32]>::try_from(&reply[..32]).unwrap());
            let shared = self.x_secret.diffie_hellman(&server_x).to_bytes();
            let mut c = verify_cipher(&shared);
            let mut server_sig: [u8; 64] = reply[32..].try_into().unwrap();
            c.apply_keystream(&mut server_sig);
            let mut msg = Vec::new();
            msg.extend_from_slice(server_x.as_bytes());
            msg.extend_from_slice(self.x_pub().as_bytes());
            receiver_ed
                .verify(&msg, &Signature::from_bytes(&server_sig))
                .expect("подпись приёмника");

            let mut msg = Vec::new();
            msg.extend_from_slice(self.x_pub().as_bytes());
            msg.extend_from_slice(server_x.as_bytes());
            let mut sig = self.ed.sign(&msg).to_bytes();
            c.apply_keystream(&mut sig);
            let mut b = vec![0, 0, 0, 0];
            b.extend_from_slice(&sig);
            b
        }
    }

    fn receiver() -> (PairSession, VerifyingKey) {
        let key = SigningKey::from_bytes(&rand::random());
        let vk = key.verifying_key();
        (PairSession::new(key), vk)
    }

    #[test]
    fn full_handshake_succeeds() {
        let (mut rx, vk) = receiver();
        let phone = Phone::new();
        assert_eq!(
            rx.pair_setup(phone.ed.verifying_key().as_bytes()).unwrap(),
            vk.to_bytes()
        );
        let reply = rx.pair_verify(&phone.step1()).unwrap();
        let step2 = phone.step2(&reply, &vk);
        assert_eq!(rx.pair_verify(&step2).unwrap(), Vec::<u8>::new());
        assert_eq!(rx.state(), State::Verified);

        // Общий секрет совпадает с тем, что вычисляет телефон.
        let server_x = PublicKey::from(<[u8; 32]>::try_from(&reply[..32]).unwrap());
        assert_eq!(
            rx.shared_secret().unwrap(),
            &phone.x_secret.diffie_hellman(&server_x).to_bytes()
        );
    }

    #[test]
    fn rejects_forged_signature() {
        let (mut rx, vk) = receiver();
        let phone = Phone::new();
        rx.pair_setup(&[0; 32]).unwrap();
        let reply = rx.pair_verify(&phone.step1()).unwrap();
        let mut step2 = phone.step2(&reply, &vk);
        step2[10] ^= 0x01;
        assert_eq!(rx.pair_verify(&step2), Err(PairingError::BadSignature));
        assert_eq!(rx.state(), State::Handshake);
    }

    #[test]
    fn rejects_signature_from_other_key() {
        let (mut rx, vk) = receiver();
        let phone = Phone::new();
        let impostor = Phone {
            ed: SigningKey::from_bytes(&rand::random()),
            x_secret: phone.x_secret.clone(),
        };
        rx.pair_setup(&[0; 32]).unwrap();
        let reply = rx.pair_verify(&phone.step1()).unwrap();
        let step2 = impostor.step2(&reply, &vk);
        assert_eq!(rx.pair_verify(&step2), Err(PairingError::BadSignature));
    }

    #[test]
    fn enforces_order_and_lengths() {
        let (mut rx, _) = receiver();
        let phone = Phone::new();
        assert!(matches!(
            rx.pair_verify(&phone.step1()),
            Err(PairingError::OutOfOrder(..))
        ));
        assert!(matches!(
            rx.pair_setup(&[0; 31]),
            Err(PairingError::BadLength { .. })
        ));
        rx.pair_setup(&[0; 32]).unwrap();
        assert!(matches!(
            rx.pair_verify(&[0; 68]),
            Err(PairingError::OutOfOrder(..))
        ));
        assert!(matches!(
            rx.pair_verify(&[1; 10]),
            Err(PairingError::BadLength { .. })
        ));
        assert_eq!(
            rx.pair_verify(&[7, 0, 0, 0]),
            Err(PairingError::UnknownStep(7))
        );
        assert!(matches!(
            rx.pair_verify(&[]),
            Err(PairingError::BadLength { .. })
        ));
    }

    #[test]
    fn random_input_never_panics() {
        use rand::{Rng, RngCore};
        let mut rng = rand::thread_rng();
        for _ in 0..2000 {
            let (mut rx, _) = receiver();
            let _ = rx.pair_setup(&[0; 32]);
            let len = rng.gen_range(0..140);
            let mut buf = vec![0u8; len];
            rng.fill_bytes(&mut buf);
            if let Some(b) = buf.first_mut() {
                *b = rng.gen_range(0..3);
            }
            let _ = rx.pair_verify(&buf);
            let _ = rx.pair_verify(&buf);
        }
    }
}
