//! Каналы данных, которые открывает SETUP: видео (TCP) и звук (UDP).
//!
//! Видео (этапы 3–4): пакеты расшифровываются, кадры переводятся в Annex B и
//! собираются в «единицы доступа» – то, что потом получит декодер (этап 5).
//! По желанию поток пишется в файл `.h264`, который играет VLC или ffplay.
//! Звук (этап 6) – в модуле [`crate::audio`].

use std::fs::File;
use std::io::{BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use stream::{
    avcc_to_annexb, read_packet, CodecConfig, H264Error, PacketHeader, PacketKind, SpsInfo,
    VideoDecryptor,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

/// События медиа для журнала, окна и тестов.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    VideoConnected {
        peer: SocketAddr,
    },
    /// Результат проверки первых кадров: расшифрованные данные похожи на H.264.
    VideoKeyCheck {
        ok: bool,
    },
    /// Новые параметры кодека: начало потока или поворот экрана.
    VideoFormat {
        width: u32,
        height: u32,
    },
    VideoEnded {
        reason: String,
    },
    /// Пришёл первый пакет звука.
    AudioConnected {
        peer: SocketAddr,
    },
}

pub(crate) fn unspecified_like(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        },
    }
}

pub(crate) fn same_host(a: IpAddr, b: IpAddr) -> bool {
    let norm = |ip: IpAddr| match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    norm(a) == norm(b)
}

/// Занятый UDP-порт (timing, звук).
pub struct UdpPort {
    socket: UdpSocket,
}

impl UdpPort {
    pub fn bind_like(peer: IpAddr) -> std::io::Result<Self> {
        Ok(Self {
            socket: UdpSocket::bind(SocketAddr::new(unspecified_like(peer), 0))?,
        })
    }
    pub fn port(&self) -> u16 {
        self.socket.local_addr().map(|a| a.port()).unwrap_or(0)
    }
    pub(crate) fn into_std(self) -> UdpSocket {
        self.socket
    }
}

/// Приём видео. При удалении канал закрывается.
pub struct VideoChannel {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl VideoChannel {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for VideoChannel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Правдоподобен ли расшифрованный кадр: первая NAL-единица с длиной в 4 байта
/// big-endian, запрещённый бит 0, тип 1 (кадр), 5 (ключевой) или 6 (SEI).
pub fn looks_like_h264(frame: &[u8]) -> bool {
    if frame.len() < 5 {
        return false;
    }
    let len = u32::from_be_bytes(frame[..4].try_into().expect("4 байта")) as usize;
    let nal = frame[4];
    len > 0 && len <= frame.len() - 4 && nal & 0x80 == 0 && matches!(nal & 0x1f, 1 | 5 | 6)
}

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
const STATS_EVERY: Duration = Duration::from_secs(5);
const FRAMES_TO_CHECK: u32 = 3;
/// Сколько плохих кадров подробно описывать в журнале; дальше – только счётчик.
const BAD_FRAMES_TO_LOG: u64 = 5;
/// Предел файла `.h264`: около 1,5 часа видео 1080p.
pub const MAX_DUMP_BYTES: u64 = 4 << 30;

/// Кадр, готовый для декодера: Annex B, при смене параметров с SPS/PPS впереди.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    /// Есть IDR-срез: с этого кадра можно начать декодирование.
    pub keyframe: bool,
    /// Время телефона из заголовка пакета.
    pub ntp_timestamp: u64,
    /// Первый кадр нового формата (начало потока или поворот экрана).
    pub new_format: Option<SpsInfo>,
}

/// Куда отдавать кадры: декодер и окно. Вызывается из задачи приёма видео,
/// поэтому реализация не должна блокировать надолго.
pub trait VideoSink: Send + Sync {
    /// Телефон подключил видеопоток. `stream` – номер потока, растёт с каждым.
    fn stream_started(&self, stream: u64, title: &str);
    fn access_unit(&self, stream: u64, au: AccessUnit);
    /// Поток закончился: телефон закрыл его, TEARDOWN или отключение.
    fn stream_ended(&self, stream: u64);
}

/// Приёмник кадров для настроек: `Arc` с отладочным выводом.
#[derive(Clone)]
pub struct SharedSink(pub Arc<dyn VideoSink>);

impl std::fmt::Debug for SharedSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedSink")
    }
}

