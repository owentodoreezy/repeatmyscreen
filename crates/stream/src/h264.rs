//! H.264 в повторе экрана: параметры кодека от телефона и перевод кадров в Annex B.
//!
//! Телефон шлёт параметры кодека (SPS/PPS) открытым текстом в формате записи
//! `avcC`, а кадры – NAL-единицами с длиной в 4 байта big-endian. Декодеры и файлы
//! `.h264` ждут формат Annex B: перед каждой NAL-единицей код `00 00 00 01`.
//! Длина и код занимают по 4 байта, поэтому кадр переводится на месте.

use thiserror::Error;

pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

pub mod nal {
    pub const SLICE: u8 = 1;
    pub const IDR: u8 = 5;
    pub const SEI: u8 = 6;
    pub const SPS: u8 = 7;
    pub const PPS: u8 = 8;
    pub const AUD: u8 = 9;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum H264Error {
    #[error("пустой кадр")]
    Empty,
    #[error("NAL-единица со смещения {offset}: длина {len} не помещается в кадр из {total} байт")]
    BadLength {
        offset: usize,
        len: usize,
        total: usize,
    },
    #[error("NAL-единица со смещения {offset}: установлен запрещённый бит")]
    ForbiddenBit { offset: usize },
    #[error("телефон прислал H.265 (HEVC), а приёмник объявляет только H.264")]
    Hevc,
    #[error("запись avcC: {0}")]
    BadConfig(&'static str),
    #[error("длина NAL-единиц {0} байт, поддерживается только 4")]
    LengthSize(u8),
    #[error("SPS: {0}")]
    BadSps(&'static str),
}

/// Состав кадра после перевода.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameSummary {
    pub nal_count: usize,
    /// Есть ли в кадре IDR-срез: с него декодер может начать.
    pub idr: bool,
    /// Тип первой NAL-единицы.
    pub first_type: u8,
}

/// Переводит кадр из «длина + NAL» в Annex B на месте.
/// Сначала проверяет весь кадр: при ошибке данные не меняются.
pub fn avcc_to_annexb(frame: &mut [u8]) -> Result<FrameSummary, H264Error> {
    if frame.is_empty() {
        return Err(H264Error::Empty);
    }
    let mut summary = FrameSummary::default();
    let mut offsets = Vec::new();
    let mut pos = 0;
    while pos < frame.len() {
        let bad = || H264Error::BadLength {
            offset: pos,
            len: frame.len().saturating_sub(pos + 4),
            total: frame.len(),
        };
        let len_bytes: [u8; 4] = frame
            .get(pos..pos + 4)
            .ok_or_else(bad)?
            .try_into()
            .expect("4 байта");
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len == 0 || len > frame.len() - pos - 4 {
            return Err(H264Error::BadLength {
                offset: pos,
                len,
                total: frame.len(),
            });
        }
        let header = frame[pos + 4];
        if header & 0x80 != 0 {
            return Err(H264Error::ForbiddenBit { offset: pos });
        }
        let ty = header & 0x1f;
        if summary.nal_count == 0 {
            summary.first_type = ty;
        }
        summary.nal_count += 1;
        summary.idr |= ty == nal::IDR;
        offsets.push(pos);
        pos += 4 + len;
    }
    for p in offsets {
        frame[p..p + 4].copy_from_slice(&START_CODE);
    }
    Ok(summary)
}

/// Параметры кодека из пакета типа 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecConfig {
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

impl CodecConfig {
    /// Разбирает запись `avcC` (ISO/IEC 14496-15, 5.2.4.1).
    pub fn parse(p: &[u8]) -> Result<Self, H264Error> {
        if p.len() >= 8 && &p[4..8] == b"hvc1" {
            return Err(H264Error::Hevc);
        }
        if p.len() < 7 {
            return Err(H264Error::BadConfig("короче 7 байт"));
        }
        if p[0] != 1 {
            return Err(H264Error::BadConfig("версия не 1"));
        }
        let length_size = (p[4] & 3) + 1;
        if length_size != 4 {
            return Err(H264Error::LengthSize(length_size));
        }
        let mut pos = 5;
        let mut read_set = |want: u8, count_mask: u8| -> Result<Vec<Vec<u8>>, H264Error> {
            let count = *p
                .get(pos)
                .ok_or(H264Error::BadConfig("нет числа наборов"))?
                & count_mask;
            pos += 1;
            let mut out = Vec::new();
            for _ in 0..count {
                let len_bytes = p
                    .get(pos..pos + 2)
                    .ok_or(H264Error::BadConfig("обрыв на длине набора"))?;
                let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
                let unit = p
                    .get(pos + 2..pos + 2 + len)
                    .ok_or(H264Error::BadConfig("набор не помещается в пакет"))?;
                if unit.is_empty() || unit[0] & 0x80 != 0 || unit[0] & 0x1f != want {
                    return Err(H264Error::BadConfig("неверный тип NAL-единицы"));
                }
                out.push(unit.to_vec());
                pos += 2 + len;
            }
            Ok(out)
        };
        let sps = read_set(nal::SPS, 0x1f)?;
        let pps = read_set(nal::PPS, 0xff)?;
        if sps.is_empty() || pps.is_empty() {
            return Err(H264Error::BadConfig("нет SPS или PPS"));
        }
        // После PPS у High-профилей бывают поля формата цвета – они не нужны.
        Ok(Self { sps, pps })
    }

    /// Запись `avcC` – так параметры приходят от телефона (для тестов и утилит).
    pub fn to_avcc(&self) -> Vec<u8> {
        let first = &self.sps[0];
        let mut out = vec![
            1,
            first[1],
            first[2],
            first[3],
            0xff,
            0xe0 | self.sps.len() as u8,
        ];
        for s in &self.sps {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        out.push(self.pps.len() as u8);
        for s in &self.pps {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        out
    }

    /// SPS и PPS в формате Annex B.
    pub fn annexb(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in self.sps.iter().chain(&self.pps) {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(unit);
        }
        out
    }

    pub fn sps_info(&self) -> Result<SpsInfo, H264Error> {
        parse_sps(&self.sps[0])
    }
}

/// Что важно из SPS: профиль, уровень и размер картинки после обрезки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    /// Для разбора заголовка среза: сколько бит занимает frame_num.
    pub log2_max_frame_num: u8,
    /// Разрешены ли пропуски frame_num (иначе пропуск – потерянный кадр).
    pub gaps_allowed: bool,
    pub separate_colour_planes: bool,
    /// Цвет из VUI: как переводить YUV в RGB.
    pub color: ColorInfo,
}

/// Описание цвета из VUI (H.264, приложение E).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorInfo {
    /// Полный диапазон 0–255; иначе ограниченный 16–235.
    pub full_range: bool,
    /// matrix_coefficients: 1 – BT.709, 5/6 – BT.601, 2 – не указано.
    pub matrix: u8,
}

impl Default for ColorInfo {
    fn default() -> Self {
        Self {
            full_range: false,
            matrix: 2,
        }
    }
}

impl ColorInfo {
    /// Матрица BT.709 или BT.601. Без указания – по размеру, как принято:
    /// HD и больше – BT.709.
    pub fn is_bt709(&self, height: u32) -> bool {
        match self.matrix {
            1 => true,
            5 | 6 => false,
            _ => height > 576,
        }
    }
}

impl SpsInfo {
    pub fn profile_name(&self) -> &'static str {
        match self.profile_idc {
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4",
            _ => "?",
        }
    }
}

impl std::fmt::Display for SpsInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}×{} {}@{}.{}",
            self.width,
            self.height,
            self.profile_name(),
            self.level_idc / 10,
            self.level_idc % 10
        )
    }
}

