//! Звук: пакеты от телефона → проигрыватель → звуковая карта.
//!
//! Приёмник ([`Sound`]) получает пакеты из сетевой задачи и складывает их в
//! проигрыватель. Звуковая карта сама просит сэмплы: в её обратном вызове
//! проигрыватель решает, что играть, по общим часам с окном ([`AvClock`]).
//!
//! Вывод открывается, когда телефон начинает звук, и закрывается через
//! несколько секунд тишины: открытый поток звука не даёт Windows уснуть.
//! На Windows – WASAPI (через cpal), на других ОС – «тихий» вывод для проверки.
//! По желанию всё сыгранное пишется в файл WAV.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use audio::{Player, Timing};
use rtsp::{AudioFormat, AudioPacket, AudioSink};
use stream::AvClock;

/// Через сколько секунд без звука закрывать вывод.
const IDLE_CLOSE: Duration = Duration::from_secs(5);
/// Пауза перед повторным открытием после ошибки устройства.
const REOPEN_DELAY: Duration = Duration::from_millis(500);

pub struct Shared {
    player: Mutex<Player>,
    clock: Arc<AvClock>,
    dump: Mutex<Option<mpsc::SyncSender<Vec<f32>>>>,
}

impl Shared {
    /// Заполняет буфер звуковой карты. `ahead` – через сколько прозвучит его начало.
    pub fn render(&self, out: &mut [f32], ahead: Duration) {
        let playback = self.clock.now_ns() + ahead.as_nanos() as i64;
        let timing = Timing {
            video_delay_ns: self.clock.video_delay_ns(),
            user_offset_ns: self.clock.user_offset_ns(),
            output_latency_ns: ahead.as_nanos() as i64,
        };
        self.player
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .render(out, playback, timing);
        if let Some(tx) = self.dump.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            // Диск не успевает – буфер теряется в файле, а не копится в памяти.
            let _ = tx.try_send(out.to_vec());
        }
    }

    fn player(&self) -> std::sync::MutexGuard<'_, Player> {
        self.player.lock().unwrap_or_else(|p| p.into_inner())
    }
}

enum Cmd {
    /// Телефон начал звук.
    Open,
    /// Устройство пропало или сломалось.
    #[cfg_attr(not(windows), allow(dead_code))]
    Failed(String),
}

/// Открытый вывод: закрывается при удалении.
pub trait Output {
    fn describe(&self) -> String;
}

type Opener = Box<dyn Fn(Arc<Shared>, ErrorReporter) -> Result<Box<dyn Output>, String> + Send>;

