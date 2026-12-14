//! Имитатор iPhone: проходит FairPlay и SETUP без сопряжения, затем шлёт видео
//! из файла Annex B (.h264) с нужной частотой кадров – как телефон при повторе экрана.
//! С `--audio` ещё и звук: кадры AAC-ELD по UDP, как iPhone (каждый трижды,
//! синхронизация раз в 0,17 с), по кругу, пока идёт видео.
//!
//! `fakephone [адрес:порт] [файл.h264] [--fps 60] [--loops 1] [--hold секунд] [--audio файл.eld]`
//!
//! Файл `.eld` – кадры подряд, перед каждым длина (2 байта, big-endian), как
//! `crates/audio/tests/data/eld-*.eld`.

use std::io::{Cursor, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use plist::Value;
use stream::sim::{phone_chunks, PhoneChunk};

struct Rtsp {
    s: TcpStream,
    cseq: u32,
}

impl Rtsp {
    fn send(&mut self, method: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
        self.cseq += 1;
        let mut req = format!(
            "{method} {} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: AirPlay/690.7.1\r\n",
            if method == "POST" {
                "/fp-setup"
            } else {
                "rtsp://fake/1"
            },
            self.cseq
        );
        if !body.is_empty() {
            req.push_str("Content-Type: application/x-apple-binary-plist\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend_from_slice(body);
        self.s.write_all(&bytes).map_err(|e| e.to_string())?;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .map_or(0, |v| v.trim().parse().unwrap_or(0));
                if buf.len() >= end + 4 + len {
                    let status = head
                        .split(' ')
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    return Ok((status, buf[end + 4..end + 4 + len].to_vec()));
                }
            }
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("приёмник закрыл соединение".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }
}

fn bplist(d: plist::Dictionary) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d)).unwrap();
    out
}

fn packet(ty: u8, sub: u8, payload: &[u8], ntp: u64) -> Vec<u8> {
    let mut h = vec![0u8; 128];
    h[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    h[4] = ty;
    h[5] = sub;
    h[8..16].copy_from_slice(&ntp.to_le_bytes());
    h.extend_from_slice(payload);
    h
}

/// Часы телефона: секунды с «загрузки» (тысяча секунд назад) в NTP 32.32.
#[derive(Clone, Copy)]
struct PhoneClock(Instant);

impl PhoneClock {
    fn ntp(&self, at: Instant) -> u64 {
        let d = at.duration_since(self.0) + Duration::from_secs(1000);
        (d.as_secs() << 32) | ((u64::from(d.subsec_nanos()) << 32) / 1_000_000_000)
    }
}

fn eld_frames(data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 2 <= data.len() {
        let len = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        let frame = data
            .get(pos + 2..pos + 2 + len)
            .ok_or("файл .eld обрезан")?;
        out.push(frame.to_vec());
        pos += 2 + len;
    }
    if out.is_empty() {
        return Err("в файле .eld нет кадров".into());
    }
    Ok(out)
}

/// Звук как от iPhone. Работает, пока не выставлен `stop`.
fn send_audio(
    data: UdpSocket,
    control: UdpSocket,
    cipher: stream::AudioCipher,
    frames: Vec<Vec<u8>>,
    clock: PhoneClock,
    stop: Arc<AtomicBool>,
) {
    let rtp0: u32 = 0xffff_0000; // скоро переход через 2³²
    let start = Instant::now();
    let rtp_packet = |seq: u16, rtp: u32, body: &[u8]| {
        let mut p = vec![0x80, 0x60];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&rtp.to_be_bytes());
        p.extend_from_slice(&[0; 4]);
        p.extend_from_slice(body);
        p
    };
    let mut sent = Vec::<Vec<u8>>::new();
    let mut i = 0u32;
    while !stop.load(Ordering::Relaxed) {
        // Кадр `i` записан в `capture`, готов и отправлен через длину кадра.
        let capture = start + Duration::from_nanos(u64::from(i) * 480 * 1_000_000_000 / 44_100);
        let due = capture + Duration::from_nanos(480 * 1_000_000_000 / 44_100);
        if let Some(w) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(w);
        }
        let rtp = rtp0.wrapping_add(i * 480);
        let seq = i as u16;
        let body = if i < 10 {
            vec![0x00, 0x68, 0x34, 0x00] // начало потока: «нет данных»
        } else {
            let mut b = frames[(i as usize - 10) % frames.len()].clone();
            cipher.encrypt(&mut b);
            b
        };
        sent.push(rtp_packet(seq, rtp, &body));
        if sent.len() > 3 {
            sent.remove(0);
        }
        // Каждый пакет трижды: 0 | 0 1 | 0 1 2 | 1 2 3 …
        for p in &sent {
            let _ = data.send(p);
        }
        if i.is_multiple_of(16) {
            let mut s = vec![if i == 0 { 0x90 } else { 0x80 }, 0xd4, 0x00, 0x04];
            s.extend_from_slice(&rtp.to_be_bytes());
            let ntp = clock.ntp(capture) + (2_208_988_800u64 << 32);
            s.extend_from_slice(&ntp.to_be_bytes());
            s.extend_from_slice(&rtp.wrapping_add(7497).to_be_bytes());
            let _ = control.send(&s);
        }
        i += 1;
    }
    eprintln!("fakephone: звук – {i} кадров");
}

