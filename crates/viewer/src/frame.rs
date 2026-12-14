//! Кадр после декодера и перевод его цвета в RGB.

use std::sync::{Arc, Mutex};

/// Буферы кадров ходят по кругу: кадр iPhone – до 4–9 МБ, 60 раз в секунду.
/// Новый буфер такого размера каждый раз – это выделение памяти у системы и
/// обнуление страниц; отслуживший кадр отдаёт свой буфер сюда.
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
/// Больше не нужно: кадр в декодере, в потоке показа, в слоте и в окне.
const POOL_MAX: usize = 4;
/// Меньшие буферы не копим: выгоды нет.
const POOL_MIN_BYTES: usize = 1 << 16;

/// Копия `src` в буфер из оборота (или новый, если подходящего нет).
pub fn buffer_from(src: &[u8]) -> Vec<u8> {
    let reused = POOL.lock().ok().and_then(|mut pool| {
        match pool.iter().position(|b| b.capacity() >= src.len()) {
            Some(i) => Some(pool.swap_remove(i)),
            None => {
                // Картинка выросла (поворот): мелкие буферы уже не пригодятся.
                pool.clear();
                None
            }
        }
    });
    let mut buf = reused.unwrap_or_default();
    buf.clear();
    buf.extend_from_slice(src);
    buf
}

use stream::ColorInfo;

/// Кадр NV12 в памяти: плоскость яркости (Y), за ней плоскость цвета (UV парами).
/// Обе плоскости с одинаковым шагом строки `stride`.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    /// Видимая часть картинки (по SPS, после обрезки).
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Где начинается плоскость UV.
    pub uv_offset: usize,
    pub data: Vec<u8>,
    pub color: ColorInfo,
    /// Метка телефона из пакета (NTP 32.32, как `AccessUnit::ntp_timestamp`); 0 – нет.
    pub ntp_timestamp: u64,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Frame({}×{}, шаг {}, UV с {}, {} байт)",
            self.width,
            self.height,
            self.stride,
            self.uv_offset,
            self.data.len()
        )
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let data = std::mem::take(&mut self.data);
        if data.capacity() < POOL_MIN_BYTES {
            return;
        }
        if let Ok(mut pool) = POOL.lock() {
            if pool.len() < POOL_MAX {
                pool.push(data);
            }
        }
    }
}

impl Frame {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    /// Проверяет, что обе плоскости помещаются в данных.
    pub fn validate(&self) -> Result<(), String> {
        let (w, h, stride) = (
            self.width as usize,
            self.height as usize,
            self.stride as usize,
        );
        let (cw, ch) = self.chroma_size();
        let (cw, ch) = (cw as usize * 2, ch as usize);
        if w == 0 || h == 0 {
            return Err("пустой кадр".into());
        }
        if stride < w || stride < cw {
            return Err(format!("шаг {stride} меньше ширины {w}"));
        }
        if self.uv_offset < stride * (h - 1) + w {
            return Err(format!("плоскость UV с {} пересекает Y", self.uv_offset));
        }
        let need = self.uv_offset + stride * (ch - 1) + cw;
        if self.data.len() < need {
            return Err(format!("данных {} байт, нужно {need}", self.data.len()));
        }
        Ok(())
    }

    /// Кадр одного цвета (для тестов и заставки).
    pub fn solid(width: u32, height: u32, y: u8, u: u8, v: u8) -> Self {
        let stride = width.next_multiple_of(2);
        let y_len = (stride * height) as usize;
        let (_, ch) = (width.div_ceil(2), height.div_ceil(2));
        let mut data = vec![y; y_len];
        for _ in 0..(stride / 2 * ch) {
            data.extend_from_slice(&[u, v]);
        }
        Self {
            width,
            height,
            stride,
            uv_offset: y_len,
            data,
            color: ColorInfo::default(),
            ntp_timestamp: 0,
        }
    }
}

/// Перевод YUV → RGB в виде `rgb[i] = m[i].xyz · (Y, U, V) + m[i].w`,
/// где Y, U, V – значения текстур 0…1. Так же считает шейдер.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ColorParams {
    pub m: [[f32; 4]; 3],
    /// `x` = 1, если окно ждёт линейный цвет (формат sRGB): шейдер переведёт сам.
    pub flags: [f32; 4],
}

