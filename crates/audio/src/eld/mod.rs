//! Декодер AAC-ELD (MPEG-4 Audio, тип 39) – тот звук, что iPhone шлёт при повторе экрана.
//!
//! Поддержано ровно то, что нужно для iPhone: кадр 480 отсчётов, без LD-SBR и без
//! защиты от ошибок, моно или стерео; инструменты: M/S и intensity-стерео, PNS, TNS.
//! Перенесено из декодера AAC FFmpeg (libavcodec/aac, LGPL-2.1+): разбор кадра,
//! таблицы и фильтр-банк ELD повторяют его, поэтому результат сверяется с FFmpeg.

mod bits;
mod huffman;
mod tables;

use std::sync::OnceLock;

use bits::BitReader;
use huffman::Huffman;

/// Отсчётов в кадре на канал.
pub const FRAME_LEN: usize = 480;
const N: usize = FRAME_LEN;
const N2: usize = N / 2;
const N4: usize = N / 4;
const MAX_SFB: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EldError {
    #[error("кадр оборван")]
    Truncated,
    #[error("неизвестный код Хаффмана")]
    BadCode,
    #[error("ошибка в данных кадра: {0}")]
    Invalid(&'static str),
    #[error("не поддерживается: {0}")]
    Unsupported(String),
}

/// AudioSpecificConfig. У iPhone: `F8 E8 50 00` – ELD, 44,1 кГц, стерео, кадр 480.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: usize,
    sr_index: usize,
}

const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

impl AudioConfig {
    /// Конфигурация, которую iPhone подразумевает для `ct=8` (в SETUP её нет).
    pub const IPHONE: [u8; 4] = [0xf8, 0xe8, 0x50, 0x00];

    pub fn parse(asc: &[u8]) -> Result<Self, EldError> {
        let mut r = BitReader::new(asc);
        let mut aot = r.read(5)?;
        if aot == 31 {
            aot = 32 + r.read(6)?;
        }
        if aot != 39 {
            return Err(EldError::Unsupported(format!(
                "тип звука {aot}, а не AAC-ELD (39)"
            )));
        }
        let sr_index = r.read(4)? as usize;
        let sample_rate = if sr_index == 15 {
            r.read(24)?
        } else {
            *SAMPLE_RATES
                .get(sr_index)
                .ok_or(EldError::Invalid("частота"))?
        };
        let channels = r.read(4)? as usize;
        if !(1..=2).contains(&channels) {
            return Err(EldError::Unsupported(format!("каналов: {channels}")));
        }
        if !r.flag()? {
            return Err(EldError::Unsupported("кадр 512 отсчётов".into()));
        }
        if r.read(3)? != 0 {
            return Err(EldError::Unsupported("защита от ошибок".into()));
        }
        if r.flag()? {
            return Err(EldError::Unsupported("LD-SBR".into()));
        }
        // Расширения ELD пропускаем до ELDEXT_TERM.
        while r.read(4)? != 0 {
            let mut len = r.read(4)? as usize;
            if len == 15 {
                len += r.read(8)? as usize;
            }
            if len == 15 + 255 {
                len += r.read(16)? as usize;
            }
            r.skip(len * 8)?;
        }
        if swb_offsets(sr_index).is_none() {
            return Err(EldError::Unsupported(format!("частота {sample_rate} Гц")));
        }
        Ok(Self {
            sample_rate,
            channels,
            sr_index,
        })
    }
}

fn swb_offsets(sr_index: usize) -> Option<&'static [u16]> {
    match sr_index {
        3 | 4 => Some(&tables::SWB_OFFSET_480_48),
        5 => Some(&tables::SWB_OFFSET_480_32),
        6 | 7 => Some(&tables::SWB_OFFSET_480_24),
        _ => None,
    }
}

const TNS_MAX_BANDS_480: [u8; 13] = [0, 0, 0, 31, 32, 37, 30, 30, 0, 0, 0, 0, 0];

const ZERO_BT: u8 = 0;
const ESC_BT: u8 = 11;
const NOISE_BT: u8 = 13;
const INTENSITY_BT2: u8 = 14;
const INTENSITY_BT: u8 = 15;

