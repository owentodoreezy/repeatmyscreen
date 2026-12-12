//! Приём звука (этап 6): RTP по UDP, AES-128-CBC, AAC-ELD.
//! Логика повторяет `raop_rtp.c` и `raop_buffer.c` UxPlay.
//!
//! Два порта. На порт данных идут пакеты RTP со звуком; каждый телефон шлёт
//! трижды (0 0 1 0 1 2 1 2 3 …), повторы отбрасываем по номеру. На управляющий
//! порт идут синхронизация (время телефона для метки RTP) и пересланные пакеты;
//! туда же мы просим переслать потерянные.
//!
//! Здесь только сеть и расшифровка: декодирование и вывод – у [`AudioSink`].

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use stream::AudioCipher;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;

use crate::media::{same_host, MediaEvent, UdpPort, NEXT_STREAM};

/// Пакет без звука в начале потока AAC-ELD.
pub const NO_DATA_MARKER: [u8; 4] = [0x00, 0x68, 0x34, 0x00];
pub const RTP_HEADER_LEN: usize = 12;
/// Частота меток RTP у звука AirPlay.
pub const RTP_RATE: u32 = 44_100;

/// Формат из SETUP: `ct` – кодек (2 – ALAC, 4 – AAC, 8 – AAC-ELD), `spf` – сэмплов в пакете.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub codec: u64,
    pub frames_per_packet: u32,
}

impl AudioFormat {
    pub const AAC_ELD: u64 = 8;

    pub fn name(&self) -> &'static str {
        match self.codec {
            2 => "ALAC",
            4 => "AAC",
            8 => "AAC-ELD",
            _ => "неизвестный",
        }
    }
}

/// Расшифрованный пакет звука.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub seq: u16,
    /// Метка RTP: номер первого сэмпла при 44100 Гц.
    pub rtp: u32,
    /// Расшифрованный кадр; пустой – пакет «нет данных» (тишина).
    pub data: Vec<u8>,
    pub arrived: Instant,
}

/// Куда отдавать звук. Вызывается из задачи приёма, поэтому не должна блокировать.
pub trait AudioSink: Send + Sync {
    fn stream_started(&self, stream: u64, format: AudioFormat);
    /// Новый пакет (повторы уже отброшены). Порядок может нарушаться.
    fn packet(&self, stream: u64, packet: AudioPacket);
    /// Сэмпл с меткой `rtp` записан в момент `phone_ns` по часам телефона
    /// (наносекунды с загрузки, те же часы, что у видео).
    fn sync(&self, stream: u64, rtp: u32, phone_ns: u64);
    /// FLUSH: выбросить накопленное (перемотка, пауза).
    fn flush(&self, stream: u64);
    fn stream_ended(&self, stream: u64);
    /// Громкость телефона в дБ: от −30 до 0, −144 – без звука. Не привязана к потоку.
    fn volume(&self, db: f32);
}

/// Приёмник звука для настроек: `Arc` с отладочным выводом.
#[derive(Clone)]
pub struct SharedAudioSink(pub Arc<dyn AudioSink>);

impl std::fmt::Debug for SharedAudioSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedAudioSink")
    }
}

/// Номер, метка и полезная нагрузка пакета RTP.
pub fn parse_rtp(p: &[u8]) -> Option<(u16, u32, &[u8])> {
    if p.len() < RTP_HEADER_LEN {
        return None;
    }
    let seq = u16::from_be_bytes([p[2], p[3]]);
    let rtp = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
    Some((seq, rtp, &p[RTP_HEADER_LEN..]))
}

/// Пакет управляющего порта.
#[derive(Debug, PartialEq, Eq)]
pub enum Control<'a> {
    /// 0x54: сэмпл `rtp` соответствует времени телефона `phone_ns`.
    Sync {
        rtp: u32,
        phone_ns: u64,
    },
    /// 0x56: пересланный пакет RTP.
    Resent(&'a [u8]),
    Other(u8),
}

