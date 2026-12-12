//! Декодер Media Foundation на настоящем H.264, как от iPhone: поток с «поворотом»,
//! новый декодер на каждый формат (как в окне). Кадры сверяются с ffmpeg:
//! H.264 любой правильный декодер восстанавливает бит в бит.
//!
//! Эталоны: `ffmpeg -i поток.h264 -autoscale 0 -f rawvideo -pix_fmt yuv420p` –
//! без `-autoscale 0` ffmpeg растягивает кадры после поворота к первому размеру.
#![cfg(windows)]

use mirror_win::decoder::{DecoderMode, MfDecoder};
use stream::h264::avcc_to_annexb;
use stream::sim::{phone_chunks, PhoneChunk};
use viewer::{AccessUnit, Decoder, Frame};

/// 12 кадров 64×48, затем 12 кадров 48×64; эталон – все кадры целиком (I420).
const ROTATE: &[u8] = include_bytes!("../../stream/tests/data/rotate.h264");
const ROTATE_YUV: &[u8] = include_bytes!("rotate.yuv");

/// Размеры как у iPhone с нашим 1920×1080: 500×1080 и 1920×888, оба с обрезкой
/// (высота кодируется 1088 и 896). По 4 кадра; эталон – FNV-1a кадра в I420.
const IPHONE: &[u8] = include_bytes!("iphone-sizes.h264");
const IPHONE_FNV: [(u32, u32, u64); 8] = [
    (500, 1080, 0xa76d9862d3318e1a),
    (500, 1080, 0xd40f3308b37e5bf4),
    (500, 1080, 0xc4a2ced50f8c8f66),
    (500, 1080, 0xcee8e7bea78a6848),
    (1920, 888, 0x74632432d7c2e957),
    (1920, 888, 0x44468048de10ade2),
    (1920, 888, 0x7667ed7662fa9553),
    (1920, 888, 0xbc67e697898f911d),
];

/// Видимая часть кадра NV12 в виде I420 (Y, затем U, затем V), как пишет ffmpeg.
fn to_i420(f: &Frame) -> Vec<u8> {
    let (w, h, stride) = (f.width as usize, f.height as usize, f.stride as usize);
    let mut out = Vec::with_capacity(w * h * 3 / 2);
    for y in 0..h {
        out.extend_from_slice(&f.data[y * stride..y * stride + w]);
    }
    for plane in 0..2 {
        for y in 0..h / 2 {
            let row = f.uv_offset + y * stride;
            out.extend((0..w / 2).map(|x| f.data[row + 2 * x + plane]));
        }
    }
    out
}

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Прогоняет поток через декодер, пересоздавая его на каждом новом формате.
/// Размер кадра – видимый, из SPS (буфер декодера бывает выровнен до 16).
fn decode_all(sample: &[u8], mode: DecoderMode) -> Vec<Frame> {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("info")
        .try_init();
    let mut out = Vec::new();
    let mut decoder: Option<MfDecoder> = None;
    let mut pending = None;
    let mut size = (0, 0);
    let keep = |out: &mut Vec<Frame>, frames: Vec<Frame>, size: (u32, u32)| {
        for mut f in frames {
            eprintln!("кадр {}: {f:?}", out.len());
            assert!(f.width >= size.0 && f.height >= size.1, "{f:?}");
            (f.width, f.height) = size;
            f.validate().expect("кадр цел");
            out.push(f);
        }
    };
    for chunk in phone_chunks(sample) {
        match chunk {
            PhoneChunk::Config(cfg) => {
                let sps = cfg.sps_info().unwrap();
                // Старый декодер отдаёт то, что придержал.
                if let Some(mut d) = decoder.take() {
                    keep(&mut out, d.finish().expect("остаток кадров"), size);
                }
                let d = MfDecoder::create(&sps, mode).expect("декодер создан");
                eprintln!("{}: {sps}", d.describe());
                decoder = Some(d);
                size = (sps.width, sps.height);
                pending = Some((cfg.annexb(), sps));
            }
            PhoneChunk::Frame { mut data, keyframe } => {
                avcc_to_annexb(&mut data).unwrap();
                let (data, new_format) = match pending.take() {
                    Some((mut cfg, sps)) => {
                        cfg.extend_from_slice(&data);
                        (cfg, Some(sps))
                    }
                    None => (data, None),
                };
                let au = AccessUnit {
                    data,
                    keyframe,
                    ntp_timestamp: 0,
                    new_format,
                };
                let frames = decoder
                    .as_mut()
                    .unwrap()
                    .decode(&au)
                    .expect("кадр декодирован");
                keep(&mut out, frames, size);
            }
        }
    }
    if let Some(mut d) = decoder {
        keep(&mut out, d.finish().expect("остаток кадров"), size);
    }
    out
}

fn check_rotate(frames: &[Frame]) {
    // Режим низкой задержки: каждый кадр выходит сразу, ничего не копится.
    assert_eq!(frames.len(), 24);
    let mut at = 0;
    for (i, f) in frames.iter().enumerate() {
        let want = if i < 12 { (64, 48) } else { (48, 64) };
        assert_eq!((f.width, f.height), want, "кадр {i}");
        let got = to_i420(f);
        let reference = &ROTATE_YUV[at..at + got.len()];
        at += got.len();
        let diff = got.iter().zip(reference).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 0, "кадр {i}: {diff} байт отличаются от эталона");
    }
    assert_eq!(at, ROTATE_YUV.len());
}

fn check_iphone(frames: &[Frame]) {
    assert_eq!(frames.len(), IPHONE_FNV.len());
    for (i, (f, &(w, h, hash))) in frames.iter().zip(&IPHONE_FNV).enumerate() {
        assert_eq!((f.width, f.height), (w, h), "кадр {i}");
        assert_eq!(
            fnv1a(&to_i420(f)),
            hash,
            "кадр {i} {w}×{h} отличается от эталона"
        );
    }
}

#[test]
fn software_decoder_decodes_rotation() {
    check_rotate(&decode_all(ROTATE, DecoderMode::Software));
}

/// На машине без видеокарты (как CI) аппаратный путь откатывается на программный.
#[test]
fn auto_decoder_decodes_rotation() {
    check_rotate(&decode_all(ROTATE, DecoderMode::Auto));
}

#[test]
fn software_decoder_decodes_iphone_sizes() {
    check_iphone(&decode_all(IPHONE, DecoderMode::Software));
}

#[test]
fn auto_decoder_decodes_iphone_sizes() {
    check_iphone(&decode_all(IPHONE, DecoderMode::Auto));
}
