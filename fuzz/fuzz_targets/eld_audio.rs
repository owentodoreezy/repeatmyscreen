//! Звук: RTP и управляющие пакеты по UDP, конфигурация и кадры AAC-ELD.
#![no_main]

use audio::{AudioConfig, EldDecoder};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = rtsp::audio::parse_rtp(data);
    let _ = rtsp::audio::parse_control(data);
    // Первые 4 байта – конфигурация (AudioSpecificConfig), если разбирается;
    // иначе как у iPhone. Дальше кадры: байт длины + данные.
    let config = data
        .get(..4)
        .and_then(|asc| AudioConfig::parse(asc).ok())
        .unwrap_or_else(|| AudioConfig::parse(&AudioConfig::IPHONE).unwrap());
    let mut dec = EldDecoder::new(config);
    let mut out = vec![0f32; audio::eld::FRAME_LEN * config.channels];
    let mut rest = data.get(4..).unwrap_or_default();
    while let Some((&len, tail)) = rest.split_first() {
        let n = usize::from(len).min(tail.len());
        let _ = dec.decode(&tail[..n], &mut out);
        assert!(out.iter().all(|s| s.is_finite()), "не число в выходе");
        rest = &tail[n..];
    }
    dec.conceal(&mut out);
});