pub fn parse_control(p: &[u8]) -> Option<Control<'_>> {
    if p.len() < 4 {
        return None;
    }
    Some(match p[1] & 0x7f {
        0x54 if p.len() >= 20 => Control::Sync {
            rtp: u32::from_be_bytes(p[4..8].try_into().expect("4 байта")),
            phone_ns: stream::clock::audio_ntp_to_ns(u64::from_be_bytes(
                p[8..16].try_into().expect("8 байт"),
            )),
        },
        0x56 => Control::Resent(&p[4..]),
        t => Control::Other(t),
    })
}

/// Просьба переслать `count` пакетов, начиная с `first`.
pub fn resend_request(our_seq: u16, first: u16, count: u16) -> [u8; 8] {
    let [a, b] = our_seq.to_be_bytes();
    let [c, d] = first.to_be_bytes();
    let [e, f] = count.to_be_bytes();
    [0x80, 0x55 | 0x80, a, b, c, d, e, f]
}

/// Что делать с пакетом по его номеру.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqCheck {
    /// Новый пакет. `missing` – пропущенные перед ним: (первый, сколько).
    New {
        missing: Option<(u16, u16)>,
    },
    Duplicate,
    /// Старше окна в 256 пакетов (около 3 с): уже не нужен.
    TooOld,
}

/// Отсеивает повторы и замечает пропуски. Помнит последние 256 номеров.
#[derive(Default)]
pub struct SeqTracker {
    highest: Option<u16>,
    seen: [u64; 4],
}

/// Скачок номера дальше этого – не потеря, а новый отсчёт.
const MAX_GAP: u16 = 64;

impl SeqTracker {
    fn bit(&self, seq: u16) -> bool {
        let i = usize::from(seq & 0xff);
        self.seen[i / 64] & (1 << (i % 64)) != 0
    }

    fn set(&mut self, seq: u16, on: bool) {
        let i = usize::from(seq & 0xff);
        if on {
            self.seen[i / 64] |= 1 << (i % 64);
        } else {
            self.seen[i / 64] &= !(1 << (i % 64));
        }
    }

    pub fn check(&mut self, seq: u16) -> SeqCheck {
        let Some(h) = self.highest else {
            self.highest = Some(seq);
            self.set(seq, true);
            return SeqCheck::New { missing: None };
        };
        let ahead = seq.wrapping_sub(h) as i16;
        if ahead <= 0 {
            if ahead <= -256 {
                return SeqCheck::TooOld;
            }
            if self.bit(seq) {
                return SeqCheck::Duplicate;
            }
            self.set(seq, true);
            return SeqCheck::New { missing: None };
        }
        let ahead = ahead as u16;
        if ahead >= 256 {
            self.seen = [0; 4];
        } else {
            for k in 1..=ahead {
                self.set(h.wrapping_add(k), false);
            }
        }
        self.set(seq, true);
        self.highest = Some(seq);
        let missing = (ahead > 1 && ahead <= MAX_GAP).then(|| (h.wrapping_add(1), ahead - 1));
        SeqCheck::New { missing }
    }
}

/// Счётчики для журнала.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub packets: u64,
    pub duplicates: u64,
    pub no_data: u64,
    pub too_old: u64,
    pub bad: u64,
    pub resend_requested: u64,
    pub resent: u64,
    pub syncs: u64,
}

/// Расшифровка и отсев повторов – без сети, чтобы проверять тестами.
pub struct AudioPipeline {
    cipher: AudioCipher,
    seqs: SeqTracker,
    pub stats: AudioStats,
}

