//! Сопряжение по коду (SRP): шаги 2 и 3 с любыми A, доказательством,
//! зашифрованным ключом и меткой.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pairing::pin::{Group, PinServer};

fuzz_target!(|data: &[u8]| {
    // A, доказательство, epk, метка – по байту длины перед каждым.
    let mut parts = Vec::new();
    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let n = usize::from(len).min(tail.len());
        parts.push(&tail[..n]);
        rest = &tail[n..];
    }
    let get = |i: usize| parts.get(i).copied().unwrap_or_default();
    let mut srv =
        PinServer::with_secrets(Group::rfc5054_2048(), "AA:BB", "1234", &[0x5a; 16], &[0x33; 32]);
    let _ = srv.verify(get(0), get(1));
    let _ = srv.exchange(get(2), get(3), &[9; 32]);
});
