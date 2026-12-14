//! Связка сервера, декодера и окна. Кадры от телефона уходят в отдельный поток
//! декодера; готовые кадры кладутся в [`FrameSlot`], окну приходит событие.
//!
//! Между декодером и окном – поток показа: пока играет звук, он отдаёт кадры в
//! срок по меткам телефона ([`AvClock::video_ready`]), иначе сразу. События окну
//! идут через него же, чтобы не обогнать кадры.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rtsp::{AccessUnit, VideoSink};
use stream::{AvClock, SpsInfo};

use crate::frame::{Frame, FrameSlot};

/// Декодер H.264 (на Windows – Media Foundation).
pub trait Decoder: Send {
    /// Декодирует кадр Annex B. Готовых кадров может быть 0 (декодер копит) или больше.
    fn decode(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String>;
    /// Как декодирует: «аппаратно (D3D11)» или «программно».
    fn describe(&self) -> String;
}

/// Создаёт декодер под формат потока.
pub type DecoderFactory = Box<dyn FnMut(&SpsInfo) -> Result<Box<dyn Decoder>, String> + Send>;

/// События для окна.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEvent {
    StreamStarted {
        stream: u64,
        title: String,
    },
    /// В [`FrameSlot`] появился кадр.
    FrameReady,
    StreamEnded {
        stream: u64,
    },
    /// Показать окно поверх остальных (меню в трее, второй запуск).
    ShowWindow,
    /// Показать окно и открыть настройки.
    ShowSettings,
    /// Код для телефона на главном экране (`None` – убрать); `raise` – телефон
    /// только что его попросил, окно надо вынести вперёд.
    Pin {
        code: Option<String>,
        raise: bool,
    },
    /// Сервер остановлен – закрыть программу.
    Shutdown,
}

enum Msg {
    Start(u64, String),
    Unit(u64, AccessUnit, Instant),
    End(u64),
}

/// Реализация [`VideoSink`]: только пересылает в поток декодера, не блокирует.
pub struct VideoBridge {
    tx: mpsc::Sender<Msg>,
}

impl VideoSink for VideoBridge {
    fn stream_started(&self, stream: u64, title: &str) {
        let _ = self.tx.send(Msg::Start(stream, title.to_owned()));
    }
    fn access_unit(&self, stream: u64, au: AccessUnit) {
        let _ = self.tx.send(Msg::Unit(stream, au, Instant::now()));
    }
    fn stream_ended(&self, stream: u64) {
        let _ = self.tx.send(Msg::End(stream));
    }
}

/// Если кадр ждал декодера дольше – декодер не успевает, задержка растёт.
const LATE: Duration = Duration::from_millis(250);
const STATS_EVERY: Duration = Duration::from_secs(5);
/// После стольких ошибок подряд декодер пересоздаётся на следующем ключевом кадре.
const MAX_ERRORS: u32 = 30;

impl VideoBridge {
    /// Запускает поток декодера. `notify` будит окно; `clock` – общие часы со
    /// звуком: по ним кадры отдаются окну в срок.
    pub fn spawn(
        mut factory: DecoderFactory,
        slot: FrameSlot,
        notify: impl Fn(UiEvent) + Send + 'static,
        clock: Option<Arc<AvClock>>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (out_tx, out_rx) = mpsc::channel::<Out>();
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        std::thread::Builder::new()
            .name("video-pacer".into())
            .spawn(move || pacer(out_rx, slot, notify, c))
            .expect("поток показа");
        std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || {
                let mut state = DecoderThread {
                    current: None,
                    decoder: None,
                    format: None,
                    errors: 0,
                    stats: Stats::new(),
                    out: out_tx,
                    clock,
                    counters,
                };
                for msg in rx {
                    state.handle(msg, &mut factory);
                }
            })
            .expect("поток декодера");
        Arc::new(Self { tx })
    }
}

/// Что поток декодера передаёт потоку показа.
enum Out {
    Event(UiEvent),
    /// Кадр и когда его отдать окну (`None` – сразу).
    Frame(Frame, Option<Instant>),
}

/// Счётчики потока показа (читает поток декодера для журнала).
#[derive(Default)]
struct Counters {
    to_window: AtomicU64,
    replaced: AtomicU64,
}