pub(crate) static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);

/// Сообщает приёмнику о конце потока при любом выходе, в том числе при отмене задачи.
struct SinkGuard {
    sink: Arc<dyn VideoSink>,
    stream: u64,
}

impl SinkGuard {
    fn start(sink: Arc<dyn VideoSink>, title: &str) -> Self {
        let stream = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
        sink.stream_started(stream, title);
        Self { sink, stream }
    }
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        self.sink.stream_ended(self.stream);
    }
}

/// Что передать в канал видео, кроме ключей.
#[derive(Clone, Default)]
pub struct VideoOptions {
    pub dump_dir: Option<PathBuf>,
    pub sink: Option<SharedSink>,
    /// Имя телефона для заголовка окна.
    pub title: String,
}

/// Обработка пакетов видео без сети: расшифровка, проверка ключа, Annex B.
pub struct VideoPipeline {
    decryptor: VideoDecryptor,
    events: broadcast::Sender<MediaEvent>,
    /// SPS/PPS, которые надо поставить перед следующим кадром.
    pending_config: Option<Vec<u8>>,
    /// Новый формат, о котором ещё не сказали в кадре.
    pending_format: Option<SpsInfo>,
    have_config: bool,
    format: Option<SpsInfo>,
    paused: bool,
    checked: u32,
    plausible: u32,
    pub stats: VideoStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoStats {
    pub frames: u64,
    pub keyframes: u64,
    pub bytes: u64,
    /// Кадры, которые не удалось разобрать после расшифровки.
    pub bad: u64,
    /// Кадры до первых SPS/PPS: декодировать их нечем.
    pub before_config: u64,
}

impl VideoPipeline {
    pub fn new(
        key: &[u8; 16],
        stream_connection_id: u64,
        events: broadcast::Sender<MediaEvent>,
    ) -> Self {
        Self {
            decryptor: VideoDecryptor::new(key, stream_connection_id),
            events,
            pending_config: None,
            pending_format: None,
            have_config: false,
            format: None,
            paused: false,
            checked: 0,
            plausible: 0,
            stats: VideoStats::default(),
        }
    }

    /// Обрабатывает пакет. Возвращает кадр для декодера, если он получился.
    pub fn handle(&mut self, header: &PacketHeader, mut payload: Vec<u8>) -> Option<AccessUnit> {
        self.stats.bytes += payload.len() as u64;
        match header.kind {
            PacketKind::CodecConfig => {
                self.codec_config(header, &payload);
                None
            }
            PacketKind::Frame { keyframe } => {
                // Расшифровываем каждый кадр: счётчик AES-CTR идёт через весь поток.
                self.decryptor.decrypt(&mut payload);
                self.stats.frames += 1;
                self.stats.keyframes += u64::from(keyframe);
                self.check_key(&payload);
                match avcc_to_annexb(&mut payload) {
                    Ok(_) if !self.have_config => {
                        self.stats.before_config += 1;
                        None
                    }
                    Ok(summary) => {
                        let data = match self.pending_config.take() {
                            Some(mut cfg) => {
                                cfg.extend_from_slice(&payload);
                                cfg
                            }
                            None => payload,
                        };
                        Some(AccessUnit {
                            data,
                            keyframe: keyframe || summary.idr,
                            ntp_timestamp: header.ntp_timestamp,
                            new_format: self.pending_format.take(),
                        })
                    }
                    Err(e) => {
                        self.stats.bad += 1;
                        if self.stats.bad <= BAD_FRAMES_TO_LOG {
                            tracing::warn!("видео: кадр отброшен – {e}");
                        }
                        None
                    }
                }
            }
            PacketKind::Heartbeat | PacketKind::Report => None,
            PacketKind::Other(t) => {
                tracing::debug!(t, "видео: пакет неизвестного типа");
                None
            }
        }
    }

