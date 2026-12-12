//! Сверка с эталоном: `eld_compare кадры.eld эталон.f32` (кадры: [u16 BE длина][данные]).
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).unwrap();
    let raw = std::fs::read(&a[2]).unwrap();
    let reference: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let mut dec =
        audio::EldDecoder::new(audio::AudioConfig::parse(&audio::AudioConfig::IPHONE).unwrap());
    let (mut pos, mut frame, mut max, mut worst) = (0, 0, 0f32, 0);
    let mut out = vec![0f32; 960];
    let t = std::time::Instant::now();
    while pos < data.len() {
        let len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        pos += 2;
        dec.decode(&data[pos..pos + len], &mut out).unwrap();
        pos += len;
        for (i, s) in out.iter().enumerate() {
            let d = (s - reference[frame * 960 + i]).abs();
            if d > max {
                max = d;
                worst = frame;
            }
        }
        frame += 1;
    }
    println!(
        "кадров {frame}, наибольшее расхождение {max:.2e} (кадр {worst}), {:?}",
        t.elapsed()
    );
}