/// Общие таблицы: коды Хаффмана, степени, косинусы обратного MDCT.
struct Tables {
    scalefactor: Huffman,
    spectral: Vec<Huffman>,
    /// 2^((i − 200)/4).
    pow2sf: [f32; 428],
    /// n^(4/3) для n ≤ 8191 (escape).
    pow43: Vec<f32>,
    /// Обратное MDCT 480 → 480 (половина): косинусы для двух половин выхода.
    cos_lo: Vec<f32>,
    cos_hi: Vec<f32>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut pow2sf = [0f32; 428];
        for (i, p) in pow2sf.iter_mut().enumerate() {
            *p = 2f64.powf((i as f64 - 200.0) / 4.0) as f32;
        }
        // Как ff_tx_mdct_naive_inv FFmpeg: длина 480, масштаб 1/480/32768.
        let len = N2;
        let len2 = N;
        let phase = std::f64::consts::PI / (4.0 * len2 as f64);
        let scale = 1.0 / 480.0 / 32768.0;
        let mut cos_lo = Vec::with_capacity(len * len2);
        let mut cos_hi = Vec::with_capacity(len * len2);
        for i in 0..len {
            let i_d = phase * (4 * len - 2 * i - 1) as f64;
            let i_u = phase * (3 * len2 + 2 * i + 1) as f64;
            for j in 0..len2 {
                let a = (2 * j + 1) as f64;
                cos_lo.push(((a * i_d).cos() * scale) as f32);
                cos_hi.push((-(a * i_u).cos() * scale) as f32);
            }
        }
        Tables {
            scalefactor: Huffman::new(&tables::SCALEFACTOR_CODE, &tables::SCALEFACTOR_BITS),
            spectral: tables::SPECTRAL
                .iter()
                .map(|(c, b)| Huffman::new(c, b))
                .collect(),
            pow2sf,
            pow43: (0..8192)
                .map(|n: u32| f64::from(n).powf(4.0 / 3.0) as f32)
                .collect(),
            cos_lo,
            cos_hi,
        }
    })
}

#[derive(Clone, Default)]
struct Tns {
    n_filt: usize,
    length: [usize; 3],
    order: [usize; 3],
    direction: [bool; 3],
    coef: [[f32; 32]; 3],
}

#[derive(Clone)]
struct Channel {
    max_sfb: usize,
    band_type: [u8; MAX_SFB],
    sfo: [i32; MAX_SFB],
    sf: [f32; MAX_SFB],
    tns_present: bool,
    tns: Tns,
    coeffs: [f32; N],
    /// Прошлые выходы обратного MDCT для окна ELD (4 кадра перекрытия).
    saved: [f32; 3 * N],
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            max_sfb: 0,
            band_type: [0; MAX_SFB],
            sfo: [0; MAX_SFB],
            sf: [0.0; MAX_SFB],
            tns_present: false,
            tns: Tns::default(),
            coeffs: [0.0; N],
            saved: [0.0; 3 * N],
        }
    }
}

pub struct EldDecoder {
    config: AudioConfig,
    swb: &'static [u16],
    num_swb: usize,
    tns_max_bands: usize,
    ch: [Channel; 2],
    ms_mask: [bool; MAX_SFB],
    random_state: u32,
    buf: [f32; N],
}

impl EldDecoder {
    pub fn new(config: AudioConfig) -> Self {
        let swb = swb_offsets(config.sr_index).expect("проверено в AudioConfig::parse");
        tables();
        Self {
            config,
            swb,
            num_swb: swb.len() - 1,
            tns_max_bands: usize::from(TNS_MAX_BANDS_480[config.sr_index]),
            ch: [Channel::default(), Channel::default()],
            ms_mask: [false; MAX_SFB],
            random_state: 0x1f2e_3d4c,
            buf: [0.0; N],
        }
    }

    pub fn config(&self) -> AudioConfig {
        self.config
    }

    /// Декодирует кадр. В `out` – `FRAME_LEN × каналы` отсчётов, чередуясь по каналам,
    /// в диапазоне ±1. Испорченный кадр заменяется как потерянный ([`Self::conceal`]).
    pub fn decode(&mut self, frame: &[u8], out: &mut [f32]) -> Result<(), EldError> {
        let res = self.decode_spectra(frame);
        if res.is_err() {
            self.clear_spectra();
        }
        self.synthesize(out);
        res
    }

    /// Вместо потерянного кадра: пустой спектр. Звук прошлых кадров плавно
    /// затухает за счёт перекрытия окон, без щелчка.
    pub fn conceal(&mut self, out: &mut [f32]) {
        self.clear_spectra();
        self.synthesize(out);
    }

    fn clear_spectra(&mut self) {
        for c in &mut self.ch {
            c.coeffs = [0.0; N];
            c.tns_present = false;
        }
    }