    fn codec_config(&mut self, header: &PacketHeader, payload: &[u8]) {
        let paused = header.stream_paused();
        if paused != self.paused {
            self.paused = paused;
            tracing::info!(
                "видео: {}",
                if paused {
                    "телефон приостановил поток (экран заблокирован?)"
                } else {
                    "поток возобновлён"
                }
            );
        }
        let config = match CodecConfig::parse(payload) {
            Ok(c) => c,
            Err(e @ H264Error::Hevc) => {
                tracing::error!("видео: {e}");
                return;
            }
            Err(e) => {
                tracing::warn!(
                    bytes = payload.len(),
                    "видео: параметры кодека не разобраны – {e}"
                );
                return;
            }
        };
        match config.sps_info() {
            Ok(info) if Some(info) != self.format => {
                tracing::info!(
                    screen = ?header.video_size(),
                    full_range = info.color.full_range,
                    matrix = info.color.matrix,
                    "видео: формат {info}"
                );
                self.format = Some(info);
                self.pending_format = Some(info);
                let _ = self.events.send(MediaEvent::VideoFormat {
                    width: info.width,
                    height: info.height,
                });
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("видео: {e}"),
        }
        self.pending_config = Some(config.annexb());
        self.have_config = true;
    }

    fn check_key(&mut self, frame: &[u8]) {
        if self.checked >= FRAMES_TO_CHECK {
            return;
        }
        self.checked += 1;
        self.plausible += u32::from(looks_like_h264(frame));
        if self.checked == FRAMES_TO_CHECK {
            let ok = self.plausible == FRAMES_TO_CHECK;
            if ok {
                tracing::info!("видео: ключ подошёл – кадры расшифровываются в H.264");
            } else {
                tracing::warn!(
                    plausible = self.plausible,
                    "видео: после расшифровки не H.264 – ключ или IV вычислены неверно"
                );
            }
            let _ = self.events.send(MediaEvent::VideoKeyCheck { ok });
        }
    }
}

/// Запись видео в файл `.h264` (Annex B). Файл дописывается и при обрыве:
/// буфер сбрасывается при удалении.
pub struct H264Dump {
    out: BufWriter<File>,
    path: PathBuf,
    written: u64,
    full: bool,
}

impl H264Dump {
    /// Создаёт `video-<время начала>-<номер>-<ширина>x<высота>.h264`.
    /// Файлы одной сессии сортируются по имени в порядке записи.
    pub fn create(dir: &Path, session: u64, part: u32, label: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("video-{session}-{part:03}-{label}.h264"));
        let out = BufWriter::with_capacity(1 << 20, File::create(&path)?);
        tracing::info!(path = %path.display(), "видео: пишу поток в файл");
        Ok(Self {
            out,
            path,
            written: 0,
            full: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&mut self, au: &AccessUnit) -> std::io::Result<()> {
        if self.full {
            return Ok(());
        }
        if self.written + au.data.len() as u64 > MAX_DUMP_BYTES {
            self.full = true;
            tracing::warn!(
                "видео: файл достиг {} ГиБ, запись остановлена",
                MAX_DUMP_BYTES >> 30
            );
            return Ok(());
        }
        self.out.write_all(&au.data)?;
        self.written += au.data.len() as u64;
        Ok(())
    }
}

impl Drop for H264Dump {
    fn drop(&mut self) {
        match self.out.flush() {
            Ok(()) => tracing::info!(
                path = %self.path.display(),
                mib = format!("{:.1}", self.written as f64 / 1048576.0),
                "видео: файл сохранён"
            ),
            Err(e) => tracing::error!(path = %self.path.display(), "видео: файл не дописан – {e}"),
        }
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Запись видео по файлам: при смене формата (повороте экрана) – новый файл.
/// Плееры плохо переносят смену разрешения внутри «голого» `.h264`.
struct DumpSet {
    dir: PathBuf,
    session: u64,
    part: u32,
    current: Option<H264Dump>,
    failed: bool,
}

impl DumpSet {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            session: unix_secs(),
            part: 0,
            current: None,
            failed: false,
        }
    }

