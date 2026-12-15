//! Сопряжение по PIN-коду (`/pair-pin-start`, `/pair-setup-pin`), как в UxPlay
//! (`lib/srp.c`, `lib/pairing.c`, вариант Apple):
//!
//! 1. Телефон: `{method: "pin", user: <id>}`. Приёмник создаёт верификатор
//!    SRP-6a из `user` и кода, отвечает `{pk: B, salt: s}`.
//! 2. Телефон: `{pk: A, proof: M1}`. Приёмник проверяет M1 – так видно, что
//!    код введён верно, – и отвечает `{proof: M2}`.
//! 3. Телефон: `{epk, authTag}` – его ключ Ed25519, зашифрованный AES-128-GCM
//!    ключом из сессии SRP. Приёмник отвечает своим ключом так же.
//!
//! SRP-6a: группа 2048 бит из RFC 5054, SHA-1, `k = H(N | PAD(g))`,
//! `u = H(PAD(A) | PAD(B))`, `x = H(s | H(I ":" P))`. Отличие Apple – ключ
//! сессии в 40 байт: `K = H(S | 00000000) | H(S | 00000001)`.
//! Числа в хэшах M1 и M2 – без ведущих нулей.

use aes_gcm::aead::{AeadInPlace, KeyInit};
pub use num_bigint::BigUint;
use rand::RngCore;
use sha1::Sha1;
use sha2::{Digest, Sha512};
use subtle::ConstantTimeEq;

use crate::KEY_LEN;

/// Длина доказательств M1 и M2 (SHA-1).
pub const PROOF_LEN: usize = 20;
/// Ключ сессии SRP в варианте Apple: два SHA-1.
pub const SESSION_KEY_LEN: usize = 40;
pub const TAG_LEN: usize = 16;

const N_2048: &str = "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4\
A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF60\
95179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF\
747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B907\
8717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB37861\
60279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DB\
FBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";