fn main() {
    if let Err(e) = run() {
        eprintln!("fakephone: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut pos = Vec::new();
    let (mut fps, mut loops, mut hold) = (60.0f64, 1u32, 0.0f64);
    let mut audio_file = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut num = |name: &str| -> Result<f64, String> {
            args.next()
                .and_then(|v| v.parse().ok())
                .ok_or(format!("{name}: нужно число"))
        };
        match a.as_str() {
            "--fps" => fps = num("--fps")?,
            "--loops" => loops = num("--loops")? as u32,
            "--hold" => hold = num("--hold")?,
            "--audio" => audio_file = Some(args.next().ok_or("--audio: нужен файл .eld")?),
            _ => pos.push(a),
        }
    }
    let addr = pos.first().cloned().unwrap_or("127.0.0.1:7000".into());
    let file = pos.get(1).ok_or("укажите файл .h264")?;
    let annexb = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let chunks = phone_chunks(&annexb);

    let clock = PhoneClock(Instant::now());
    let mut c = Rtsp {
        s: TcpStream::connect(&addr).map_err(|e| format!("{addr}: {e}"))?,
        cseq: 0,
    };
    let host = addr
        .rsplit_once(':')
        .map_or(addr.as_str(), |(h, _)| h)
        .to_owned();

    // FairPlay: те же сообщения, что шлёт iPhone (режим 3).
    let fp1 = [
        0x46, 0x50, 0x4c, 0x59, 3, 1, 1, 0, 0, 0, 0, 4, 2, 0, 0, 0xbb,
    ];
    let mut fp2 = [0u8; 164];
    fp2[..12].copy_from_slice(&[0x46, 0x50, 0x4c, 0x59, 3, 1, 3, 0, 0, 0, 0, 0x98]);
    for m in [&fp1[..], &fp2[..]] {
        c.send("POST", m)?;
    }
    let mut fp = fairplay::FairPlay::new();
    fp.fp_setup(&fp1).map_err(|e| e.to_string())?;
    fp.fp_setup(&fp2).map_err(|e| e.to_string())?;
    let ekey = [3u8; 72];
    let fp_key = fp.decrypt_key(&ekey).map_err(|e| e.to_string())?;
    let key = stream::session_key(&fp_key, None);

    let mut d = plist::Dictionary::new();
    d.insert("ekey".into(), Value::Data(ekey.to_vec()));
    d.insert("eiv".into(), Value::Data(vec![2; 16]));
    d.insert("name".into(), Value::String("Имитатор".into()));
    let (st, _) = c.send("SETUP", &bplist(d))?;
    if st != 200 {
        return Err(format!("SETUP ключей: {st}"));
    }

    let conn_id: u64 = 0x1234_5678_9abc;
    let mut s = plist::Dictionary::new();
    s.insert("type".into(), Value::Integer(110.into()));
    s.insert("streamConnectionID".into(), Value::Integer(conn_id.into()));
    let mut d = plist::Dictionary::new();
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s)]));
    let (st, body) = c.send("SETUP", &bplist(d))?;
    if st != 200 {
        return Err(format!("SETUP видео: {st}"));
    }
    let v = Value::from_reader(Cursor::new(&body)).map_err(|e| e.to_string())?;
    let port = v
        .as_dictionary()
        .and_then(|d| d.get("streams"))
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .and_then(|s| s.as_dictionary())
        .and_then(|s| s.get("dataPort"))
        .and_then(|p| p.as_unsigned_integer())
        .ok_or("нет dataPort")? as u16;
    let mut video = TcpStream::connect((host.as_str(), port)).map_err(|e| e.to_string())?;
    video.set_nodelay(true).ok();
    eprintln!(
        "fakephone: видео на порт {port}, {} пакетов × {loops}",
        chunks.len()
    );

    // Звук: SETUP типа 96, как iPhone при первом звуке.
    let stop_audio = Arc::new(AtomicBool::new(false));
    let audio_thread = match &audio_file {
        None => None,
        Some(f) => {
            let frames = eld_frames(&std::fs::read(f).map_err(|e| format!("{f}: {e}"))?)?;
            let data = UdpSocket::bind((host.as_str(), 0)).map_err(|e| e.to_string())?;
            let control = UdpSocket::bind((host.as_str(), 0)).map_err(|e| e.to_string())?;
            let mut s = plist::Dictionary::new();
            s.insert("type".into(), Value::Integer(96.into()));
            s.insert("ct".into(), Value::Integer(8.into()));
            s.insert("spf".into(), Value::Integer(480.into()));
            s.insert(
                "controlPort".into(),
                Value::Integer(
                    u64::from(control.local_addr().map_err(|e| e.to_string())?.port()).into(),
                ),
            );
            let mut d = plist::Dictionary::new();
            d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s)]));
            let (st, body) = c.send("SETUP", &bplist(d))?;
            if st != 200 {
                return Err(format!("SETUP звука: {st}"));
            }
            let v = Value::from_reader(Cursor::new(&body)).map_err(|e| e.to_string())?;
            let port = |name: &str| {
                v.as_dictionary()
                    .and_then(|d| d.get("streams"))
                    .and_then(|s| s.as_array())
                    .and_then(|a| a.first())
                    .and_then(|s| s.as_dictionary())
                    .and_then(|s| s.get(name))
                    .and_then(|p| p.as_unsigned_integer())
                    .map(|p| p as u16)
                    .ok_or(format!("нет {name}"))
            };
            data.connect((host.as_str(), port("dataPort")?))
                .map_err(|e| e.to_string())?;
            control
                .connect((host.as_str(), port("controlPort")?))
                .map_err(|e| e.to_string())?;
            eprintln!("fakephone: звук – {} кадров по кругу", frames.len());
            let cipher = stream::AudioCipher::new(&key, &[2; 16]);
            let stop = stop_audio.clone();
            Some(std::thread::spawn(move || {
                send_audio(data, control, cipher, frames, clock, stop)
            }))
        }
    };

    let mut enc = stream::VideoDecryptor::new(&key, conn_id);
    let measure = std::env::var_os("RMS_FRAME_TIMING").is_some();
    let step = Duration::from_secs_f64(1.0 / fps);
    let start = Instant::now();
    let mut sent = 0u32;
    for _ in 0..loops {
        for chunk in &chunks {
            let (ty, sub, mut payload) = chunk.packet_fields();
            if ty == 0 {
                enc.decrypt(&mut payload);
            }
            let ts = clock.ntp(Instant::now());
            let bytes = packet(ty, sub, &payload, ts);
            let sent_at = (measure && ty == 0).then(std::time::SystemTime::now);
            video.write_all(&bytes).map_err(|e| e.to_string())?;
            if let Some(t) = sent_at.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) {
                eprintln!("send {ts} {}", t.as_nanos());
            }
            if matches!(chunk, PhoneChunk::Frame { .. }) {
                sent += 1;
                let due = start + step * sent;
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        }
    }
    eprintln!(
        "fakephone: отправлено {sent} кадров за {:.1} с",
        start.elapsed().as_secs_f64()
    );
    std::thread::sleep(Duration::from_secs_f64(hold));
    if let Some(t) = audio_thread {
        stop_audio.store(true, Ordering::Relaxed);
        let _ = t.join();
        let mut s = plist::Dictionary::new();
        s.insert("type".into(), Value::Integer(96.into()));
        let mut d = plist::Dictionary::new();
        d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s)]));
        let _ = c.send("TEARDOWN", &bplist(d));
    }
    // Как iOS 27: сначала закрывается видео, потом TEARDOWN.
    drop(video);
    std::thread::sleep(Duration::from_millis(300));
    let _ = c.send("TEARDOWN", &[]);
    Ok(())
}