    fn write(&mut self, au: &AccessUnit) {
        if self.failed {
            return;
        }
        if self.current.is_none() || au.new_format.is_some() {
            self.current = None; // сохраняет предыдущий файл
            self.part += 1;
            let label = au.new_format.map_or_else(
                || "video".to_owned(),
                |f| format!("{}x{}", f.width, f.height),
            );
            match H264Dump::create(&self.dir, self.session, self.part, &label) {
                Ok(d) => self.current = Some(d),
                Err(e) => {
                    tracing::error!(dir = %self.dir.display(), "видео: файл не создан – {e}");
                    self.failed = true;
                    return;
                }
            }
        }
        if let Some(d) = self.current.as_mut() {
            if let Err(e) = d.write(au) {
                tracing::error!(path = %d.path().display(), "видео: запись прервана – {e}");
                self.current = None;
                self.failed = true;
            }
        }
    }
}

pub fn start_video(
    peer: IpAddr,
    session_key: [u8; 16],
    stream_connection_id: u64,
    events: broadcast::Sender<MediaEvent>,
    options: VideoOptions,
) -> std::io::Result<VideoChannel> {
    let std_listener = std::net::TcpListener::bind(SocketAddr::new(unspecified_like(peer), 0))?;
    std_listener.set_nonblocking(true)?;
    let port = std_listener.local_addr()?.port();
    let listener = TcpListener::from_std(std_listener)?;
    let task = tokio::spawn(async move {
        let pipeline = VideoPipeline::new(&session_key, stream_connection_id, events.clone());
        let reason = video_task(listener, peer, pipeline, options, &events).await;
        tracing::info!("видео: поток закрыт – {reason}");
        let _ = events.send(MediaEvent::VideoEnded { reason });
    });
    Ok(VideoChannel { port, task })
}

async fn video_task(
    listener: TcpListener,
    peer: IpAddr,
    mut pipeline: VideoPipeline,
    options: VideoOptions,
    events: &broadcast::Sender<MediaEvent>,
) -> String {
    // Ждём подключения от того же телефона; чужие соединения сразу закрываем.
    let deadline = tokio::time::Instant::now() + ACCEPT_TIMEOUT;
    let (mut stream, from) = loop {
        match tokio::time::timeout_at(deadline, listener.accept()).await {
            Err(_) => return format!("телефон не подключился за {} с", ACCEPT_TIMEOUT.as_secs()),
            Ok(Err(e)) => return format!("accept: {e}"),
            Ok(Ok((s, from))) if same_host(from.ip(), peer) => break (s, from),
            Ok(Ok((_, from))) => tracing::warn!(%from, "видео: чужое подключение отклонено"),
        }
    };
    drop(listener);
    tracing::info!(%from, "видео: телефон подключился");
    let _ = events.send(MediaEvent::VideoConnected { peer: from });

    let mut dumps = options.dump_dir.map(DumpSet::new);
    let guard = options.sink.map(|s| SinkGuard::start(s.0, &options.title));
    let mut last = Instant::now();
    let mut reported = VideoStats::default();
    loop {
        let (header, payload) = match read_packet(&mut stream).await {
            Ok(Some(p)) => p,
            Ok(None) => return "телефон закрыл соединение".into(),
            Err(e) => return e.to_string(),
        };
        if let Some(au) = pipeline.handle(&header, payload) {
            if let Some(d) = dumps.as_mut() {
                d.write(&au);
            }
            if let Some(g) = &guard {
                g.sink.access_unit(g.stream, au);
            }
        }
        if last.elapsed() >= STATS_EVERY {
            let secs = last.elapsed().as_secs_f64();
            let now = pipeline.stats;
            tracing::info!(
                fps = format!("{:.1}", (now.frames - reported.frames) as f64 / secs),
                keyframes = now.keyframes - reported.keyframes,
                kbit_s = ((now.bytes - reported.bytes) as f64 * 8.0 / secs / 1000.0) as u64,
                bad = now.bad,
                "видео: поток идёт"
            );
            reported = now;
            last = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_plausibility() {
        assert!(looks_like_h264(&[0, 0, 0, 2, 0x65, 0x88]));
        assert!(looks_like_h264(&[0, 0, 0, 1, 0x41]));
        assert!(!looks_like_h264(&[0, 0, 0, 9, 0x65, 0x88])); // длина больше данных
        assert!(!looks_like_h264(&[0, 0, 0, 2, 0xe5, 0x88])); // запрещённый бит
        assert!(!looks_like_h264(&[0, 0, 0, 2, 0x67, 0x88])); // SPS в кадре
        assert!(!looks_like_h264(&[0, 0, 0]));
    }

    fn hdr(ty: u8, sub: u8, len: usize) -> PacketHeader {
        let mut raw = [0u8; stream::HEADER_LEN];
        raw[..4].copy_from_slice(&(len as u32).to_le_bytes());
        raw[4] = ty;
        raw[5] = sub;
        raw[8] = 42;
        PacketHeader::parse(raw).unwrap()
    }

    fn encrypted(enc: &mut VideoDecryptor, plain: &[u8]) -> Vec<u8> {
        let mut v = plain.to_vec();
        enc.decrypt(&mut v);
        v
    }

    #[test]
    fn pipeline_builds_access_units() {
        let key = [5u8; 16];
        let (tx, mut rx) = broadcast::channel(16);
        let mut p = VideoPipeline::new(&key, 1, tx);
        let mut enc = VideoDecryptor::new(&key, 1);
        let idr = [0, 0, 0, 3, 0x65, 0x88, 0x84];
        let slice = [0, 0, 0, 2, 0x41, 0x9a];

        // Кадр до SPS/PPS: расшифрован (счётчик CTR сдвинулся), но не отдан.
        let f = encrypted(&mut enc, &idr);
        assert_eq!(p.handle(&hdr(0, 0x10, f.len()), f), None);
        assert_eq!(p.stats.before_config, 1);

        // SPS/PPS: ставятся перед следующим кадром, и только перед ним.
        let cfg = CodecConfig {
            sps: vec![vec![
                0x67, 0x64, 0x00, 0x0a, 0xac, 0xb2, 0x08, 0xf6, 0x02, 0x20,
            ]],
            pps: vec![vec![0x68, 0xeb, 0xe3, 0xcb]],
        };
        let avcc = cfg.to_avcc();
        assert_eq!(p.handle(&hdr(1, 0, avcc.len()), avcc), None);
        let f = encrypted(&mut enc, &idr);
        let au = p.handle(&hdr(0, 0x10, f.len()), f).unwrap();
        let mut want = cfg.annexb();
        want.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        assert_eq!(au.data, want);
        assert!(au.keyframe);
        assert_eq!(au.ntp_timestamp, 42);
        assert_eq!(au.new_format.map(|f| (f.width, f.height)), Some((64, 48)));
        let f = encrypted(&mut enc, &slice);
        let au = p.handle(&hdr(0, 0, f.len()), f).unwrap();
        assert_eq!(au.data, [0, 0, 0, 1, 0x41, 0x9a]);
        assert!(!au.keyframe);
        assert_eq!(au.new_format, None);

        // Испорченный кадр отбрасывается и считается.
        let f = encrypted(&mut enc, &[0, 0, 0, 9, 0x41]);
        assert_eq!(p.handle(&hdr(0, 0, f.len()), f), None);
        assert_eq!(p.stats.bad, 1);
        assert_eq!(p.stats.frames, 4);

        // Ключ подошёл, формат объявлен.
        let mut got = Vec::new();
        while let Ok(e) = rx.try_recv() {
            got.push(e);
        }
        assert!(
            got.contains(&MediaEvent::VideoKeyCheck { ok: true }),
            "{got:?}"
        );
        assert!(got
            .iter()
            .any(|e| matches!(e, MediaEvent::VideoFormat { .. })));
    }

    #[test]
    fn dump_writes_and_flushes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = H264Dump::create(dir.path(), 1, 1, "64x48").unwrap();
        let path = d.path().to_owned();
        let au = AccessUnit {
            data: vec![0, 0, 0, 1, 0x65, 1, 2],
            keyframe: true,
            ntp_timestamp: 0,
            new_format: None,
        };
        d.write(&au).unwrap();
        d.write(&au).unwrap();
        drop(d);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [&au.data[..], &au.data].concat()
        );
        assert!(path.ends_with("video-1-001-64x48.h264"));
    }

    #[test]
    fn host_matching() {
        let v4: IpAddr = "192.168.1.5".parse().unwrap();
        let mapped: IpAddr = "::ffff:192.168.1.5".parse().unwrap();
        assert!(same_host(v4, mapped));
        assert!(!same_host(v4, "192.168.1.6".parse().unwrap()));
        assert_eq!(unspecified_like(mapped), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }
}
