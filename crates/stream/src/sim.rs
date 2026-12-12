//! Имитация телефона: поток Annex B режется на пакеты так, как их шлёт iPhone.
//! Нужна тестам и утилитам, чтобы проверять приём без телефона.

use crate::h264::{is_first_slice, nal, split_annexb, CodecConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneChunk {
    /// Пакет типа 1: запись `avcC` с SPS/PPS.
    Config(CodecConfig),
    /// Пакет типа 0: кадр, NAL-единицы с длиной в 4 байта (ещё не зашифрован).
    Frame { data: Vec<u8>, keyframe: bool },
}

impl PhoneChunk {
    /// Тип пакета, байт `[5]` заголовка и данные пакета.
    pub fn packet_fields(&self) -> (u8, u8, Vec<u8>) {
        match self {
            Self::Config(c) => (1, 0, c.to_avcc()),
            Self::Frame { data, keyframe } => (0, if *keyframe { 0x10 } else { 0 }, data.clone()),
        }
    }
}

/// Режет поток на пакеты. Каждый кадр – один срез, как у iPhone; SEI и AUD
/// попадают в кадр, к которому относятся.
pub fn phone_chunks(annexb: &[u8]) -> Vec<PhoneChunk> {
    let mut out = Vec::new();
    let (mut sps, mut pps) = (Vec::new(), Vec::new());
    let mut frame: Vec<u8> = Vec::new();
    let mut keyframe = false;
    let mut has_slice = false;
    let flush =
        |out: &mut Vec<PhoneChunk>, frame: &mut Vec<u8>, keyframe: &mut bool, has: &mut bool| {
            if *has {
                out.push(PhoneChunk::Frame {
                    data: std::mem::take(frame),
                    keyframe: *keyframe,
                });
            }
            frame.clear();
            (*keyframe, *has) = (false, false);
        };
    for unit in split_annexb(annexb) {
        let ty = unit[0] & 0x1f;
        match ty {
            nal::SPS | nal::PPS => {
                flush(&mut out, &mut frame, &mut keyframe, &mut has_slice);
                if ty == nal::SPS {
                    if !pps.is_empty() {
                        sps.clear();
                        pps.clear();
                    }
                    sps.push(unit.to_vec());
                } else {
                    pps.push(unit.to_vec());
                }
                continue;
            }
            _ if is_first_slice(unit) && has_slice => {
                flush(&mut out, &mut frame, &mut keyframe, &mut has_slice);
            }
            _ => {}
        }
        if !pps.is_empty() && !sps.is_empty() {
            out.push(PhoneChunk::Config(CodecConfig {
                sps: std::mem::take(&mut sps),
                pps: std::mem::take(&mut pps),
            }));
        }
        if matches!(ty, nal::SLICE | nal::IDR) {
            has_slice = true;
            keyframe |= ty == nal::IDR;
        }
        frame.extend_from_slice(&(unit.len() as u32).to_be_bytes());
        frame.extend_from_slice(unit);
    }
    flush(&mut out, &mut frame, &mut keyframe, &mut has_slice);
    out
}