/// AES-128-GCM с 16-байтным IV, как у Apple.
type Aes128Gcm16 = aes_gcm::AesGcm<aes::Aes128, aes_gcm::aead::consts::U16>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PinError {
    #[error("код введён неверно")]
    WrongPin,
    #[error("открытый ключ телефона A недопустим")]
    BadPublicKey,
    #[error("неверная длина {what}: {got} байт")]
    BadLength { what: &'static str, got: usize },
    #[error("шаг {0} не к месту")]
    OutOfOrder(u8),
    #[error("ключ телефона не расшифровался (чужой ключ сессии)")]
    BadTag,
}

/// Группа SRP: модуль и образующая.
#[derive(Clone)]
pub struct Group {
    n: BigUint,
    g: BigUint,
}

impl Group {
    /// 2048 бит из RFC 5054 – её ждёт iPhone.
    pub fn rfc5054_2048() -> Self {
        Self {
            n: BigUint::parse_bytes(N_2048.as_bytes(), 16).expect("константа"),
            g: BigUint::from(2u8),
        }
    }

    /// Произвольная группа (для проверочных векторов).
    pub fn new(n_hex: &str, g: u32) -> Self {
        Self {
            n: BigUint::parse_bytes(n_hex.as_bytes(), 16).expect("шестнадцатеричное число"),
            g: BigUint::from(g),
        }
    }

    /// Модуль N.
    pub fn n(&self) -> &BigUint {
        &self.n
    }

    /// Образующая g.
    pub fn g(&self) -> &BigUint {
        &self.g
    }

    fn len(&self) -> usize {
        self.n.to_bytes_be().len()
    }

    /// Число, дополненное нулями слева до длины N.
    fn pad(&self, x: &BigUint) -> Vec<u8> {
        let b = x.to_bytes_be();
        let mut out = vec![0u8; self.len().saturating_sub(b.len())];
        out.extend_from_slice(&b);
        out
    }

    /// `k = H(N | PAD(g))`.
    pub fn k(&self) -> BigUint {
        let h = Sha1::new()
            .chain_update(self.n.to_bytes_be())
            .chain_update(self.pad(&self.g))
            .finalize();
        BigUint::from_bytes_be(&h)
    }

    /// `u = H(PAD(A) | PAD(B))`.
    pub fn u(&self, a: &BigUint, b: &BigUint) -> BigUint {
        let h = Sha1::new()
            .chain_update(self.pad(a))
            .chain_update(self.pad(b))
            .finalize();
        BigUint::from_bytes_be(&h)
    }
}

/// `x = H(s | H(I ":" P))`.
pub fn x(salt: &[u8], user: &[u8], password: &[u8]) -> BigUint {
    let inner = Sha1::new()
        .chain_update(user)
        .chain_update(b":")
        .chain_update(password)
        .finalize();
    let h = Sha1::new()
        .chain_update(trim(salt))
        .chain_update(inner)
        .finalize();
    BigUint::from_bytes_be(&h)
}

/// Байты числа без ведущих нулей (как `BN_bn2bin`).
fn trim(b: &[u8]) -> &[u8] {
    let first = b.iter().position(|&x| x != 0).unwrap_or(b.len());
    &b[first..]
}

/// Ключ сессии Apple: `H(S | 00000000) | H(S | 00000001)`.
pub fn session_key(s: &BigUint) -> [u8; SESSION_KEY_LEN] {
    let s = s.to_bytes_be();
    let mut k = [0u8; SESSION_KEY_LEN];
    k[..20].copy_from_slice(
        &Sha1::new()
            .chain_update(&s)
            .chain_update([0, 0, 0, 0])
            .finalize(),
    );
    k[20..].copy_from_slice(
        &Sha1::new()
            .chain_update(&s)
            .chain_update([0, 0, 0, 1])
            .finalize(),
    );
    k
}

/// `M1 = H(H(N) xor H(g) | H(I) | s | A | B | K)`.
pub fn m1(
    group: &Group,
    user: &[u8],
    salt: &[u8],
    a: &BigUint,
    b: &BigUint,
    k: &[u8; SESSION_KEY_LEN],
) -> [u8; PROOF_LEN] {
    let hn = Sha1::digest(group.n.to_bytes_be());
    let hg = Sha1::digest(group.g.to_bytes_be());
    let mut xor = [0u8; PROOF_LEN];
    for (i, x) in xor.iter_mut().enumerate() {
        *x = hn[i] ^ hg[i];
    }
    Sha1::new()
        .chain_update(xor)
        .chain_update(Sha1::digest(user))
        .chain_update(trim(salt))
        .chain_update(a.to_bytes_be())
        .chain_update(b.to_bytes_be())
        .chain_update(k)
        .finalize()
        .into()
}

/// `M2 = H(A | M1 | K)`.
pub fn m2(a: &BigUint, m1: &[u8; PROOF_LEN], k: &[u8; SESSION_KEY_LEN]) -> [u8; PROOF_LEN] {
    Sha1::new()
        .chain_update(a.to_bytes_be())
        .chain_update(m1)
        .chain_update(k)
        .finalize()
        .into()
}

/// Ключ и IV AES-GCM для обмена ключами Ed25519 (шаг 3).
pub fn exchange_cipher(k: &[u8; SESSION_KEY_LEN]) -> ([u8; 16], [u8; 16]) {
    let derive = |salt: &[u8]| -> [u8; 16] {
        let h = Sha512::new().chain_update(salt).chain_update(k).finalize();
        h[..16].try_into().expect("SHA-512 длиннее 16 байт")
    };
    let key = derive(b"Pair-Setup-AES-Key");
    let mut iv = derive(b"Pair-Setup-AES-IV");
    iv[15] = iv[15].wrapping_add(1);
    (key, iv)
}

/// Шифрует 32 байта AES-128-GCM; возвращает (шифр, метку).
pub fn seal(key: &[u8; 16], iv: &[u8; 16], data: &[u8; KEY_LEN]) -> ([u8; KEY_LEN], [u8; TAG_LEN]) {
    let cipher = Aes128Gcm16::new(key.into());
    let mut buf = *data;
    let tag = cipher
        .encrypt_in_place_detached(iv.into(), b"", &mut buf)
        .expect("32 байта шифруются всегда");
    (buf, tag.into())
}

/// Расшифровывает 32 байта; `None` – метка не сошлась.
pub fn open(
    key: &[u8; 16],
    iv: &[u8; 16],
    data: &[u8; KEY_LEN],
    tag: &[u8; TAG_LEN],
) -> Option<[u8; KEY_LEN]> {
    let cipher = Aes128Gcm16::new(key.into());
    let mut buf = *data;
    cipher
        .decrypt_in_place_detached(iv.into(), b"", &mut buf, tag.into())
        .ok()?;
    Some(buf)
}

/// Случайный четырёхзначный код.
pub fn random_pin() -> String {
    use rand::Rng;
    format!("{:04}", rand::rngs::OsRng.gen_range(0..10_000u32))
}

/// Итог шага 3.
#[derive(Debug, PartialEq, Eq)]
pub struct Exchanged {
    /// Ключ Ed25519 телефона.
    pub phone_key: [u8; KEY_LEN],
    /// Наш ключ, зашифрованный для телефона.
    pub sealed: [u8; KEY_LEN],
    pub tag: [u8; TAG_LEN],
}

/// Сервер сопряжения по коду в одном соединении.
pub struct PinServer {
    group: Group,
    user: Vec<u8>,
    salt: Vec<u8>,
    v: BigUint,
    b: BigUint,
    big_b: BigUint,
    key: Option<[u8; SESSION_KEY_LEN]>,
}

impl PinServer {
    /// Шаг 1: верификатор из имени телефона и кода. Ответ – [`Self::public_key`]
    /// и [`Self::salt`].
    pub fn new(user: &str, pin: &str) -> Self {
        let mut rng = rand::rngs::OsRng;
        let mut salt = [0u8; 16];
        rng.fill_bytes(&mut salt);
        // Без ведущего нуля: длина соли тогда однозначна.
        salt[0] |= 1;
        let mut b = [0u8; 32];
        rng.fill_bytes(&mut b);
        Self::with_secrets(Group::rfc5054_2048(), user, pin, &salt, &b)
    }

    /// То же с заданными солью и секретом `b` (для проверок).
    pub fn with_secrets(group: Group, user: &str, pin: &str, salt: &[u8], b: &[u8]) -> Self {
        let v = group
            .g
            .modpow(&x(salt, user.as_bytes(), pin.as_bytes()), &group.n);
        let b = BigUint::from_bytes_be(b);
        let big_b = (group.k() * &v + group.g.modpow(&b, &group.n)) % &group.n;
        Self {
            user: user.as_bytes().to_vec(),
            salt: trim(salt).to_vec(),
            v,
            b,
            big_b,
            key: None,
            group,
        }
    }

    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// B без ведущих нулей, как его отдаёт UxPlay.
    pub fn public_key(&self) -> Vec<u8> {
        self.big_b.to_bytes_be()
    }

    /// Шаг 2: проверяет доказательство телефона. Ответ – M2.
    pub fn verify(&mut self, a: &[u8], proof: &[u8]) -> Result<[u8; PROOF_LEN], PinError> {
        if proof.len() != PROOF_LEN {
            return Err(PinError::BadLength {
                what: "proof",
                got: proof.len(),
            });
        }
        let g = &self.group;
        let a = BigUint::from_bytes_be(a);
        if (&a % &g.n) == BigUint::ZERO {
            return Err(PinError::BadPublicKey);
        }
        let u = g.u(&a, &self.big_b);
        let s = (&a * self.v.modpow(&u, &g.n)).modpow(&self.b, &g.n);
        let k = session_key(&s);
        let expected = m1(g, &self.user, &self.salt, &a, &self.big_b, &k);
        // Сравнение за постоянное время: по времени ответа не понять, сколько
        // байт доказательства совпало.
        if !bool::from(expected.as_slice().ct_eq(proof)) {
            return Err(PinError::WrongPin);
        }
        self.key = Some(k);
        Ok(m2(&a, &expected, &k))
    }

    /// Шаг 3: расшифровывает ключ Ed25519 телефона и шифрует наш.
    pub fn exchange(
        &mut self,
        epk: &[u8],
        tag: &[u8],
        ours: &[u8; KEY_LEN],
    ) -> Result<Exchanged, PinError> {
        let k = self.key.take().ok_or(PinError::OutOfOrder(3))?;
        let epk: &[u8; KEY_LEN] = epk.try_into().map_err(|_| PinError::BadLength {
            what: "epk",
            got: epk.len(),
        })?;
        let tag: &[u8; TAG_LEN] = tag.try_into().map_err(|_| PinError::BadLength {
            what: "authTag",
            got: tag.len(),
        })?;
        let (key, mut iv) = exchange_cipher(&k);
        let theirs = open(&key, &iv, epk, tag).ok_or(PinError::BadTag)?;
        // Ответ шифруется со следующим IV (так в UxPlay).
        iv[15] = iv[15].wrapping_add(1);
        let (sealed, our_tag) = seal(&key, &iv, ours);
        Ok(Exchanged {
            phone_key: theirs,
            sealed,
            tag: our_tag,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn num(s: &str) -> BigUint {
        BigUint::from_bytes_be(&hex(s))
    }

    /// Проверочные значения RFC 5054, приложение B (группа 1024 бит, SHA-1).
    #[test]
    fn rfc5054_vectors() {
        let g = Group::new(
            "EEAF0AB9ADB38DD69C33F80AFA8FC5E86072618775FF3C0B9EA2314C9C256576D674DF7496\
             EA81D3383B4813D692C6E0E0D5D8E250B98BE48E495C1D6089DAD15DC7D7B46154D6B6CE8E\
             F4AD69B15D4982559B297BCF1885C529F566660E57EC68EDBC3C05726CC02FD4CBF4976EAA\
             9AFD5138FE8376435B9FC61D2FC0EB06E3",
            2,
        );
        let salt = hex("BEB25379 D1A8581E B5A72767 3A2441EE");
        assert_eq!(g.k(), num("7556AA04 5AEF2CDD 07ABAF0F 665C3E81 8913186F"));
        let x = x(&salt, b"alice", b"password123");
        assert_eq!(x, num("94B7555A ABE9127C C58CCF49 93DB6CF8 4D16C124"));
        let b = hex("E487CB59 D31AC550 471E81F0 0F6928E0 1DDA08E9 74A004F4 9E61F5D1 05284D20");
        let a = num("60975527 035CF2AD 1989806F 0407210B C81EDC04 E2762A56 AFD529DD DA2D4393");
        let srv = PinServer::with_secrets(g.clone(), "alice", "password123", &salt, &b);
        let big_a = g.g.modpow(&a, &g.n);
        let u = g.u(&big_a, &srv.big_b);
        assert_eq!(u, num("CE38B959 3487DA98 554ED47D 70A7AE5F 462EF019"));
        // S со стороны телефона: (B - k·g^x)^(a + u·x).
        let gx = g.g.modpow(&x, &g.n);
        let base = (&srv.big_b + &g.n * 2u8 - (g.k() * gx) % &g.n) % &g.n;
        let s_client = base.modpow(&(&a + &u * &x), &g.n);
        let s_server = (&big_a * srv.v.modpow(&u, &g.n)).modpow(&srv.b, &g.n);
        assert_eq!(s_client, s_server);
        assert_eq!(
            s_server.to_bytes_be()[..8],
            hex("B0DC82BA BCF30674")[..],
            "S из RFC 5054"
        );
    }

    /// Телефон по описанию протокола: проходит все три шага с верным кодом.
    struct Phone {
        a: BigUint,
        big_a: BigUint,
    }

    impl Phone {
        fn new() -> Self {
            let g = Group::rfc5054_2048();
            let mut a = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut a);
            let a = BigUint::from_bytes_be(&a);
            Self {
                big_a: g.g.modpow(&a, &g.n),
                a,
            }
        }

        /// M1 и K по B и соли.
        fn proof(&self, user: &str, pin: &str, salt: &[u8], b: &[u8]) -> ([u8; 20], [u8; 40]) {
            let g = Group::rfc5054_2048();
            let big_b = BigUint::from_bytes_be(b);
            let x = x(salt, user.as_bytes(), pin.as_bytes());
            let u = g.u(&self.big_a, &big_b);
            let kv = (g.k() * g.g.modpow(&x, &g.n)) % &g.n;
            let base = (&big_b + &g.n - kv) % &g.n;
            let s = base.modpow(&(&self.a + &u * &x), &g.n);
            let k = session_key(&s);
            (m1(&g, user.as_bytes(), salt, &self.big_a, &big_b, &k), k)
        }
    }

    #[test]
    fn phone_pairs_with_right_pin() {
        let user = "AA:BB:CC:DD:EE:FF";
        let mut srv = PinServer::new(user, "4821");
        let phone = Phone::new();
        let (proof, k) = phone.proof(user, "4821", srv.salt(), &srv.public_key());
        let m2_got = srv.verify(&phone.big_a.to_bytes_be(), &proof).unwrap();
        assert_eq!(m2_got, m2(&phone.big_a, &proof, &k));

        let phone_pk = [7u8; 32];
        let (key, iv) = exchange_cipher(&k);
        let (epk, tag) = seal(&key, &iv, &phone_pk);
        let ours = [9u8; 32];
        let x = srv.exchange(&epk, &tag, &ours).unwrap();
        assert_eq!(x.phone_key, phone_pk);
        let mut iv2 = iv;
        iv2[15] = iv2[15].wrapping_add(1);
        assert_eq!(open(&key, &iv2, &x.sealed, &x.tag), Some(ours));
        // Второй раз шаг 3 не проходит.
        assert_eq!(
            srv.exchange(&epk, &tag, &ours),
            Err(PinError::OutOfOrder(3))
        );
    }

    #[test]
    fn wrong_pin_is_rejected() {
        let user = "phone";
        let mut srv = PinServer::new(user, "1111");
        let phone = Phone::new();
        let (proof, _) = phone.proof(user, "1112", srv.salt(), &srv.public_key());
        assert_eq!(
            srv.verify(&phone.big_a.to_bytes_be(), &proof),
            Err(PinError::WrongPin)
        );
        // Без верного кода к шагу 3 не пройти.
        assert_eq!(
            srv.exchange(&[0; 32], &[0; 16], &[0; 32]),
            Err(PinError::OutOfOrder(3))
        );
        // A = 0 и A = N запрещены.
        let n = Group::rfc5054_2048().n.to_bytes_be();
        assert_eq!(srv.verify(&n, &proof), Err(PinError::BadPublicKey));
        assert_eq!(srv.verify(&[0], &proof), Err(PinError::BadPublicKey));
        assert!(matches!(
            srv.verify(&[1], &[0; 3]),
            Err(PinError::BadLength { .. })
        ));
    }

    #[test]
    fn pins_have_four_digits() {
        for _ in 0..50 {
            let p = random_pin();
            assert_eq!(p.len(), 4);
            assert!(p.chars().all(|c| c.is_ascii_digit()));
        }
    }
}
