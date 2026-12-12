//! `h264info ФАЙЛ.h264` – сводка по видео, сохранённому `repeatmyscreen --dump-video`:
//! сколько кадров и ключевых кадров, какие разрешения (повороты экрана) и
//! нет ли испорченных NAL-единиц. Код выхода 1, если нашлись ошибки.
//! Вывод можно прислать разработчику вместо самого видео.

use std::process::ExitCode;

use stream::h264::{is_first_slice, nal, parse_sps, slice_frame_num, split_annexb, SpsInfo};

#[derive(Default)]
struct Report {
    nal_total: usize,
    by_type: [usize; 32],
    frames: usize,
    keyframes: usize,
    /// Формат и номер кадра, с которого он действует.
    formats: Vec<(SpsInfo, usize)>,
    /// Места, где нарушена нумерация кадров: (номер кадра, ждали, получили).
    gaps: Vec<(usize, u32, u32)>,
    gaps_total: usize,
    errors: Vec<String>,
}

/// Номер последнего опорного кадра и формат – для проверки frame_num.
struct FrameNumState {
    prev_ref: Option<u32>,
}

fn analyze(data: &[u8]) -> Report {
    let mut r = Report::default();
    if !data.starts_with(&[0, 0, 0, 1]) && !data.starts_with(&[0, 0, 1]) {
        r.errors
            .push("файл не начинается со стартового кода – это не Annex B".into());
    }
    let mut seen_sps = false;
    let mut current: Option<SpsInfo> = None;
    let mut fns = FrameNumState { prev_ref: None };
    let mut frames_before_sps = 0;
    for (i, unit) in split_annexb(data).into_iter().enumerate() {
        r.nal_total += 1;
        let ty = unit[0] & 0x1f;
        r.by_type[usize::from(ty)] += 1;
        if unit[0] & 0x80 != 0 {
            r.errors.push(format!(
                "NAL-единица №{}: установлен запрещённый бит",
                i + 1
            ));
            continue;
        }
        match ty {
            nal::SPS => match parse_sps(unit) {
                Ok(info) => {
                    seen_sps = true;
                    current = Some(info);
                    if r.formats.last().map(|(f, _)| *f) != Some(info) {
                        r.formats.push((info, r.frames + 1));
                    }
                }
                Err(e) => r.errors.push(format!("NAL-единица №{}: {e}", i + 1)),
            },
            _ if is_first_slice(unit) => {
                r.frames += 1;
                r.keyframes += usize::from(ty == nal::IDR);
                if !seen_sps {
                    frames_before_sps += 1;
                }
                if let Some(sps) = &current {
                    check_frame_num(&mut r, &mut fns, unit, sps);
                }
                if ty == nal::IDR && r.keyframes == 1 && r.frames != 1 {
                    r.errors.push(format!(
                        "первый ключевой кадр – №{}: до него картинка не декодируется",
                        r.frames
                    ));
                }
            }
            _ => {}
        }
    }
    if r.gaps_total > 0 {
        let gaps_allowed = current.is_some_and(|s| s.gaps_allowed);
        let msg = format!(
            "нарушена нумерация кадров в {} местах – кадры потеряны{}",
            r.gaps_total,
            if gaps_allowed {
                " (SPS разрешает пропуски, так что это может быть нормой)"
            } else {
                ""
            }
        );
        r.errors.push(msg);
    }
    if frames_before_sps > 0 {
        r.errors
            .push(format!("{frames_before_sps} кадров до первого SPS"));
    }
    if r.frames > 0 && r.keyframes == 0 {
        r.errors.push("нет ни одного ключевого кадра".into());
    }
    r
}

fn check_frame_num(r: &mut Report, st: &mut FrameNumState, unit: &[u8], sps: &SpsInfo) {
    let is_ref = unit[0] & 0x60 != 0;
    let max = 1u32 << sps.log2_max_frame_num;
    let Ok(n) = slice_frame_num(unit, sps) else {
        r.errors
            .push(format!("кадр {}: заголовок среза не разобран", r.frames));
        return;
    };
    if unit[0] & 0x1f == nal::IDR {
        st.prev_ref = Some(n);
        return;
    }
    if let Some(prev) = st.prev_ref {
        let next = (prev + 1) % max;
        if n != next && n != prev {
            r.gaps_total += 1;
            if r.gaps.len() < 10 {
                r.gaps.push((r.frames, next, n));
            }
        }
    }
    if is_ref {
        st.prev_ref = Some(n);
    }
}

fn type_name(t: usize) -> &'static str {
    match t {
        1 => "срез",
        5 => "IDR",
        6 => "SEI",
        7 => "SPS",
        8 => "PPS",
        9 => "AUD",
        _ => "другое",
    }
}

fn main() -> ExitCode {
    let Some(path) = std::env::args_os().nth(1) else {
        eprintln!("использование: h264info ФАЙЛ.h264");
        return ExitCode::from(2);
    };
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: {e}", path.to_string_lossy());
            return ExitCode::from(2);
        }
    };
    let r = analyze(&data);
    println!(
        "файл: {} ({:.1} МиБ)",
        path.to_string_lossy(),
        data.len() as f64 / 1048576.0
    );
    println!("кадров: {}, ключевых: {}", r.frames, r.keyframes);
    let types: Vec<String> = r
        .by_type
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(t, n)| format!("{} ({t}): {n}", type_name(t)))
        .collect();
    println!("NAL-единиц: {} – {}", r.nal_total, types.join(", "));
    for (f, from) in &r.formats {
        println!("формат: {f} с кадра {from}");
    }
    for (frame, want, got) in &r.gaps {
        println!("пропуск: кадр {frame}, frame_num {got} вместо {want}");
    }
    if r.errors.is_empty() {
        println!("ошибок нет");
        ExitCode::SUCCESS
    } else {
        for e in &r.errors {
            println!("ОШИБКА: {e}");
        }
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = include_bytes!("../../../crates/stream/tests/data/rotate.h264");

    #[test]
    fn sample_report() {
        let r = analyze(SAMPLE);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!((r.frames, r.keyframes), (24, 4));
        let f: Vec<_> = r
            .formats
            .iter()
            .map(|(f, n)| (f.width, f.height, *n))
            .collect();
        assert_eq!(f, [(64, 48, 1), (48, 64, 13)]);
        assert_eq!(r.gaps_total, 0);
    }

    #[test]
    fn finds_lost_frame() {
        // Убираем из потока один неключевой опорный кадр.
        let units = split_annexb(SAMPLE);
        let victim = units
            .iter()
            .position(|u| u[0] & 0x1f == nal::SLICE && u[0] & 0x60 != 0)
            .unwrap();
        let mut cut = Vec::new();
        for (i, u) in units.iter().enumerate() {
            if i != victim {
                cut.extend_from_slice(&[0, 0, 0, 1]);
                cut.extend_from_slice(u);
            }
        }
        let r = analyze(&cut);
        assert_eq!(r.frames, 23);
        assert_eq!(r.gaps_total, 1, "{:?}", r.gaps);
        assert_eq!(r.errors.len(), 1);
    }

    #[test]
    fn finds_problems() {
        // Срез без SPS и без ключевого кадра, плюс мусор вместо стартового кода.
        let r = analyze(&[0x41, 0, 0, 1, 0x41, 0x80, 0, 0, 1, 0xe1, 0x80]);
        assert_eq!(r.errors.len(), 4, "{:?}", r.errors);
    }
}