/// Как сообщить потоку вывода об ошибке устройства.
#[derive(Clone)]
pub struct ErrorReporter(#[cfg_attr(not(windows), allow(dead_code))] Weak<mpsc::Sender<Cmd>>);

#[cfg_attr(not(windows), allow(dead_code))]
impl ErrorReporter {
    pub fn report(&self, what: String) {
        if let Some(tx) = self.0.upgrade() {
            let _ = tx.send(Cmd::Failed(what));
        }
    }
}

/// Приёмник звука для сервера.
pub struct Sound {
    shared: Arc<Shared>,
    cmd: Arc<mpsc::Sender<Cmd>>,
}

impl Sound {
    /// `dump_dir` – куда писать сыгранное в WAV.
    pub fn spawn(clock: Arc<AvClock>, dump_dir: Option<PathBuf>) -> Arc<Self> {
        Self::spawn_with(clock, dump_dir, default_opener())
    }

    fn spawn_with(clock: Arc<AvClock>, dump_dir: Option<PathBuf>, opener: Opener) -> Arc<Self> {
        let shared = Arc::new(Shared {
            player: Mutex::new(Player::new(48_000, 2)),
            clock,
            dump: Mutex::new(None),
        });
        let (tx, rx) = mpsc::channel();
        // Устройство и поток вывода не должны сами удерживать канал открытым.
        let tx = Arc::new(tx);
        let errors = ErrorReporter(Arc::downgrade(&tx));
        let s = shared.clone();
        std::thread::Builder::new()
            .name("audio-output".into())
            .spawn(move || output_thread(s, rx, errors, opener, dump_dir))
            .expect("поток вывода звука");
        Arc::new(Self { shared, cmd: tx })
    }
}

impl AudioSink for Sound {
    fn stream_started(&self, stream: u64, format: AudioFormat) {
        tracing::info!(stream, "звук: {} начат", format.name());
        self.shared.player().start(stream);
        self.shared.clock.set_audio_active(true);
        let _ = self.cmd.send(Cmd::Open);
    }
    fn packet(&self, stream: u64, p: AudioPacket) {
        let arrived = self.shared.clock.local_ns(p.arrived);
        self.shared.player().packet(stream, p.rtp, p.data, arrived);
    }
    fn sync(&self, stream: u64, rtp: u32, phone_ns: u64) {
        self.shared.player().sync(stream, rtp, phone_ns);
    }
    fn flush(&self, stream: u64) {
        self.shared.player().flush(stream);
    }
    fn stream_ended(&self, stream: u64) {
        let mut p = self.shared.player();
        let current = p.stream_id() == Some(stream);
        if p.active() {
            p.report();
        }
        p.end(stream);
        drop(p);
        if current {
            self.shared.clock.set_audio_active(false);
        }
        tracing::info!(stream, "звук: закончен");
    }
    fn volume(&self, db: f32) {
        self.shared.player().set_volume(db);
    }
}

fn output_thread(
    shared: Arc<Shared>,
    rx: mpsc::Receiver<Cmd>,
    errors: ErrorReporter,
    opener: Opener,
    dump_dir: Option<PathBuf>,
) {
    let mut out: Option<Box<dyn Output>> = None;
    let mut idle_since: Option<Instant> = None;
    let open = |out: &mut Option<Box<dyn Output>>| {
        if out.is_some() {
            return;
        }
        match opener(shared.clone(), errors.clone()) {
            Ok(o) => {
                tracing::info!("звук: вывод открыт – {}", o.describe());
                let p = shared.player();
                if let Some(dir) = &dump_dir {
                    *shared.dump.lock().unwrap_or_else(|p| p.into_inner()) =
                        start_wav(dir, p.out_rate(), p.out_channels());
                }
                *out = Some(o);
            }
            Err(e) => tracing::error!("звук: вывод не открыт – {e}"),
        }
    };
    let close = |out: &mut Option<Box<dyn Output>>| {
        if out.take().is_some() {
            *shared.dump.lock().unwrap_or_else(|p| p.into_inner()) = None;
            tracing::info!("звук: вывод закрыт");
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Cmd::Open) => open(&mut out),
            Ok(Cmd::Failed(e)) => {
                tracing::warn!("звук: устройство – {e}; открываю заново");
                close(&mut out);
                std::thread::sleep(REOPEN_DELAY);
                // Ошибки от того же сломанного потока уже не важны.
                while rx.try_recv().is_ok() {}
                if shared.player().active() {
                    open(&mut out);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if out.is_none() || shared.player().active() {
                    idle_since = None;
                } else if idle_since.get_or_insert_with(Instant::now).elapsed() >= IDLE_CLOSE {
                    close(&mut out);
                    idle_since = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Файл WAV (16 бит) в отдельном потоке; закрывается, когда закрыт канал.
fn start_wav(
    dir: &std::path::Path,
    rate: u32,
    channels: usize,
) -> Option<mpsc::SyncSender<Vec<f32>>> {
    use std::io::{Seek, SeekFrom, Write};
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::error!(dir = %dir.display(), "звук: папка для WAV не создана – {e}");
        return None;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("audio-{secs}.wav"));
    let file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(path = %path.display(), "звук: WAV не создан – {e}");
            return None;
        }
    };
    tracing::info!(path = %path.display(), "звук: пишу сыгранное в WAV");
    // Около 5 с звука при буферах карты по 10 мс.
    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(512);
    std::thread::spawn(move || {
        let mut w = std::io::BufWriter::new(file);
        let header = |data_len: u32| {
            let ch = channels as u16;
            let mut h = Vec::with_capacity(44);
            h.extend_from_slice(b"RIFF");
            h.extend_from_slice(&(36 + data_len).to_le_bytes());
            h.extend_from_slice(b"WAVEfmt ");
            h.extend_from_slice(&16u32.to_le_bytes());
            h.extend_from_slice(&1u16.to_le_bytes());
            h.extend_from_slice(&ch.to_le_bytes());
            h.extend_from_slice(&rate.to_le_bytes());
            h.extend_from_slice(&(rate * u32::from(ch) * 2).to_le_bytes());
            h.extend_from_slice(&(ch * 2).to_le_bytes());
            h.extend_from_slice(&16u16.to_le_bytes());
            h.extend_from_slice(b"data");
            h.extend_from_slice(&data_len.to_le_bytes());
            h
        };
        let mut len = 0u32;
        let ok = w.write_all(&header(0)).is_ok();
        if ok {
            for buf in rx {
                let bytes: Vec<u8> = buf
                    .iter()
                    .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
                    .collect();
                if w.write_all(&bytes).is_err() {
                    break;
                }
                len = len.saturating_add(bytes.len() as u32);
            }
        }
        let fin = w.flush().and_then(|_| {
            let mut f = w.into_inner().map_err(|e| e.into_error())?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&header(len))
        });
        if let Err(e) = fin {
            tracing::warn!(path = %path.display(), "звук: WAV не дописан – {e}");
        }
    });
    Some(tx)
}

#[cfg(windows)]
fn default_opener() -> Opener {
    Box::new(wasapi::open)
}

#[cfg(not(windows))]
fn default_opener() -> Opener {
    Box::new(null::open)
}

/// WASAPI (Windows): устройство вывода по умолчанию в общем режиме.
#[cfg(windows)]
mod wasapi {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    struct Wasapi {
        _stream: cpal::Stream,
        name: String,
        rate: u32,
        channels: u16,
    }

    impl Output for Wasapi {
        fn describe(&self) -> String {
            format!(
                "«{}», {} Гц, каналов: {}",
                self.name, self.rate, self.channels
            )
        }
    }

    pub fn open(shared: Arc<Shared>, errors: ErrorReporter) -> Result<Box<dyn Output>, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or("нет устройства вывода звука")?;
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "?".into());
        let supported = device
            .default_output_config()
            .map_err(|e| format!("формат устройства: {e}"))?;
        let config = supported.config();
        let (rate, channels) = (config.sample_rate, config.channels);
        shared.player().set_output(rate, usize::from(channels));
        // Недоборы карты (провал звука) считаем и пишем не чаще раза в 10 с.
        let mut xruns = 0u64;
        let mut xrun_logged: Option<std::time::Instant> = None;
        let on_error = move |e: cpal::Error| {
            if e.kind() == cpal::ErrorKind::DeviceChanged {
                // Поток сам перешёл на новое устройство по умолчанию.
                tracing::info!("звук: устройство по умолчанию сменилось");
            } else if e.kind() == cpal::ErrorKind::Xrun {
                xruns += 1;
                if xrun_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                    xrun_logged = Some(std::time::Instant::now());
                    tracing::warn!(total = xruns, "звук: карта не дождалась сэмплов");
                }
            } else {
                errors.report(e.to_string());
            }
        };
        // Первые вызовы ещё без заполненного буфера: задержку пишем через ~1 с.
        let mut calls = 0u32;
        let mut log_latency = move |ahead: Duration| {
            calls = calls.saturating_add(1);
            if calls == 100 {
                tracing::info!(
                    latency_ms = ahead.as_millis() as u64,
                    "звук: задержка звуковой карты"
                );
            }
        };
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_output_stream::<f32, _, _>(
                config,
                move |out, info| {
                    let t = info.timestamp();
                    let ahead = t.playback.duration_since(t.callback);
                    log_latency(ahead);
                    shared.render(out, ahead);
                },
                on_error,
                None,
            ),
            cpal::SampleFormat::I16 => {
                let mut buf = Vec::new();
                device.build_output_stream::<i16, _, _>(
                    config,
                    move |out, info| {
                        let t = info.timestamp();
                        let ahead = t.playback.duration_since(t.callback);
                        log_latency(ahead);
                        buf.resize(out.len(), 0f32);
                        shared.render(&mut buf, ahead);
                        for (o, s) in out.iter_mut().zip(&buf) {
                            *o = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                        }
                    },
                    on_error,
                    None,
                )
            }
            other => return Err(format!("формат сэмплов {other:?} не поддерживается")),
        }
        .map_err(|e| format!("поток вывода: {e}"))?;
        stream.play().map_err(|e| format!("запуск вывода: {e}"))?;
        Ok(Box::new(Wasapi {
            _stream: stream,
            name,
            rate,
            channels,
        }))
    }
}