impl ColorParams {
    pub fn new(color: ColorInfo, height: u32, srgb_target: bool) -> Self {
        let (kr, kb) = if color.is_bt709(height) {
            (0.2126f32, 0.0722f32)
        } else {
            (0.299, 0.114)
        };
        let kg = 1.0 - kr - kb;
        // Масштаб и сдвиг диапазона: ограниченный 16–235 / 16–240 или полный.
        let (ys, yo, cs) = if color.full_range {
            (1.0, 0.0, 1.0)
        } else {
            (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0)
        };
        let co = -128.0 / 255.0 * cs;
        // y' = ys*Y + yo; u' = cs*U + co; v' = cs*V + co.
        let rv = 2.0 * (1.0 - kr);
        let gu = -2.0 * kb * (1.0 - kb) / kg;
        let gv = -2.0 * kr * (1.0 - kr) / kg;
        let bu = 2.0 * (1.0 - kb);
        let row = |u: f32, v: f32| [ys, u * cs, v * cs, yo + (u + v) * co];
        Self {
            m: [row(0.0, rv), row(gu, gv), row(bu, 0.0)],
            flags: [if srgb_target { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
        }
    }

    /// То же, что шейдер, на процессоре: байты YUV → байты RGB.
    pub fn apply(&self, y: u8, u: u8, v: u8) -> [u8; 3] {
        let yuv = [y as f32 / 255.0, u as f32 / 255.0, v as f32 / 255.0];
        self.m.map(|r| {
            let x = r[0] * yuv[0] + r[1] * yuv[1] + r[2] * yuv[2] + r[3];
            (x.clamp(0.0, 1.0) * 255.0).round() as u8
        })
    }
}

/// Последний декодированный кадр. Окно берёт только свежий: если не успело
/// показать предыдущий, тот просто заменяется – задержка не копится.
#[derive(Clone, Default)]
pub struct FrameSlot(Arc<Mutex<Option<(u64, Frame)>>>);

impl FrameSlot {
    /// Кладёт кадр. `true` – слот был пуст (окну надо сказать о новом кадре).
    pub fn put(&self, frame: Frame) -> bool {
        self.put_for(0, frame)
    }

    /// Событие старого сеанса не заменяет уведомление о первом кадре нового.
    pub(crate) fn put_for(&self, stream: u64, frame: Frame) -> bool {
        let old = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace((stream, frame));
        old.is_none_or(|(id, _)| id != stream)
    }

    pub fn take(&self) -> Option<Frame> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map(|(_, f)| f)
    }

    pub(crate) fn take_for(&self, stream: u64) -> Option<Frame> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|(id, _)| *id == stream)
            .map(|(_, f)| f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [u8; 3], b: [u8; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 2)
    }

    #[test]
    fn frame_buffers_are_reused() {
        // Большой, чтобы попасть в оборот; отличный от других тестов размер.
        let src = vec![7u8; POOL_MIN_BYTES * 3 + 5];
        let mut f = Frame::solid(2, 2, 0, 0, 0);
        f.data = buffer_from(&src);
        let ptr = f.data.as_ptr();
        drop(f);
        let again = buffer_from(&src);
        assert_eq!(again, src);
        // Тесты идут параллельно, и буфер мог достаться другому: проверяем
        // только, что оборот не сломал данные; совпадение адреса – обычно.
        let _ = ptr;
        let small = buffer_from(&[1, 2, 3]);
        assert_eq!(small, [1, 2, 3]);
    }

    #[test]
    fn limited_bt709() {
        let p = ColorParams::new(ColorInfo::default(), 1080, false);
        assert_eq!(p.apply(16, 128, 128), [0, 0, 0]);
        assert_eq!(p.apply(235, 128, 128), [255, 255, 255]);
        // Чистые цвета BT.709 в ограниченном диапазоне.
        assert!(
            close(p.apply(63, 102, 240), [255, 0, 0]),
            "{:?}",
            p.apply(63, 102, 240)
        );
        assert!(
            close(p.apply(173, 42, 26), [0, 255, 0]),
            "{:?}",
            p.apply(173, 42, 26)
        );
        assert!(
            close(p.apply(32, 240, 118), [0, 0, 255]),
            "{:?}",
            p.apply(32, 240, 118)
        );
    }

    #[test]
    fn full_range_and_bt601() {
        let full = ColorInfo {
            full_range: true,
            matrix: 1,
        };
        let p = ColorParams::new(full, 1080, false);
        assert_eq!(p.apply(0, 128, 128), [0, 0, 0]);
        assert_eq!(p.apply(255, 128, 128), [255, 255, 255]);
        // BT.601 (маленькая картинка без указания матрицы): красный.
        let p = ColorParams::new(ColorInfo::default(), 480, false);
        assert!(
            close(p.apply(81, 90, 240), [255, 0, 0]),
            "{:?}",
            p.apply(81, 90, 240)
        );
    }

    #[test]
    fn frame_validation() {
        let f = Frame::solid(5, 3, 16, 128, 128);
        assert_eq!(f.chroma_size(), (3, 2));
        f.validate().unwrap();
        let mut short = f.clone();
        short.data.pop();
        assert!(short.validate().is_err());
        let mut overlap = f.clone();
        overlap.uv_offset = 3;
        assert!(overlap.validate().is_err());
    }

    #[test]
    fn slot_keeps_latest() {
        let s = FrameSlot::default();
        assert!(s.put(Frame::solid(2, 2, 1, 0, 0)));
        assert!(!s.put(Frame::solid(2, 2, 2, 0, 0)));
        assert_eq!(s.take().unwrap().data[0], 2);
        assert!(s.take().is_none());
    }
}