    fn synthesize(&mut self, out: &mut [f32]) {
        let channels = self.config.channels;
        assert_eq!(out.len(), N * channels, "буфер на кадр");
        for c in 0..channels {
            if self.ch[c].tns_present {
                apply_tns(&mut self.ch[c], self.swb, self.num_swb, self.tns_max_bands);
            }
            let mut pcm = [0f32; N];
            imdct_and_window(&mut self.ch[c], &mut self.buf, &mut pcm);
            for (i, s) in pcm.iter().enumerate() {
                out[i * channels + c] = *s;
            }
        }
    }

    fn decode_spectra(&mut self, frame: &[u8]) -> Result<(), EldError> {
        let mut r = BitReader::new(frame);
        if self.config.channels == 1 {
            self.decode_ics(&mut r, 0, false)?;
        } else {
            // channel_pair_element: в ELD окно всегда общее.
            let max_sfb = r.read(6)? as usize;
            if max_sfb > self.num_swb {
                return Err(EldError::Invalid("max_sfb"));
            }
            self.ch[0].max_sfb = max_sfb;
            self.ch[1].max_sfb = max_sfb;
            let ms_present = r.read(2)?;
            match ms_present {
                0 => self.ms_mask = [false; MAX_SFB],
                1 => {
                    for m in &mut self.ms_mask[..max_sfb] {
                        *m = r.flag()?;
                    }
                }
                2 => self.ms_mask = [true; MAX_SFB],
                _ => return Err(EldError::Invalid("ms_present = 3")),
            }
            self.decode_ics(&mut r, 0, true)?;
            self.decode_ics(&mut r, 1, true)?;
            if ms_present != 0 {
                self.apply_mid_side();
            }
            self.apply_intensity(ms_present != 0);
        }
        Ok(())
    }

    fn decode_ics(&mut self, r: &mut BitReader, c: usize, common: bool) -> Result<(), EldError> {
        let t = tables();
        let global_gain = r.read(8)? as i32;
        if !common {
            let max_sfb = r.read(6)? as usize;
            if max_sfb > self.num_swb {
                return Err(EldError::Invalid("max_sfb"));
            }
            self.ch[c].max_sfb = max_sfb;
        }
        let ch = &mut self.ch[c];
        let max_sfb = ch.max_sfb;

        // section_data
        let mut k = 0;
        while k < max_sfb {
            let bt = r.read(4)? as u8;
            if bt == 12 {
                return Err(EldError::Invalid("тип полосы 12"));
            }
            let mut end = k;
            loop {
                let incr = r.read(5)? as usize;
                end += incr;
                if end > max_sfb {
                    return Err(EldError::Invalid("секция за max_sfb"));
                }
                if incr != 31 {
                    break;
                }
            }
            ch.band_type[k..end].fill(bt);
            k = end;
        }

        // scale_factor_data
        let mut offset = [global_gain, global_gain - 90, 0];
        let mut noise_first = true;
        for sfb in 0..max_sfb {
            match ch.band_type[sfb] {
                ZERO_BT => ch.sfo[sfb] = 0,
                INTENSITY_BT | INTENSITY_BT2 => {
                    offset[2] += t.scalefactor.decode(r)? as i32 - 60;
                    ch.sfo[sfb] = offset[2].clamp(-155, 100) - 100;
                }
                NOISE_BT => {
                    if noise_first {
                        noise_first = false;
                        offset[1] += r.read(9)? as i32 - 256;
                    } else {
                        offset[1] += t.scalefactor.decode(r)? as i32 - 60;
                    }
                    ch.sfo[sfb] = offset[1].clamp(-100, 155);
                }
                _ => {
                    offset[0] += t.scalefactor.decode(r)? as i32 - 60;
                    if !(0..=255).contains(&offset[0]) {
                        return Err(EldError::Invalid("масштаб вне 0..255"));
                    }
                    ch.sfo[sfb] = offset[0] - 100;
                }
            }
        }
        // Как в FFmpeg: множитель обычных полос и шума отрицательный, знак
        // возвращается в фильтр-банке ELD.
        for sfb in 0..max_sfb {
            let sfo = ch.sfo[sfb];
            ch.sf[sfb] = match ch.band_type[sfb] {
                ZERO_BT => 0.0,
                INTENSITY_BT | INTENSITY_BT2 => t.pow2sf[(-sfo - 100 + 200) as usize],
                _ => -t.pow2sf[(sfo + 200) as usize],
            };
        }

        // В ELD нет pulse и gain control; TNS – после флага.
        ch.tns_present = r.flag()?;
        if ch.tns_present {
            decode_tns(r, &mut ch.tns)?;
        }

        // spectral_data
        ch.coeffs = [0.0; N];
        for sfb in 0..max_sfb {
            let bt = ch.band_type[sfb];
            let (start, end) = (usize::from(self.swb[sfb]), usize::from(self.swb[sfb + 1]));
            let band = &mut ch.coeffs[start..end];
            match bt {
                ZERO_BT | INTENSITY_BT | INTENSITY_BT2 => {}
                NOISE_BT => {
                    let mut energy = 0f32;
                    for v in band.iter_mut() {
                        self.random_state = self
                            .random_state
                            .wrapping_mul(1_664_525)
                            .wrapping_add(1_013_904_223);
                        *v = self.random_state as i32 as f32;
                        energy += *v * *v;
                    }
                    let scale = ch.sf[sfb] / energy.sqrt();
                    for v in band.iter_mut() {
                        *v *= scale;
                    }
                }
                _ => decode_band(r, &t.spectral[usize::from(bt) - 1], bt, band, ch.sf[sfb], t)?,
            }
        }
        Ok(())
    }

