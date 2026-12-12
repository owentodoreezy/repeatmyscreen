//! Декодер AAC-ELD против FFmpeg на потоках с конфигурацией iPhone (см. testdata/README.md).

use audio::{AudioConfig, EldDecoder};

fn frames(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        out.push(&data[pos + 2..pos + 2 + len]);
        pos += 2 + len;
    }
    out
}

fn check(eld: &[u8], pcm: &[u8]) {
    let reference: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
        .collect();
    let mut dec = EldDecoder::new(AudioConfig::parse(&AudioConfig::IPHONE).unwrap());
    let mut out = vec![0f32; 960];
    let mut max = 0f32;
    let frames = frames(eld);
    assert_eq!(frames.len(), 60);
    for (i, f) in frames.iter().enumerate() {
        dec.decode(f, &mut out).unwrap();
        for (s, r) in out.iter().zip(&reference[i * 960..(i + 1) * 960]) {
            max = max.max((s - r).abs());
        }
    }
    // Эталон округлён до 16 бит: расхождение – в пределах одного шага.
    assert!(max <= 1.0 / 32768.0, "расхождение с FFmpeg {max}");
}

#[test]
fn matches_ffmpeg_64k_with_noise_substitution() {
    check(
        include_bytes!("data/eld-64k.eld"),
        include_bytes!("data/eld-64k.pcm"),
    );
}

#[test]
fn matches_ffmpeg_256k_with_escape_codes() {
    check(
        include_bytes!("data/eld-256k.eld"),
        include_bytes!("data/eld-256k.pcm"),
    );
}

#[test]
fn iphone_config() {
    let c = AudioConfig::parse(&AudioConfig::IPHONE).unwrap();
    assert_eq!((c.sample_rate, c.channels), (44100, 2));
    // AAC-LC – не наш случай.
    assert!(AudioConfig::parse(&[0x12, 0x10]).is_err());
    assert!(AudioConfig::parse(&[]).is_err());
}

#[test]
fn garbage_gives_error_and_silence() {
    let mut dec = EldDecoder::new(AudioConfig::parse(&AudioConfig::IPHONE).unwrap());
    let mut out = vec![1f32; 960];
    assert!(dec.decode(&[0xff; 3], &mut out).is_err());
    assert!(out.iter().all(|&s| s == 0.0));
    // После ошибки декодер продолжает работать.
    let data = include_bytes!("data/eld-64k.eld");
    dec.decode(frames(data)[0], &mut out).unwrap();
}

/// Потерянный кадр посреди звука: хвост затухает, а не обрывается.
#[test]
fn concealment_fades_out() {
    let data = include_bytes!("data/eld-256k.eld");
    let mut dec = EldDecoder::new(AudioConfig::parse(&AudioConfig::IPHONE).unwrap());
    let mut out = vec![0f32; 960];
    for f in &frames(data)[..30] {
        dec.decode(f, &mut out).unwrap();
    }
    let last = out[958..].to_vec();
    let mut tail = vec![0f32; 960];
    dec.conceal(&mut tail);
    // Первый сэмпл замены продолжает звук, к концу – тишина.
    let jump = (tail[0] - last[0]).abs().max((tail[1] - last[1]).abs());
    let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(jump < peak * 0.5, "скачок {jump} при пике {peak}");
    dec.conceal(&mut tail);
    dec.conceal(&mut tail);
    dec.conceal(&mut tail);
    assert!(tail.iter().all(|s| s.abs() < 1e-6));
    // Испорченный кадр – то же, что потерянный.
    dec.decode(&[0xff; 3], &mut tail).unwrap_err();
}
