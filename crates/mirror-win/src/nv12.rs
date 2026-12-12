//! Раскладка буфера NV12 от декодера: шаг строки и высота плоскости Y.
//! Отдельно от Media Foundation, чтобы проверять тестами на любой ОС.

/// По длине данных и выходному типу декодера находит (шаг, высота плоскости Y).
///
/// Декодер отдаёт кадр выровненным: ширина и высота кратны 16, а у буфера
/// видеокарты строки бывают длиннее ширины. Длина NV12 = шаг × высота × 3/2,
/// поэтому, зная одно, можно найти другое.
pub fn layout(
    len: usize,
    width: u32,
    height: u32,
    default_stride: Option<u32>,
) -> Result<(u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("нулевой размер кадра".into());
    }
    let fits = |stride: usize, plane: usize| len >= stride * plane + stride * plane.div_ceil(2);
    // 1. Шаг известен (из типа или равен ширине) – находим высоту плоскости.
    let mut strides = Vec::new();
    if let Some(s) = default_stride.filter(|s| *s >= width) {
        strides.push(s as usize);
    }
    strides.push(width as usize);
    for &s in &strides {
        if (len * 2).is_multiple_of(3 * s) {
            let plane = len * 2 / (3 * s);
            if plane >= height as usize {
                return Ok((s as u32, plane as u32));
            }
        }
    }
    // 2. Высота плоскости равна высоте типа – находим шаг.
    let h = height as usize;
    if (len * 2).is_multiple_of(3 * h) {
        let s = len * 2 / (3 * h);
        if s >= width as usize {
            return Ok((s as u32, height));
        }
    }
    // 3. В буфере лишние байты в конце: шаг из типа, высота из типа.
    let s = strides[0];
    if fits(s, h) {
        return Ok((s as u32, height));
    }
    Err(format!(
        "неизвестная раскладка NV12: {len} байт для {width}×{height}, шаг {default_stride:?}"
    ))
}

/// Высота плоскости Y, когда шаг строки известен точно (его сообщил буфер).
/// Плоскость бывает выше кадра: декодер выравнивает высоту до 16 и больше.
pub fn plane_height(len: usize, stride: u32, height: u32) -> Result<u32, String> {
    let s = stride as usize;
    if s == 0 {
        return Err("нулевой шаг строки".into());
    }
    let h = height as usize;
    if (len * 2).is_multiple_of(3 * s) && len * 2 / (3 * s) >= h {
        return Ok((len * 2 / (3 * s)) as u32);
    }
    // В конце буфера лишние байты – считаем, что плоскость ровно по кадру.
    if len >= s * h + s * h.div_ceil(2) {
        return Ok(height);
    }
    Err(format!(
        "буфер NV12 мал: {len} байт при шаге {stride} и высоте {height}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_aligned_buffer() {
        // 1920×1088, шаг равен ширине.
        assert_eq!(
            layout(1920 * 1088 * 3 / 2, 1920, 1088, Some(1920)),
            Ok((1920, 1088))
        );
        // Шаг не указан.
        assert_eq!(layout(512 * 1088 * 3 / 2, 512, 1088, None), Ok((512, 1088)));
    }

    #[test]
    fn padded_texture_height() {
        // Текстура видеокарты выше, чем кадр: 1920×1104 при типе 1920×1088.
        assert_eq!(
            layout(1920 * 1104 * 3 / 2, 1920, 1088, Some(1920)),
            Ok((1920, 1104))
        );
    }

    #[test]
    fn wider_pitch() {
        // Шаг 2048 при ширине 1920, тип о шаге молчит.
        assert_eq!(
            layout(2048 * 1088 * 3 / 2, 1920, 1088, None),
            Ok((2048, 1088))
        );
        // Шаг из типа.
        assert_eq!(
            layout(2048 * 1088 * 3 / 2, 1920, 1088, Some(2048)),
            Ok((2048, 1088))
        );
    }

    #[test]
    fn trailing_bytes_and_errors() {
        let len = 512 * 1088 * 3 / 2 + 7;
        assert_eq!(layout(len, 512, 1088, Some(512)), Ok((512, 1088)));
        assert!(layout(100, 512, 1088, Some(512)).is_err());
        assert!(layout(100, 0, 1088, None).is_err());
    }

    #[test]
    fn plane_height_from_known_stride() {
        // 48×64 и 64×48 одной длины – шаг от буфера снимает неоднозначность.
        assert_eq!(plane_height(64 * 48 * 3 / 2, 48, 64), Ok(64));
        assert_eq!(plane_height(64 * 64 * 3 / 2, 64, 64), Ok(64));
        assert_eq!(plane_height(1920 * 1104 * 3 / 2, 1920, 1088), Ok(1104));
        assert_eq!(plane_height(64 * 64 * 3 / 2 + 100, 64, 64), Ok(64));
        assert!(plane_height(100, 64, 64).is_err());
        assert!(plane_height(100, 0, 64).is_err());
    }
}