    fn apply_mid_side(&mut self) {
        let [a, b] = &mut self.ch;
        for sfb in 0..a.max_sfb {
            if self.ms_mask[sfb] && a.band_type[sfb] < NOISE_BT && b.band_type[sfb] < NOISE_BT {
                for i in usize::from(self.swb[sfb])..usize::from(self.swb[sfb + 1]) {
                    let (l, r) = (a.coeffs[i], b.coeffs[i]);
                    a.coeffs[i] = l + r;
                    b.coeffs[i] = l - r;
                }
            }
        }
    }

    fn apply_intensity(&mut self, ms_present: bool) {
        let [a, b] = &mut self.ch;
        for sfb in 0..b.max_sfb {
            let bt = b.band_type[sfb];
            if bt == INTENSITY_BT || bt == INTENSITY_BT2 {
                let mut c = -1.0 + 2.0 * f32::from(bt - 14);
                if ms_present && self.ms_mask[sfb] {
                    c = -c;
                }
                let scale = c * b.sf[sfb];
                for i in usize::from(self.swb[sfb])..usize::from(self.swb[sfb + 1]) {
                    b.coeffs[i] = a.coeffs[i] * scale;
                }
            }
        }
    }
}

/// Значения одного кодового слова: (размерность, со знаком, наибольшее значение).
fn codebook_shape(bt: u8) -> (usize, bool, u32) {
    match bt {
        1 | 2 => (4, true, 1),
        3 | 4 => (4, false, 2),
        5 | 6 => (2, true, 4),
        7 | 8 => (2, false, 7),
        9 | 10 => (2, false, 12),
        _ => (2, false, 16),
    }
}

fn decode_band(
    r: &mut BitReader,
    book: &Huffman,
    bt: u8,
    band: &mut [f32],
    sf: f32,
    t: &Tables,
) -> Result<(), EldError> {
    let (dim, signed, lav) = codebook_shape(bt);
    let modulo = if signed { 2 * lav + 1 } else { lav + 1 };
    for group in band.chunks_mut(dim) {
        let mut idx = book.decode(r)? as u32;
        let mut q = [0i32; 4];
        for i in (0..dim).rev() {
            let v = (idx % modulo) as i32;
            idx /= modulo;
            q[i] = if signed { v - lav as i32 } else { v };
        }
        if !signed {
            for v in q[..dim].iter_mut() {
                if *v != 0 && r.flag()? {
                    *v = -*v;
                }
            }
        }
        if bt == ESC_BT {
            for v in q[..dim].iter_mut() {
                if v.unsigned_abs() == 16 {
                    let mut ones = 0;
                    while r.flag()? {
                        ones += 1;
                        if ones > 8 {
                            return Err(EldError::Invalid("escape длиннее 21 бита"));
                        }
                    }
                    let b = ones + 4;
                    let n = (1i32 << b) + r.read(b)? as i32;
                    *v = v.signum() * n;
                }
            }
        }
        for (out, &v) in group.iter_mut().zip(&q[..dim]) {
            let mag = t.pow43[v.unsigned_abs() as usize];
            *out = if v < 0 { -mag } else { mag } * sf;
        }
    }
    Ok(())
}

