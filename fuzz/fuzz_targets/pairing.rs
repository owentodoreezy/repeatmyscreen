//! pair-setup / pair-verify в любом порядке и с любыми телами.
#![no_main]

use ed25519_dalek::SigningKey;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut s = pairing::PairSession::new(SigningKey::from_bytes(&[7; 32]));
    // Шаги: байт действия, байт длины, тело.
    let mut rest = data;
    while let [op, len, tail @ ..] = rest {
        let n = usize::from(*len).min(tail.len());
        let body = &tail[..n];
        match op % 4 {
            0 => {
                let _ = s.pair_setup(body);
            }
            1 => {
                let _ = s.pair_verify(body);
            }
            2 => s.allow_verify(),
            _ => {
                if let Ok(k) = <[u8; 32]>::try_from(body) {
                    s.expect_peer(k);
                }
            }
        }
        let _ = s.shared_secret();
        rest = &tail[n..];
    }
});