/// Читатель битов RBSP: байты-предохранители `00 00 03` уже убраны.
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn new(nal_payload: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal_payload.len());
        let mut zeros = 0;
        for &b in nal_payload {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Result<u32, H264Error> {
        let byte = self
            .data
            .get(self.pos / 8)
            .ok_or(H264Error::BadSps("обрыв"))?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(u32::from(b))
    }

    fn bits(&mut self, n: u32) -> Result<u32, H264Error> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }

    /// Беззнаковый код Эксп-Голомба.
    fn ue(&mut self) -> Result<u32, H264Error> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(H264Error::BadSps("слишком длинный код"));
            }
        }
        let rest = self.bits(zeros)?;
        Ok(((1u64 << zeros) - 1 + u64::from(rest)).min(u64::from(u32::MAX)) as u32)
    }

    fn se(&mut self) -> Result<i64, H264Error> {
        let k = i64::from(self.ue()?);
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Result<(), H264Error> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()? + 256).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Ok(())
    }
}

/// Разбирает SPS (H.264, 7.3.2.1.1) до размеров картинки.
pub fn parse_sps(sps: &[u8]) -> Result<SpsInfo, H264Error> {
    if sps.len() < 4 || sps[0] & 0x1f != nal::SPS {
        return Err(H264Error::BadSps("не SPS"));
    }
    let (profile_idc, level_idc) = (sps[1], sps[3]);
    let mut r = Bits::new(&sps[4..]);
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1;
    let mut separate_planes = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc > 3 {
            return Err(H264Error::BadSps("chroma_format_idc"));
        }
        if chroma_format_idc == 3 {
            separate_planes = r.bit()? == 1;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    r.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    // ue() бывает до u32::MAX: +4 без проверки переполнялось (нашёл fuzz).
    let log2_max_frame_num = r.ue()?.saturating_add(4);
    if log2_max_frame_num > 16 {
        return Err(H264Error::BadSps("log2_max_frame_num"));
    }
    match r.ue()? {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            let cycle = r.ue()?;
            if cycle > 255 {
                return Err(H264Error::BadSps("num_ref_frames_in_pic_order_cnt_cycle"));
            }
            for _ in 0..cycle {
                r.se()?;
            }
        }
        2 => {}
        _ => return Err(H264Error::BadSps("pic_order_cnt_type")),
    }
    r.ue()?; // max_num_ref_frames
    let gaps_allowed = r.bit()? == 1;
    let width_mbs = u64::from(r.ue()?) + 1;
    let height_units = u64::from(r.ue()?) + 1;
    let frame_mbs_only = u64::from(r.bit()?);
    if frame_mbs_only == 0 {
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        cl = u64::from(r.ue()?);
        cr = u64::from(r.ue()?);
        ct = u64::from(r.ue()?);
        cb = u64::from(r.ue()?);
    }
    let color = parse_vui_color(&mut r).unwrap_or_default();
    let field_factor = 2 - frame_mbs_only;
    let (crop_x, crop_y) = match (chroma_format_idc, separate_planes) {
        (0, _) | (3, true) => (1, field_factor),
        (1, _) => (2, 2 * field_factor),
        (2, _) => (2, field_factor),
        _ => (1, field_factor),
    };
    let width = (width_mbs * 16).checked_sub(crop_x * (cl + cr));
    let height = (field_factor * height_units * 16).checked_sub(crop_y * (ct + cb));
    match (width, height) {
        (Some(w @ 1..=16384), Some(h @ 1..=16384)) => Ok(SpsInfo {
            profile_idc,
            level_idc,
            width: w as u32,
            height: h as u32,
            log2_max_frame_num: log2_max_frame_num as u8,
            gaps_allowed,
            separate_colour_planes: separate_planes,
            color,
        }),
        _ => Err(H264Error::BadSps("размер картинки вне пределов")),
    }
}