impl AudioPipeline {
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            cipher: AudioCipher::new(key, iv),
            seqs: SeqTracker::default(),
            stats: AudioStats::default(),
        }
    }

    /// Разбирает пакет RTP. Возвращает расшифрованный пакет, если он новый,
    /// и пропуск перед ним, о котором стоит попросить телефон.
    pub fn handle(
        &mut self,
        raw: &[u8],
        arrived: Instant,
        resent: bool,
    ) -> (Option<AudioPacket>, Option<(u16, u16)>) {
        let Some((seq, rtp, payload)) = parse_rtp(raw) else {
            self.stats.bad += 1;
            return (None, None);
        };
        let missing = match self.seqs.check(seq) {
            SeqCheck::Duplicate => {
                self.stats.duplicates += 1;
                return (None, None);
            }
            SeqCheck::TooOld => {
                self.stats.too_old += 1;
                return (None, None);
            }
            SeqCheck::New { missing } => missing,
        };
        // Пересланные пакеты сами пропусков не открывают: спрашивали уже.
        let missing = missing.filter(|_| !resent);
        if payload.is_empty() || payload == NO_DATA_MARKER {
            // Звука нет: отдаём пустой пакет, чтобы это место не сочли потерей.
            self.stats.no_data += 1;
            return (
                Some(AudioPacket {
                    seq,
                    rtp,
                    data: Vec::new(),
                    arrived,
                }),
                missing,
            );
        }
        self.stats.packets += 1;
        self.stats.resent += u64::from(resent);
        let mut data = payload.to_vec();
        self.cipher.decrypt(&mut data);
        (
            Some(AudioPacket {
                seq,
                rtp,
                data,
                arrived,
            }),
            missing,
        )
    }
}

/// Сообщает приёмнику о конце потока при любом выходе, в том числе при отмене задачи.
struct AudioGuard {
    sink: Arc<dyn AudioSink>,
    stream: u64,
}

impl Drop for AudioGuard {
    fn drop(&mut self) {
        self.sink.stream_ended(self.stream);
    }
}

/// Приём звука. При удалении задача останавливается, приёмник узнаёт о конце потока.
pub struct AudioChannel {
    data_port: u16,
    control_port: u16,
    stream: u64,
    sink: Option<Arc<dyn AudioSink>>,
    task: tokio::task::JoinHandle<()>,
}

impl AudioChannel {
    pub fn data_port(&self) -> u16 {
        self.data_port
    }
    pub fn control_port(&self) -> u16 {
        self.control_port
    }
    /// FLUSH от телефона.
    pub fn flush(&self) {
        if let Some(s) = &self.sink {
            s.flush(self.stream);
        }
    }
}

impl Drop for AudioChannel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
pub struct AudioOptions {
    pub format: AudioFormat,
    /// Управляющий порт телефона из SETUP (0 – неизвестен).
    pub remote_control_port: u16,
    pub sink: Option<SharedAudioSink>,
}

const STATS_EVERY: Duration = Duration::from_secs(30);

pub fn start_audio(
    peer: IpAddr,
    data: UdpPort,
    control: UdpPort,
    key: [u8; 16],
    iv: [u8; 16],
    events: broadcast::Sender<MediaEvent>,
    options: AudioOptions,
) -> std::io::Result<AudioChannel> {
    let (data_port, control_port) = (data.port(), control.port());
    let to_tokio = |p: UdpPort| {
        let s = p.into_std();
        s.set_nonblocking(true)?;
        UdpSocket::from_std(s)
    };
    let data = to_tokio(data)?;
    let control = to_tokio(control)?;
    let stream = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
    let sink = options.sink.map(|s| s.0);
    if let Some(s) = &sink {
        s.stream_started(stream, options.format);
    }
    let guard = sink.clone().map(|sink| AudioGuard { sink, stream });
    let remote_control = (options.remote_control_port != 0)
        .then(|| SocketAddr::new(peer, options.remote_control_port));
    let task = tokio::spawn(async move {
        let mut task = AudioTask {
            peer,
            data,
            control,
            remote_control,
            our_seq: 0,
            pipeline: AudioPipeline::new(&key, &iv),
            guard,
            events,
            connected: false,
        };
        let reason = task.run().await;
        tracing::info!("звук: приём остановлен – {reason}");
    });
    Ok(AudioChannel {
        data_port,
        control_port,
        stream,
        sink,
        task,
    })
}

struct AudioTask {
    peer: IpAddr,
    data: UdpSocket,
    control: UdpSocket,
    remote_control: Option<SocketAddr>,
    our_seq: u16,
    pipeline: AudioPipeline,
    guard: Option<AudioGuard>,
    events: broadcast::Sender<MediaEvent>,
    connected: bool,
}

impl Drop for AudioTask {
    fn drop(&mut self) {
        self.report("итог");
    }
}

