//! FairPlay: оба сообщения fp-setup и расшифровка ekey кодом playfair на C.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut fp = fairplay::FairPlay::new();
    let _ = fp.fp_setup(data);
    if data.len() < fairplay::HANDSHAKE_LEN + fairplay::EKEY_LEN {
        return;
    }
    // Сообщение 2 с допустимыми версией и режимом – чтобы дойти до C-кода.
    let mut msg = data[..fairplay::HANDSHAKE_LEN].to_vec();
    msg[4] = 0x03;
    msg[12] %= 4;
    fp.fp_setup(&msg).unwrap();
    let ekey: [u8; fairplay::EKEY_LEN] = data
        [fairplay::HANDSHAKE_LEN..fairplay::HANDSHAKE_LEN + fairplay::EKEY_LEN]
        .try_into()
        .unwrap();
    let _ = fp.decrypt_key(&ekey);
});