fn decode_tns(r: &mut BitReader, tns: &mut Tns) -> Result<(), EldError> {
    tns.n_filt = r.read(2)? as usize;
    if tns.n_filt == 0 {
        return Ok(());
    }
    let coef_res = r.read(1)? as usize;
    for f in 0..tns.n_filt {
        tns.length[f] = r.read(6)? as usize;
        tns.order[f] = r.read(5)? as usize;
        if tns.order[f] > 12 {
            tns.order[f] = 0;
            return Err(EldError::Invalid("порядок TNS больше 12"));
        }
        if tns.order[f] > 0 {
            tns.direction[f] = r.flag()?;
            let compress = r.read(1)? as usize;
            let len = (coef_res + 3 - compress) as u32;
            let map: &[f32] = match 2 * compress + coef_res {
                0 => &tables::TNS_TMP2_MAP_0_3,
                1 => &tables::TNS_TMP2_MAP_0_4,
                2 => &tables::TNS_TMP2_MAP_1_3,
                _ => &tables::TNS_TMP2_MAP_1_4,
            };
            for i in 0..tns.order[f] {
                tns.coef[f][i] = map[r.read(len)? as usize];
            }
        }
    }
    Ok(())
}

fn apply_tns(ch: &mut Channel, swb: &[u16], num_swb: usize, tns_max_bands: usize) {
    let mmm = tns_max_bands.min(ch.max_sfb);
    if mmm == 0 {
        return;
    }
    let tns = &ch.tns;
    let mut bottom = num_swb;
    for f in 0..tns.n_filt {
        let top = bottom;
        bottom = top.saturating_sub(tns.length[f]);
        let order = tns.order[f];
        if order == 0 {
            continue;
        }
        // Коэффициенты отражения → коэффициенты фильтра (compute_lpc_coefs).
        let mut lpc = [0f32; 32];
        for i in 0..order {
            let r = -tns.coef[f][i];
            lpc[i] = r;
            for j in 0..(i + 1) >> 1 {
                let fw = lpc[j];
                let bw = lpc[i - 1 - j];
                lpc[j] = fw + r * bw;
                lpc[i - 1 - j] = bw + r * fw;
            }
        }
        let start = usize::from(swb[bottom.min(mmm)]);
        let end = usize::from(swb[top.min(mmm)]);
        if end <= start {
            continue;
        }
        let size = end - start;
        let (mut pos, inc): (isize, isize) = if tns.direction[f] {
            (end as isize - 1, -1)
        } else {
            (start as isize, 1)
        };
        for m in 0..size {
            for i in 1..=m.min(order) {
                let prev = ch.coeffs[(pos - i as isize * inc) as usize];
                ch.coeffs[pos as usize] -= prev * lpc[i - 1];
            }
            pos += inc;
        }
    }
}

/// Обратное преобразование и окно ELD (imdct_and_windowing_eld FFmpeg).
fn imdct_and_window(ch: &mut Channel, buf: &mut [f32; N], out: &mut [f32; N]) {
    let t = tables();
    let input = &mut ch.coeffs;
    let mut i = 0;
    while i < N2 {
        let tmp = input[i];
        input[i] = -input[N - 1 - i];
        input[N - 1 - i] = tmp;
        let tmp = -input[i + 1];
        input[i + 1] = input[N - 2 - i];
        input[N - 2 - i] = tmp;
        i += 2;
    }
    for (k, row) in t.cos_lo.as_chunks::<N>().0.iter().enumerate() {
        buf[k] = row.iter().zip(input.iter()).map(|(c, x)| c * x).sum();
    }
    for (k, row) in t.cos_hi.as_chunks::<N>().0.iter().enumerate() {
        buf[k + N2] = row.iter().zip(input.iter()).map(|(c, x)| c * x).sum();
    }
    for k in (0..N).step_by(2) {
        buf[k] = -buf[k];
    }

    let w = &tables::ELD_WINDOW_480;
    let saved = &ch.saved;
    // saved: [0..N) – прошлый кадр, [N..2N) – позапрошлый, [2N..3N) – ещё раньше.
    for i in N4..N2 {
        out[i - N4] = buf[N2 - 1 - i] * w[i - N4]
            + saved[i + N2] * w[i + N - N4]
            + -saved[N + N2 - 1 - i] * w[i + 2 * N - N4]
            + -saved[2 * N + N2 + i] * w[i + 3 * N - N4];
    }
    for i in 0..N2 {
        out[N4 + i] = buf[i] * w[i + N2 - N4]
            + -saved[N - 1 - i] * w[i + N2 + N - N4]
            + -saved[N + i] * w[i + N2 + 2 * N - N4]
            + saved[2 * N + N - 1 - i] * w[i + N2 + 3 * N - N4];
    }
    for i in 0..N4 {
        out[N2 + N4 + i] = buf[i + N2] * w[i + N - N4]
            + -saved[N2 - 1 - i] * w[i + 2 * N - N4]
            + -saved[N + N2 + i] * w[i + 3 * N - N4];
    }
    ch.saved.copy_within(0..2 * N, N);
    ch.saved[..N].copy_from_slice(buf);
}