impl AudioTask {
    async fn run(&mut self) -> String {
        let mut dbuf = vec![0u8; 2048];
        let mut cbuf = vec![0u8; 2048];
        let mut stats = tokio::time::interval(STATS_EVERY);
        stats.tick().await;
        loop {
            tokio::select! {
                r = self.data.recv_from(&mut dbuf) => match r {
                    Ok((n, from)) if same_host(from.ip(), self.peer) => {
                        if !self.connected {
                            self.connected = true;
                            tracing::info!(%from, "звук: пошли пакеты");
                            let _ = self.events.send(MediaEvent::AudioConnected { peer: from });
                        }
                        let raw = dbuf[..n].to_vec();
                        self.rtp(&raw, false).await;
                    }
                    Ok(_) => {}
                    Err(e) if transient(&e) => {}
                    Err(e) => return format!("порт данных: {e}"),
                },
                r = self.control.recv_from(&mut cbuf) => match r {
                    Ok((n, from)) if same_host(from.ip(), self.peer) => {
                        // Как UxPlay: просьбы о пересылке – туда, откуда пришёл первый пакет.
                        if self.remote_control.map(|a| a.port()) != Some(from.port()) {
                            tracing::debug!(%from, "звук: управляющий адрес телефона");
                            self.remote_control = Some(from);
                        }
                        let raw = cbuf[..n].to_vec();
                        self.control_packet(&raw).await;
                    }
                    Ok(_) => {}
                    Err(e) if transient(&e) => {}
                    Err(e) => return format!("управляющий порт: {e}"),
                },
                _ = stats.tick() => self.report("статистика"),
            }
        }
    }

    async fn rtp(&mut self, raw: &[u8], resent: bool) {
        let (packet, missing) = self.pipeline.handle(raw, Instant::now(), resent);
        if let Some((first, count)) = missing {
            self.request_resend(first, count).await;
        }
        if let (Some(p), Some(g)) = (packet, &self.guard) {
            g.sink.packet(g.stream, p);
        }
    }

    async fn control_packet(&mut self, raw: &[u8]) {
        match parse_control(raw) {
            Some(Control::Sync { rtp, phone_ns }) => {
                self.pipeline.stats.syncs += 1;
                if self.pipeline.stats.syncs == 1 {
                    tracing::debug!(rtp, phone_ns, "звук: первая синхронизация");
                }
                if let Some(g) = &self.guard {
                    g.sink.sync(g.stream, rtp, phone_ns);
                }
            }
            Some(Control::Resent(inner)) if inner.len() >= RTP_HEADER_LEN => {
                self.rtp(inner, true).await;
            }
            Some(Control::Resent(_)) => {}
            Some(Control::Other(t)) => tracing::debug!(t, "звук: неизвестный управляющий пакет"),
            None => self.pipeline.stats.bad += 1,
        }
    }

    async fn request_resend(&mut self, first: u16, count: u16) {
        let Some(to) = self.remote_control else {
            return;
        };
        self.pipeline.stats.resend_requested += u64::from(count);
        let req = resend_request(self.our_seq, first, count);
        self.our_seq = self.our_seq.wrapping_add(1);
        tracing::debug!(first, count, "звук: прошу переслать");
        if let Err(e) = self.control.send_to(&req, to).await {
            tracing::debug!("звук: просьба не отправлена – {e}");
        }
    }

    fn report(&self, what: &str) {
        let s = self.pipeline.stats;
        if s == AudioStats::default() {
            return;
        }
        tracing::info!(
            packets = s.packets,
            duplicates = s.duplicates,
            no_data = s.no_data,
            asked_resend = s.resend_requested,
            resent = s.resent,
            too_old = s.too_old,
            syncs = s.syncs,
            "звук: {what}"
        );
    }
}

