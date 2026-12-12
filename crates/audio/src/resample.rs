//! Передискретизация с переменным шагом: windowed sinc, таблица фаз.
//!
//! Телефон даёт 44100 Гц, звуковая карта Windows обычно работает на 48000 Гц.
//! Шаг слегка меняется на ходу, чтобы звук не убегал от картинки: часы
//! звуковой карты и компьютера идут чуть по-разному.

use std::f64::consts::PI;

/// Отсчётов исходника по каждую сторону от точки.
pub const HALF_TAPS: usize = 16;
pub const TAPS: usize = 2 * HALF_TAPS;
const PHASES: usize = 256;

/// Фильтр для заданного отношения частот.
pub struct Kernel {
    /// `PHASES + 1` строк по `TAPS` коэффициентов: строка `p` – для дробной части `p / PHASES`.
    table: Vec<[f32; TAPS]>,
}

impl Kernel {
    /// `in_rate → out_rate`. Срез чуть ниже меньшей из частот Найквиста.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let fc = 0.92 * (f64::from(out_rate) / f64::from(in_rate)).min(1.0);
        let table = (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut row = [0f32; TAPS];
                let mut taps = [0f64; TAPS];
                for (k, t) in taps.iter_mut().enumerate() {
                    // Отсчёт `i - HALF_TAPS + 1 + k` удалён от точки `i + frac` на `d`.
                    let d = k as f64 - (HALF_TAPS as f64 - 1.0) - frac;
                    *t = fc * sinc(fc * d) * blackman(d / HALF_TAPS as f64);
                }
                let sum: f64 = taps.iter().sum();
                for (r, t) in row.iter_mut().zip(taps) {
                    *r = (t / sum) as f32;
                }
                row
            })
            .collect();
        Self { table }
    }

    /// Значение в точке `i + frac` по отсчётам `src[i - HALF_TAPS + 1 ..= i + HALF_TAPS]`
    /// (`window` – ровно эти `TAPS` кадров, `channels` каналов вперемешку).
    #[inline]
    pub fn interpolate(&self, window: &[f32], channels: usize, frac: f64, out: &mut [f32]) {
        debug_assert_eq!(window.len(), TAPS * channels);
        let pos = frac * PHASES as f64;
        let p = (pos as usize).min(PHASES - 1);
        let mix = (pos - p as f64) as f32;
        let (a, b) = (&self.table[p], &self.table[p + 1]);
        for (c, o) in out.iter_mut().enumerate().take(channels) {
            let mut acc = 0f32;
            for k in 0..TAPS {
                let h = a[k] + (b[k] - a[k]) * mix;
                acc += window[k * channels + c] * h;
            }
            *o = acc;
        }
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// Окно Блэкмана на [−1, 1].
fn blackman(x: f64) -> f64 {
    if x.abs() >= 1.0 {
        return 0.0;
    }
    let t = PI * (x + 1.0);
    0.42 - 0.5 * t.cos() + 0.08 * (2.0 * t).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Синус 1 кГц из 44100 в 48000 Гц: форма сохраняется, шум меньше −80 дБ.
    #[test]
    fn sine_survives_resampling() {
        let (fin, fout) = (44_100.0, 48_000.0);
        let k = Kernel::new(44_100, 48_000);
        let src: Vec<f32> = (0..4410)
            .map(|i| (2.0 * PI * 1000.0 * i as f64 / fin).sin() as f32 * 0.5)
            .collect();
        let step = fin / fout;
        let mut max_err = 0f64;
        let mut out = [0f32; 1];
        for j in 100..4000 {
            let p = j as f64 * step;
            let i = p.floor() as usize;
            let w = &src[i + 1 - HALF_TAPS..=i + HALF_TAPS];
            k.interpolate(w, 1, p - i as f64, &mut out);
            let want = (2.0 * PI * 1000.0 * j as f64 / fout).sin() * 0.5;
            max_err = max_err.max((f64::from(out[0]) - want).abs());
        }
        assert!(max_err < 0.5e-4, "ошибка {max_err}");
    }

    /// Целая позиция – тот же отсчёт; постоянный сигнал не меняется.
    #[test]
    fn identity_and_dc() {
        let k = Kernel::new(44_100, 44_100);
        let w: Vec<f32> = (0..TAPS * 2).map(|i| i as f32).collect();
        let mut out = [0f32; 2];
        k.interpolate(&w, 2, 0.0, &mut out);
        let centre = HALF_TAPS - 1;
        assert!((out[0] - w[centre * 2]).abs() < 1e-3, "{out:?}");
        assert!((out[1] - w[centre * 2 + 1]).abs() < 1e-3, "{out:?}");
        k.interpolate(&[0.25; TAPS], 1, 0.37, &mut out[..1]);
        assert!((out[0] - 0.25).abs() < 1e-6);
    }
}