/// Поток показа: ждёт срока кадра, кладёт его в слот и будит окно.
fn pacer(rx: mpsc::Receiver<Out>, slot: FrameSlot, notify: impl Fn(UiEvent), c: Arc<Counters>) {
    let mut current = 0;
    for out in rx {
        match out {
            Out::Event(e) => {
                if let UiEvent::StreamStarted { stream, .. } = &e {
                    current = *stream;
                }
                notify(e);
            }
            Out::Frame(frame, due) => {
                if let Some(wait) = due.and_then(|d| d.checked_duration_since(Instant::now())) {
                    std::thread::sleep(wait);
                }
                if slot.put_for(current, frame) {
                    c.to_window.fetch_add(1, Ordering::Relaxed);
                    notify(UiEvent::FrameReady);
                } else {
                    c.replaced.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

struct Stats {
    since: Instant,
    decoded: u64,
    late: u64,
    max_wait: Duration,
    /// Удержание кадров до срока: сколько придержано, сумма и максимум.
    held: u64,
    hold_total: Duration,
    hold_max: Duration,
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            decoded: 0,
            late: 0,
            max_wait: Duration::ZERO,
            held: 0,
            hold_total: Duration::ZERO,
            hold_max: Duration::ZERO,
        }
    }
}

struct DecoderThread {
    current: Option<u64>,
    decoder: Option<Box<dyn Decoder>>,
    format: Option<SpsInfo>,
    errors: u32,
    stats: Stats,
    out: mpsc::Sender<Out>,
    clock: Option<Arc<AvClock>>,
    counters: Arc<Counters>,
}

impl DecoderThread {
    fn notify(&self, e: UiEvent) {
        let _ = self.out.send(Out::Event(e));
    }

    fn handle(&mut self, msg: Msg, factory: &mut DecoderFactory) {
        match msg {
            Msg::Start(stream, title) => {
                self.reset();
                self.stats = Stats::new();
                self.current = Some(stream);
                self.notify(UiEvent::StreamStarted { stream, title });
            }
            Msg::End(stream) => {
                if self.current == Some(stream) {
                    self.report();
                    self.reset();
                    self.current = None;
                    self.notify(UiEvent::StreamEnded { stream });
                }
            }
            Msg::Unit(stream, au, received) => {
                if self.current != Some(stream) {
                    return;
                }
                let wait = received.elapsed();
                self.stats.max_wait = self.stats.max_wait.max(wait);
                if wait > LATE {
                    self.stats.late += 1;
                }
                self.decode(au, factory);
                if self.stats.since.elapsed() >= STATS_EVERY {
                    self.report();
                }
            }
        }
    }

    /// Пишет в журнал, сколько кадров декодировано и показано с прошлого раза.
    fn report(&mut self) {
        let s = &self.stats;
        let to_window = self.counters.to_window.swap(0, Ordering::Relaxed);
        let skipped = self.counters.replaced.swap(0, Ordering::Relaxed);
        if s.decoded > 0 || s.late > 0 {
            let hold_ms = (s.held > 0).then(|| {
                format!(
                    "{:.0}/{:.0}",
                    s.hold_total.as_secs_f64() * 1e3 / s.held as f64,
                    s.hold_max.as_secs_f64() * 1e3
                )
            });
            tracing::info!(
                secs = format!("{:.1}", s.since.elapsed().as_secs_f64()),
                decoded = s.decoded,
                to_window,
                skipped,
                late = s.late,
                max_wait_ms = s.max_wait.as_millis() as u64,
                held = s.held,
                hold_ms,
                "декодер: статистика"
            );
            if s.late > 0 {
                tracing::warn!("декодер не успевает за телефоном – задержка растёт");
            }
        }
        self.stats = Stats::new();
    }

    fn reset(&mut self) {
        self.decoder = None;
        self.format = None;
        self.errors = 0;
    }

    fn decode(&mut self, au: AccessUnit, factory: &mut DecoderFactory) {
        if let Some(f) = au.new_format {
            // Новый размер (поворот) – новый декодер: так надёжнее, чем
            // перестраивать старый на лету.
            let resized = self.format.map(|o| (o.width, o.height)) != Some((f.width, f.height));
            if self.decoder.is_none() || resized {
                self.decoder = None;
                match factory(&f) {
                    Ok(d) => {
                        tracing::info!("декодер: {} для {f}", d.describe());
                        self.decoder = Some(d);
                    }
                    Err(e) => tracing::error!("декодер не создан: {e}"),
                }
            }
            self.format = Some(f);
            self.errors = 0;
        }
        // Без декодера ждём следующего ключевого кадра с параметрами.
        let Some(decoder) = self.decoder.as_mut() else {
            return;
        };
        match decoder.decode(&au) {
            Ok(frames) => {
                self.errors = 0;
                for mut frame in frames {
                    if let Some(f) = self.format {
                        // Видимый размер и цвет – из SPS, а не из выравненного буфера.
                        frame.width = frame.width.min(f.width);
                        frame.height = frame.height.min(f.height);
                        frame.color = f.color;
                    }
                    if frame.ntp_timestamp == 0 {
                        // Декодер не сохранил метку: кадр, скорее всего, из этого же блока.
                        frame.ntp_timestamp = au.ntp_timestamp;
                    }
                    if let Err(e) = frame.validate() {
                        tracing::warn!("декодер: кадр отброшен – {e}");
                        continue;
                    }
                    self.stats.decoded += 1;
                    let now = Instant::now();
                    let due = match &self.clock {
                        Some(c) if frame.ntp_timestamp != 0 => {
                            c.video_ready(stream::clock::video_ts_to_ns(frame.ntp_timestamp), now)
                        }
                        _ => None,
                    };
                    if let Some(d) = due {
                        let hold = d - now;
                        self.stats.held += 1;
                        self.stats.hold_total += hold;
                        self.stats.hold_max = self.stats.hold_max.max(hold);
                    }
                    let _ = self.out.send(Out::Frame(frame, due));
                }
            }
            Err(e) => {
                self.errors += 1;
                if self.errors <= 3 {
                    tracing::warn!("декодер: ошибка – {e}");
                }
                if self.errors >= MAX_ERRORS {
                    tracing::error!(
                        "декодер: {MAX_ERRORS} ошибок подряд, жду следующего ключевого кадра (поверните телефон)"
                    );
                    self.decoder = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Декодер-заглушка: каждый кадр превращает в кадр нужного размера.
    struct Fake {
        w: u32,
        h: u32,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Decoder for Fake {
        fn decode(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String> {
            if au.data == b"bad" {
                return Err("испорчен".into());
            }
            // Как Media Foundation: буфер выровнен до 16 строк.
            Ok(vec![Frame::solid(
                self.w,
                self.h.next_multiple_of(16),
                16,
                128,
                128,
            )])
        }
        fn describe(&self) -> String {
            format!("заглушка {}×{}", self.w, self.h)
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push(format!("drop {}x{}", self.w, self.h));
        }
    }

    fn sps(w: u32, h: u32) -> SpsInfo {
        let mut s =
            stream::h264::parse_sps(&[0x67, 0x64, 0x00, 0x0a, 0xac, 0xb2, 0x08, 0xf6, 0x02, 0x20])
                .unwrap_or_else(|_| panic!("SPS"));
        s.width = w;
        s.height = h;
        s
    }

    fn au(data: &[u8], format: Option<SpsInfo>) -> AccessUnit {
        AccessUnit {
            data: data.to_vec(),
            keyframe: format.is_some(),
            ntp_timestamp: 0,
            new_format: format,
        }
    }

    #[test]
    fn reconnect_wakes_window_even_if_previous_frame_is_pending() {
        let (tx, rx) = mpsc::channel();
        for stream in 1..=2 {
            tx.send(Out::Event(UiEvent::StreamStarted {
                stream,
                title: String::new(),
            }))
            .unwrap();
            tx.send(Out::Frame(Frame::solid(2, 2, stream as u8, 0, 0), None))
                .unwrap();
            tx.send(Out::Event(UiEvent::StreamEnded { stream }))
                .unwrap();
        }
        drop(tx);
        let slot = FrameSlot::default();
        let count = std::cell::Cell::new(0);
        pacer(
            rx,
            slot.clone(),
            |e| {
                if e == UiEvent::FrameReady {
                    count.set(count.get() + 1);
                }
            },
            Arc::default(),
        );
        // Окно ещё обрабатывает события первого сеанса.
        assert_eq!(count.get(), 2);
        assert!(slot.take_for(1).is_none());
        assert_eq!(slot.take_for(2).unwrap().data[0], 2);
    }

    #[test]
    fn decodes_and_recreates_on_rotation() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let slot = FrameSlot::default();
        let l = log.clone();
        let bridge = VideoBridge::spawn(
            Box::new(move |f| {
                l.lock()
                    .unwrap()
                    .push(format!("new {}x{}", f.width, f.height));
                Ok(Box::new(Fake {
                    w: f.width,
                    h: f.height,
                    log: l.clone(),
                }) as Box<dyn Decoder>)
            }),
            slot.clone(),
            {
                let events = events.clone();
                move |e| events.lock().unwrap().push(e)
            },
            None,
        );
        bridge.stream_started(7, "Тест");
        bridge.access_unit(7, au(b"p-frame before key", None)); // пропускается
        bridge.access_unit(7, au(b"idr", Some(sps(500, 1080))));
        bridge.access_unit(7, au(b"p", None));
        bridge.access_unit(99, au(b"p", None)); // чужой поток
        bridge.access_unit(7, au(b"idr", Some(sps(500, 1080)))); // тот же размер
        bridge.access_unit(7, au(b"idr", Some(sps(1920, 888)))); // поворот
        bridge.stream_ended(7);
        drop(bridge);
        for _ in 0..100 {
            if events
                .lock()
                .unwrap()
                .contains(&UiEvent::StreamEnded { stream: 7 })
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *log.lock().unwrap(),
            [
                "new 500x1080",
                "drop 500x1080",
                "new 1920x888",
                "drop 1920x888"
            ]
        );
        let ev = events.lock().unwrap().clone();
        assert_eq!(
            ev.first(),
            Some(&UiEvent::StreamStarted {
                stream: 7,
                title: "Тест".into()
            })
        );
        assert_eq!(ev.last(), Some(&UiEvent::StreamEnded { stream: 7 }));
        // Окно не забирало кадры: событие о кадре одно, остальные заменили друг друга.
        assert_eq!(ev.iter().filter(|e| **e == UiEvent::FrameReady).count(), 1);
        let last = slot.take().unwrap();
        // Видимый размер – по SPS, хотя буфер выровнен до 896 строк.
        assert_eq!((last.width, last.height), (1920, 888));
    }
}