/// Ошибки UDP, после которых можно читать дальше: на Windows ответ ICMP
/// «порт недоступен» приходит ошибкой следующего чтения.
fn transient(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_tracker_dedups_and_finds_gaps() {
        let mut t = SeqTracker::default();
        let new = |m| SeqCheck::New { missing: m };
        // Как шлёт телефон: каждый пакет трижды.
        for (seq, want) in [
            (10, new(None)),
            (10, SeqCheck::Duplicate),
            (11, new(None)),
            (10, SeqCheck::Duplicate),
            (11, SeqCheck::Duplicate),
            (12, new(None)),
            // 13 и 14 потеряны совсем.
            (15, new(Some((13, 2)))),
            (14, new(None)), // пришёл с опозданием
            (14, SeqCheck::Duplicate),
        ] {
            assert_eq!(t.check(seq), want, "seq {seq}");
        }
        // Переход через 65535.
        let mut t = SeqTracker::default();
        t.check(65534);
        assert_eq!(t.check(65535), new(None));
        assert_eq!(t.check(1), new(Some((0, 1))));
        assert_eq!(t.check(0), new(None));
        assert_eq!(t.check(65535), SeqCheck::Duplicate);
        // Старое и большой скачок.
        let mut t = SeqTracker::default();
        t.check(1000);
        assert_eq!(t.check(700), SeqCheck::TooOld);
        assert_eq!(t.check(5000), new(None));
        assert_eq!(t.check(4999), new(None)); // окно очищено, не повтор
    }

    #[test]
    fn control_packets() {
        let mut sync = vec![0x90, 0xd4, 0x00, 0x04];
        sync.extend_from_slice(&1000u32.to_be_bytes());
        let ntp = (stream::clock::SECONDS_1900_TO_1970 + 77) << 32 | 0x8000_0000;
        sync.extend_from_slice(&ntp.to_be_bytes());
        sync.extend_from_slice(&(1000u32 + 7497).to_be_bytes());
        assert_eq!(
            parse_control(&sync),
            Some(Control::Sync {
                rtp: 1000,
                phone_ns: 77_500_000_000
            })
        );
        let resent = [
            0x80, 0xd6, 0, 1, 0x80, 0x60, 0, 5, 0, 0, 0, 9, 0, 0, 0, 0, 1,
        ];
        assert_eq!(parse_control(&resent), Some(Control::Resent(&resent[4..])));
        assert_eq!(
            resend_request(7, 0x1234, 3),
            [0x80, 0xd5, 0, 7, 0x12, 0x34, 0, 3]
        );
    }

    fn rtp_packet(cipher: &AudioCipher, seq: u16, rtp: u32, plain: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, 0x60];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&rtp.to_be_bytes());
        p.extend_from_slice(&[0; 4]);
        let mut body = plain.to_vec();
        cipher.encrypt(&mut body);
        p.extend_from_slice(&body);
        p
    }

    #[test]
    fn pipeline_decrypts_and_passes_markers_as_silence() {
        let (key, iv) = ([3; 16], [4; 16]);
        let c = AudioCipher::new(&key, &iv);
        let mut pl = AudioPipeline::new(&key, &iv);
        let now = Instant::now();
        let mut marker = rtp_packet(&c, 1, 0, &[]);
        marker.extend_from_slice(&NO_DATA_MARKER);
        let (silence, missing) = pl.handle(&marker, now, false);
        let silence = silence.unwrap();
        assert_eq!((silence.seq, silence.rtp, silence.data.len()), (1, 0, 0));
        assert_eq!(missing, None);
        let frame: Vec<u8> = (0..37).collect();
        let p = rtp_packet(&c, 2, 480, &frame);
        let (got, missing) = pl.handle(&p, now, false);
        assert_eq!(missing, None);
        let got = got.unwrap();
        assert_eq!((got.seq, got.rtp, &got.data[..]), (2, 480, &frame[..]));
        assert_eq!(pl.handle(&p, now, false), (None, None));
        let (got, missing) = pl.handle(&rtp_packet(&c, 5, 1920, &frame), now, false);
        assert!(got.is_some());
        assert_eq!(missing, Some((3, 2)));
        let s = pl.stats;
        assert_eq!((s.packets, s.no_data, s.duplicates), (2, 1, 1));
        assert_eq!(pl.handle(&[0x80], now, false), (None, None));
        assert_eq!(pl.stats.bad, 1);
    }
}