/// Начало VUI до описания цвета. Обрыв или ошибка – значения по умолчанию.
fn parse_vui_color(r: &mut Bits) -> Result<ColorInfo, H264Error> {
    let mut c = ColorInfo::default();
    if r.bit()? == 0 {
        return Ok(c); // vui_parameters_present_flag
    }
    if r.bit()? == 1 {
        // aspect_ratio_info_present_flag
        if r.bits(8)? == 255 {
            r.bits(16)?;
            r.bits(16)?;
        }
    }
    if r.bit()? == 1 {
        r.bit()?; // overscan_appropriate_flag
    }
    if r.bit()? == 1 {
        // video_signal_type_present_flag
        r.bits(3)?; // video_format
        c.full_range = r.bit()? == 1;
        if r.bit()? == 1 {
            r.bits(8)?; // colour_primaries
            r.bits(8)?; // transfer_characteristics
            c.matrix = r.bits(8)? as u8;
        }
    }
    Ok(c)
}

/// frame_num из заголовка среза (H.264, 7.3.3) – номер кадра для проверки пропусков.
pub fn slice_frame_num(unit: &[u8], sps: &SpsInfo) -> Result<u32, H264Error> {
    if !matches!(unit.first().map(|h| h & 0x1f), Some(nal::SLICE | nal::IDR)) {
        return Err(H264Error::BadSps("не срез"));
    }
    // Заголовок среза короткий: хватит первых 32 байт.
    let mut r = Bits::new(&unit[1..unit.len().min(33)]);
    r.ue()?; // first_mb_in_slice
    r.ue()?; // slice_type
    r.ue()?; // pic_parameter_set_id
    if sps.separate_colour_planes {
        r.bits(2)?;
    }
    r.bits(u32::from(sps.log2_max_frame_num))
}

