//! Видеопоток: 128 байт заголовка + данные, как по TCP от телефона.
//! Кадры расшифровываются и переводятся в Annex B, SPS/PPS разбираются.
#![no_main]

use libfuzzer_sys::fuzz_target;
use stream::{PacketHeader, HEADER_LEN};

fuzz_target!(|data: &[u8]| {
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let mut pipeline = rtsp::media::VideoPipeline::new(&[1; 16], 1, tx);
    let mut rest = data;
    while rest.len() >= HEADER_LEN {
        let raw: [u8; HEADER_LEN] = rest[..HEADER_LEN].try_into().unwrap();
        rest = &rest[HEADER_LEN..];
        let Ok(header) = PacketHeader::parse(raw) else {
            break;
        };
        let _ = header.video_size();
        let _ = header.stream_paused();
        let n = header.payload_size.min(rest.len());
        let payload = rest[..n].to_vec();
        rest = &rest[n..];
        if let Some(au) = pipeline.handle(&header, payload) {
            assert!(au.data.len() >= 4);
        }
    }
});
