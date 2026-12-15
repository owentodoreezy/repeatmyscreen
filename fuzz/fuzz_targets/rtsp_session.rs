//! Сессия RTSP целиком: поток байт режется на запросы, каждый обрабатывает
//! настоящий `Receiver` (без кода) – /info, pair-setup, pair-verify,
//! fp-setup, SETUP, параметры, TEARDOWN.
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rtsp::{parse_request, Receiver, ReceiverConfig, Service};

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

fn receiver() -> &'static Receiver {
    static R: OnceLock<Receiver> = OnceLock::new();
    R.get_or_init(|| {
        Receiver::new(
            discovery::DeviceIdentity::from_parts([2, 0, 0, 0, 0, 1], [7; 32]),
            ReceiverConfig::default(),
        )
    })
}

fuzz_target!(|data: &[u8]| {
    // SETUP открывает сокеты и задачи tokio: нужен контекст рантайма.
    let _rt = runtime().enter();
    let r = receiver();
    let mut session = r.open("192.0.2.1:5000".parse().unwrap());
    let mut buf = data;
    while let Ok(Some((req, used))) = parse_request(buf) {
        assert!(used > 0 && used <= buf.len());
        let reply = r.handle(&mut session, &req);
        let _ = reply.response.to_bytes(&req.protocol);
        buf = &buf[used..];
    }
});
