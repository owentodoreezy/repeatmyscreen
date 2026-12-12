//! Настоящий поток x264 с «поворотом»: 12 кадров 64×48, затем 12 кадров 48×64.
//! Режем его как телефон, переводим обратно и сравниваем NAL-единицы.

use stream::h264::{avcc_to_annexb, parse_sps, split_annexb};
use stream::sim::{phone_chunks, PhoneChunk};

const SAMPLE: &[u8] = include_bytes!("data/rotate.h264");

#[test]
fn phone_packets_roundtrip_to_same_stream() {
    let chunks = phone_chunks(SAMPLE);
    // x264 повторяет SPS/PPS перед каждым ключевым кадром; размеров два.
    let mut configs: Vec<_> = chunks
        .iter()
        .filter_map(|c| match c {
            PhoneChunk::Config(c) => Some(c.sps_info().unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(configs.len(), 4);
    configs.dedup();
    assert_eq!(
        configs
            .iter()
            .map(|i| (i.width, i.height))
            .collect::<Vec<_>>(),
        [(64, 48), (48, 64)]
    );
    let frames: Vec<bool> = chunks
        .iter()
        .filter_map(|c| match c {
            PhoneChunk::Frame { keyframe, .. } => Some(*keyframe),
            _ => None,
        })
        .collect();
    assert_eq!(frames.len(), 24);
    assert_eq!(frames.iter().filter(|k| **k).count(), 4); // GOP 6

    let mut rebuilt = Vec::new();
    for c in chunks {
        match c {
            PhoneChunk::Config(c) => rebuilt.extend(c.annexb()),
            PhoneChunk::Frame { mut data, .. } => {
                avcc_to_annexb(&mut data).unwrap();
                rebuilt.extend(data);
            }
        }
    }
    assert_eq!(split_annexb(&rebuilt), split_annexb(SAMPLE));
}

#[test]
fn sample_sps_sizes() {
    let mut sizes: Vec<_> = split_annexb(SAMPLE)
        .into_iter()
        .filter(|u| u[0] & 0x1f == 7)
        .map(|u| parse_sps(u).map(|i| (i.width, i.height)).unwrap())
        .collect();
    sizes.dedup();
    assert_eq!(sizes, [(64, 48), (48, 64)]);
}