/// Без звуковой карты: те же вызовы раз в 10 мс по часам компьютера.
/// Для проверки вне Windows (с `--dump-audio` слышно, что получилось).
#[cfg(any(not(windows), test))]
mod null {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Null {
        stop: Arc<AtomicBool>,
    }

    impl Output for Null {
        fn describe(&self) -> String {
            "без звуковой карты (проверочный вывод), 48000 Гц".into()
        }
    }

    impl Drop for Null {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn open(shared: Arc<Shared>, _errors: ErrorReporter) -> Result<Box<dyn Output>, String> {
        const RATE: u32 = 48_000;
        const CHUNK: usize = 480;
        shared.player().set_output(RATE, 2);
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::Builder::new()
            .name("audio-null".into())
            .spawn(move || {
                let start = Instant::now();
                let mut buf = vec![0f32; CHUNK * 2];
                let mut done = 0u64;
                while !s.load(Ordering::Relaxed) {
                    let due = start + Duration::from_nanos(done * 1_000_000_000 / u64::from(RATE));
                    if let Some(wait) = due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    shared.render(&mut buf, Duration::from_millis(20));
                    done += CHUNK as u64;
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(Null { stop }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_thread_exits_when_owner_is_dropped() {
        // Замыкание живёт ровно столько же, сколько поток вывода.
        let (tx, rx) = mpsc::channel::<()>();
        let sound = Sound::spawn_with(
            Arc::new(AvClock::new()),
            None,
            Box::new(move |shared, errors| {
                let _keep = &tx;
                null::open(shared, errors)
            }),
        );
        drop(sound);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    /// Вывод открывается с началом звука и закрывается после тишины; WAV пишется.
    #[test]
    fn output_lifecycle_and_wav() {
        let dir = std::env::temp_dir().join(format!("repeatmyscreen-sound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clock = Arc::new(AvClock::new());
        let sound = Sound::spawn_with(clock, Some(dir.clone()), Box::new(null::open));
        sound.stream_started(
            7,
            AudioFormat {
                codec: 8,
                frames_per_packet: 480,
            },
        );
        sound.volume(-6.0);
        std::thread::sleep(Duration::from_millis(300));
        sound.stream_ended(7);
        // Вывод закрывается через IDLE_CLOSE, тогда же дописывается WAV.
        let mut wav = None;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(100));
            let files: Vec<_> = std::fs::read_dir(&dir)
                .map(|d| d.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            if let Some(f) = files.first() {
                let bytes = std::fs::read(f).unwrap();
                if bytes.len() > 44 && u32::from_le_bytes(bytes[40..44].try_into().unwrap()) > 0 {
                    wav = Some(bytes);
                    break;
                }
            }
        }
        let wav = wav.expect("WAV не дописан");
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 48_000);
        let data = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(data, wav.len() - 44);
        // Пакетов не было – тишина, но время шло: ~0,3 с и больше.
        assert!(data >= 48_000 * 4 / 5, "{data}");
        assert!(wav[44..].iter().all(|&b| b == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