/// NAL-единицы потока Annex B (без стартовых кодов). Понимает коды из 3 и 4 байт.
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
        // Нули перед следующим кодом – часть 4-байтного кода или trailing_zero_8bits.
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// Начинает ли срез новый кадр (first_mb_in_slice == 0).
pub fn is_first_slice(unit: &[u8]) -> bool {
    matches!(unit.first().map(|h| h & 0x1f), Some(nal::SLICE | nal::IDR))
        && unit.get(1).is_some_and(|b| b & 0x80 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Настоящий SPS размера экрана iPhone 1170×2532 (с обрезкой по краям), High@5.0.
    // Получен: ffmpeg -f lavfi -i testsrc=size=1170x2532 -c:v libx264 -profile:v high.
    const SPS_1170X2532: [u8; 28] = [
        0x67, 0x64, 0x00, 0x32, 0xac, 0xd9, 0x40, 0x4a, 0x01, 0x3f, 0xe2, 0x27, 0xc0, 0x44, 0x00,
        0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
    ];

    #[test]
    fn converts_in_place() {
        let mut f = vec![0, 0, 0, 2, 0x06, 0xaa, 0, 0, 0, 3, 0x65, 0x88, 0x84];
        let s = avcc_to_annexb(&mut f).unwrap();
        assert_eq!(
            s,
            FrameSummary {
                nal_count: 2,
                idr: true,
                first_type: 6
            }
        );
        assert_eq!(f, [0, 0, 0, 1, 0x06, 0xaa, 0, 0, 0, 1, 0x65, 0x88, 0x84]);
    }

    #[test]
    fn rejects_bad_frames_without_touching_them() {
        for bad in [
            vec![],
            vec![0, 0, 0],
            vec![0, 0, 0, 5, 0x65, 1],          // длина больше кадра
            vec![0, 0, 0, 0, 0x65],             // нулевая длина
            vec![0, 0, 0, 1, 0x65, 0, 0, 0, 9], // вторая NAL-единица обрезана
            vec![0, 0, 0, 2, 0xe5, 0x88],       // запрещённый бит
            vec![0xff, 0xff, 0xff, 0xff, 0x65], // огромная длина
        ] {
            let mut copy = bad.clone();
            assert!(avcc_to_annexb(&mut copy).is_err(), "{bad:?}");
            assert_eq!(copy, bad);
        }
    }

    #[test]
    fn random_frames_never_panic() {
        let mut st: u32 = 7;
        for _ in 0..20_000 {
            st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let len = (st >> 24) as usize % 40;
            let mut f: Vec<u8> = (0..len)
                .map(|_| {
                    st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (st >> 24) as u8 % 8
                })
                .collect();
            let _ = avcc_to_annexb(&mut f);
            let _ = CodecConfig::parse(&f);
            let _ = parse_sps(&f);
            let _ = split_annexb(&f);
        }
    }

    #[test]
    fn parses_sps_size() {
        let info = parse_sps(&SPS_1170X2532).unwrap();
        assert_eq!((info.width, info.height), (1170, 2532));
        assert_eq!(info.to_string(), "1170×2532 High@5.0");
        assert!(!info.gaps_allowed);
        // x264 без указаний: VUI без описания цвета.
        assert_eq!(info.color, ColorInfo::default());
        assert!(info.color.is_bt709(info.height));
    }

    #[test]
    fn huge_log2_max_frame_num_is_an_error() {
        // Входы от fuzz: log2_max_frame_num_minus4 = 2³²−1 переполнял сложение.
        for sps in [
            &[
                0x67, 0, 0, 0, 0, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0x15, 0x20, 0xe2, 0x44, 0x81,
            ][..],
            &[
                0x67, 0xff, 0, 0xf0, 0x08, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0xff, 0xff, 0, 1, 0, 0, 0, 0, 0x44, 0xc9,
            ],
        ] {
            assert!(parse_sps(sps).is_err());
        }
    }

    #[test]
    fn parses_vui_color() {
        // x264, High 4:4:4, -color_range pc -colorspace bt709.
        let sps = [
            0x67, 0xf4, 0x00, 0x0d, 0x91, 0x9b, 0x28, 0x28, 0x3f, 0x60, 0x2d, 0xc0, 0x40, 0x40,
            0x50, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0x20, 0xf1, 0x42, 0x99,
            0x60,
        ];
        let info = parse_sps(&sps).unwrap();
        assert_eq!((info.width, info.height), (320, 240));
        assert_eq!(
            info.color,
            ColorInfo {
                full_range: true,
                matrix: 1
            }
        );
        assert!(info.color.is_bt709(240));
        assert!(!ColorInfo::default().is_bt709(480));
    }

    #[test]
    fn avcc_roundtrip() {
        let cfg = CodecConfig {
            sps: vec![SPS_1170X2532.to_vec()],
            pps: vec![vec![0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]],
        };
        let avcc = cfg.to_avcc();
        assert_eq!(&avcc[..6], &[1, 0x64, 0x00, 0x32, 0xff, 0xe1]);
        assert_eq!(CodecConfig::parse(&avcc).unwrap(), cfg);
        let annexb = cfg.annexb();
        assert_eq!(split_annexb(&annexb), [&SPS_1170X2532[..], &cfg.pps[0][..]]);
        // Обрезанная запись, H.265 и длина NAL не 4 байта отклоняются.
        assert!(CodecConfig::parse(&avcc[..avcc.len() - 1]).is_err());
        assert_eq!(
            CodecConfig::parse(b"\x01\x00\x00\x00hvc1...."),
            Err(H264Error::Hevc)
        );
        let mut short_len = avcc.clone();
        short_len[4] = 0xfd;
        assert_eq!(
            CodecConfig::parse(&short_len),
            Err(H264Error::LengthSize(2))
        );
    }

    #[test]
    fn splits_annexb() {
        let data = [
            0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 0, 3, 0,
        ];
        assert_eq!(
            split_annexb(&data),
            [&[0x67, 1][..], &[0x68, 2], &[0x65, 0, 3]]
        );
        assert!(is_first_slice(&[0x65, 0x88]));
        assert!(!is_first_slice(&[0x65, 0x08]));
        assert!(!is_first_slice(&[0x67, 0x88]));
    }
}
