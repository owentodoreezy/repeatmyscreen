//! Связка сервера, декодера и окна. Кадры от телефона уходят в отдельный поток
//! декодера; готовые кадры кладутся в [`FrameSlot`], окну приходит событие.
//!
//! Между декодером и окном – поток показа: пока играет звук, он отдаёт кадры в
//! срок по меткам телефона ([`AvClock::video_ready`]), иначе сразу. События окну
//! идут через него же, чтобы не обогнать кадры.
//!
//! Обе очереди ограничены. Сжатые кадры не выбрасываются по одному: следующие
//! P-кадры ссылаются на предыдущие (у iPhone все P-кадры опорные), а ключевые
//! кадры телефон шлёт только в начале и при повороте. Поэтому, если декодер
//! отстал больше чем на [`SKIP_AFTER`], очередь перескакивает к последнему
//! ключевому кадру в ней; если ключевого нет и отставание дошло до
//! [`FREEZE_AFTER`] (или очередь упёрлась в предел размера) – очередь
//! очищается, и до следующего ключевого кадра картинка стоит. Готовые кадры
//! независимы: при переполнении выбрасываются самые старые.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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

/// Отставание декодера, после которого очередь перескакивает к ключевому кадру.
/// Больше, чем создание декодера при повороте (на Windows – до ~0,2 с).
pub(crate) const SKIP_AFTER: Duration = Duration::from_millis(500);
/// Отставание, после которого очередь без ключевого кадра очищается целиком.
pub(crate) const FREEZE_AFTER: Duration = Duration::from_secs(2);
/// Пределы очереди сжатых кадров (защита памяти от быстрого или чужого «телефона»).
const MAX_UNITS: usize = 240;
const MAX_UNIT_BYTES: usize = 64 << 20;
/// Пределы очереди готовых кадров: 30 кадров – полсекунды при 60 к/с (удержание
/// под звук обычно намного меньше), байты – около 30 кадров 2532×1170.
const MAX_DECODED: usize = 30;
const MAX_DECODED_BYTES: usize = 160 << 20;

/// Очередь между потоками: под замком состояние, `Condvar` будит получателя.
struct Queue<S> {
    state: Mutex<S>,
    ready: Condvar,
}

impl<S: Default> Queue<S> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(S::default()),
            ready: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, S> {
        // Паника в потоке под замком не должна валить остальные потоки.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut S)) {
        f(&mut self.lock());
        self.ready.notify_one();
    }

    /// Ждёт, пока `take` что-то вернёт или очередь закроют.
    fn wait<T>(
        &self,
        mut take: impl FnMut(&mut S) -> Option<T>,
        closed: impl Fn(&S) -> bool,
    ) -> Option<T> {
        let mut s = self.lock();
        loop {
            if let Some(x) = take(&mut s) {
                return Some(x);
            }
            if closed(&s) {
                return None;
            }
            s = self.ready.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Кадр, с которого можно начать декодирование.
fn restart_point(au: &AccessUnit) -> bool {
    au.keyframe || au.new_format.is_some()
}

/// Сжатые кадры от сети к декодеру.
#[derive(Default)]
struct Units {
    msgs: VecDeque<Msg>,
    units: usize,
    bytes: usize,
    /// Поток, в котором очередь очищена: до точки входа кадры выбрасываются.
    waiting: Option<u64>,
    /// Выброшено кадров (для журнала).
    skipped: u64,
    /// Сколько раз очередь очищалась целиком.
    frozen: u64,
    /// Наибольший размер очереди в байтах.
    peak_bytes: usize,
    closed: bool,
}

impl Units {
    fn push(&mut self, msg: Msg, now: Instant) {
        match &msg {
            Msg::Unit(stream, au, _) => {
                if self.waiting == Some(*stream) {
                    if !restart_point(au) {
                        self.skipped += 1;
                        return;
                    }
                    self.waiting = None;
                }
                self.units += 1;
                self.bytes += au.data.len();
                let stream = *stream;
                self.msgs.push_back(msg);
                self.limit(stream, now);
                self.peak_bytes = self.peak_bytes.max(self.bytes);
            }
            Msg::Start(stream, _) | Msg::End(stream) => {
                if self.waiting == Some(*stream) {
                    self.waiting = None;
                }
                self.msgs.push_back(msg);
            }
        }
    }

    fn pop(&mut self) -> Option<Msg> {
        let m = self.msgs.pop_front()?;
        if let Msg::Unit(_, au, _) = &m {
            self.units -= 1;
            self.bytes -= au.data.len();
        }
        Some(m)
    }

    /// Как давно ждёт самый старый кадр.
    fn lag(&self, now: Instant) -> Duration {
        self.msgs
            .iter()
            .find_map(|m| match m {
                Msg::Unit(_, _, at) => Some(now.saturating_duration_since(*at)),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn full(&self) -> bool {
        self.units > MAX_UNITS || self.bytes > MAX_UNIT_BYTES
    }

    fn limit(&mut self, stream: u64, now: Instant) {
        if !self.full() && self.lag(now) <= SKIP_AFTER {
            return;
        }
        // Куда перескочить: последний кадр с новым форматом (его SPS/PPS нужны и
        // всем следующим), иначе последний ключевой.
        let ours = |m: &Msg| matches!(m, Msg::Unit(s, _, _) if *s == stream);
        let pos = |f: &dyn Fn(&AccessUnit) -> bool| {
            self.msgs
                .iter()
                .rposition(|m| matches!(m, Msg::Unit(s, au, _) if *s == stream && f(au)))
        };
        let target = pos(&|au| au.new_format.is_some()).or_else(|| pos(&|au| au.keyframe));
        if let Some(t) = target {
            self.drop_where(|i, m| i < t && ours(m));
        }
        if self.full() || self.lag(now) > FREEZE_AFTER {
            self.drop_where(|_, m| ours(m));
            self.waiting = Some(stream);
            self.frozen += 1;
        }
    }

    fn drop_where(&mut self, f: impl Fn(usize, &Msg) -> bool) {
        let mut i = 0;
        self.msgs.retain(|m| {
            let gone = f(i, m);
            i += 1;
            if gone {
                if let Msg::Unit(_, au, _) = m {
                    self.units -= 1;
                    self.bytes -= au.data.len();
                    self.skipped += 1;
                }
            }
            !gone
        });
    }
}

/// Готовые кадры и события от декодера к потоку показа.
#[derive(Default)]
struct Decoded {
    outs: VecDeque<Out>,
    frames: usize,
    bytes: usize,
    dropped: u64,
    closed: bool,
}

impl Decoded {
    fn push(&mut self, out: Out) {
        if let Out::Frame(f, _) = &out {
            self.frames += 1;
            self.bytes += f.data.len();
        }
        self.outs.push_back(out);
        while self.frames > MAX_DECODED || (self.frames > 1 && self.bytes > MAX_DECODED_BYTES) {
            let Some(i) = self.outs.iter().position(|o| matches!(o, Out::Frame(..))) else {
                break;
            };
            if let Some(Out::Frame(f, _)) = self.outs.remove(i) {
                self.frames -= 1;
                self.bytes -= f.data.len();
                self.dropped += 1;
            }
        }
    }

    fn pop(&mut self) -> Option<Out> {
        let o = self.outs.pop_front()?;
        if let Out::Frame(f, _) = &o {
            self.frames -= 1;
            self.bytes -= f.data.len();
        }
        Some(o)
    }
}

/// Отметка этапа пути кадра для замеров (`frame-timing`): «stage имя метка нс».
#[cfg(feature = "frame-timing")]
fn stage(name: &str, ts: u64) {
    if ts == 0 {
        return;
    }
    if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        eprintln!("stage {name} {ts} {}", t.as_nanos());
    }
}

#[cfg(not(feature = "frame-timing"))]
#[inline(always)]
fn stage(_: &str, _: u64) {}

/// Реализация [`VideoSink`]: только кладёт в очередь декодера, не блокирует.
pub struct VideoBridge {
    units: Arc<Queue<Units>>,
}

impl VideoBridge {
    fn send(&self, msg: Msg) {
        self.units.update(|q| q.push(msg, Instant::now()));
    }
}

impl Drop for VideoBridge {
    fn drop(&mut self) {
        self.units.update(|q| q.closed = true);
    }
}

impl VideoSink for VideoBridge {
    fn stream_started(&self, stream: u64, title: &str) {
        self.send(Msg::Start(stream, title.to_owned()));
    }
    fn access_unit(&self, stream: u64, au: AccessUnit) {
        stage("recv", au.ntp_timestamp);
        self.send(Msg::Unit(stream, au, Instant::now()));
    }
    fn stream_ended(&self, stream: u64) {
        self.send(Msg::End(stream));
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
        let units = Queue::<Units>::new();
        let decoded = Queue::<Decoded>::new();
        let counters = Arc::new(Counters::default());
        let c = counters.clone();
        let d = decoded.clone();
        std::thread::Builder::new()
            .name("video-pacer".into())
            .spawn(move || pacer(&d, slot, notify, c))
            .expect("поток показа");
        let rx = units.clone();
        std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || {
                let mut state = DecoderThread {
                    current: None,
                    decoder: None,
                    format: None,
                    errors: 0,
                    stats: Stats::new(),
                    out: decoded,
                    units: rx.clone(),
                    clock,
                    counters,
                };
                while let Some(msg) = rx.wait(Units::pop, |q| q.closed) {
                    state.handle(msg, &mut factory);
                }
            })
            .expect("поток декодера");
        Arc::new(Self { units })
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
fn pacer(rx: &Queue<Decoded>, slot: FrameSlot, notify: impl Fn(UiEvent), c: Arc<Counters>) {
    let mut current = 0;
    while let Some(out) = rx.wait(Decoded::pop, |q| q.closed) {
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
                let ts = frame.ntp_timestamp;
                let shown = slot.put_for(current, frame);
                stage("put", ts);
                if shown {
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
    out: Arc<Queue<Decoded>>,
    /// Своя очередь – только для счётчиков в журнале.
    units: Arc<Queue<Units>>,
    clock: Option<Arc<AvClock>>,
    counters: Arc<Counters>,
}

impl Drop for DecoderThread {
    fn drop(&mut self) {
        self.out.update(|q| q.closed = true);
    }
}

impl DecoderThread {
    fn notify(&self, e: UiEvent) {
        self.out.update(|q| q.push(Out::Event(e)));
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
        let (net_skipped, frozen) = {
            let mut q = self.units.lock();
            (
                std::mem::take(&mut q.skipped),
                std::mem::take(&mut q.frozen),
            )
        };
        let decoded_dropped = std::mem::take(&mut self.out.lock().dropped);
        if s.decoded > 0 || s.late > 0 || net_skipped > 0 {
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
                net_skipped,
                decoded_dropped,
                "декодер: статистика"
            );
            if s.late > 0 {
                tracing::warn!("декодер не успевает за телефоном – задержка растёт");
            }
            if frozen > 0 {
                tracing::warn!(
                    "декодер отстал на {} с: кадры выброшены до ключевого, картинка обновится после поворота телефона",
                    FREEZE_AFTER.as_secs()
                );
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
                let started = Instant::now();
                match factory(&f) {
                    Ok(d) => {
                        tracing::info!(
                            ms = started.elapsed().as_millis() as u64,
                            "декодер: {} для {f}",
                            d.describe()
                        );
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
        stage("dec_in", au.ntp_timestamp);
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
                    stage("dec_out", frame.ntp_timestamp);
                    self.out.update(|q| q.push(Out::Frame(frame, due)));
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
        let rx = Queue::<Decoded>::new();
        rx.update(|q| {
            for stream in 1..=2 {
                q.push(Out::Event(UiEvent::StreamStarted {
                    stream,
                    title: String::new(),
                }));
                q.push(Out::Frame(Frame::solid(2, 2, stream as u8, 0, 0), None));
                q.push(Out::Event(UiEvent::StreamEnded { stream }));
            }
            q.closed = true;
        });
        let slot = FrameSlot::default();
        let count = std::cell::Cell::new(0);
        pacer(
            &rx,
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

    /// Медленный декодер: на кадр уходит `cost`; записывает, сколько кадр ждал.
    struct Slow {
        cost: Duration,
        sent: Arc<Mutex<Vec<Instant>>>,
        lags: Arc<Mutex<Vec<(u64, Duration)>>>,
    }

    impl Decoder for Slow {
        fn decode(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String> {
            let sent = self.sent.lock().unwrap()[au.ntp_timestamp as usize];
            self.lags
                .lock()
                .unwrap()
                .push((au.ntp_timestamp, sent.elapsed()));
            std::thread::sleep(self.cost);
            Ok(vec![Frame::solid(64, 48, 16, 128, 128)])
        }
        fn describe(&self) -> String {
            "медленная заглушка".into()
        }
    }

    /// Запас на опоздания потоков под нагрузкой (параллельные тесты).
    const SLACK: Duration = Duration::from_millis(400);

    struct Overload {
        lags: Vec<(u64, Duration)>,
        peak_bytes: usize,
        decoded: usize,
    }

    /// «Телефон» шлёт кадр раз в 5 мс (200 к/с), декодер тратит на кадр 15 мс –
    /// втрое медленнее. Ключевой кадр – раз в `key_every` кадров (0 – только первый).
    fn overload(frames: u64, key_every: u64, extra_key_at: Option<u64>) -> Overload {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let lags = Arc::new(Mutex::new(Vec::new()));
        let (s2, l2) = (sent.clone(), lags.clone());
        let bridge = VideoBridge::spawn(
            Box::new(move |_| {
                Ok(Box::new(Slow {
                    cost: Duration::from_millis(15),
                    sent: s2.clone(),
                    lags: l2.clone(),
                }) as Box<dyn Decoder>)
            }),
            FrameSlot::default(),
            |_| {},
            None,
        );
        bridge.stream_started(1, "");
        let start = Instant::now();
        for i in 0..frames {
            let key = i == 0 || (key_every > 0 && i % key_every == 0) || extra_key_at == Some(i);
            let mut unit = au(&vec![0u8; 50_000], key.then(|| sps(64, 48)));
            unit.ntp_timestamp = i;
            sent.lock().unwrap().push(Instant::now());
            bridge.access_unit(1, unit);
            if let Some(w) =
                (start + Duration::from_millis(5 * (i + 1))).checked_duration_since(Instant::now())
            {
                std::thread::sleep(w);
            }
        }
        let peak_bytes = bridge.units.lock().peak_bytes;
        bridge.stream_ended(1);
        drop(bridge);
        std::thread::sleep(FREEZE_AFTER / 4);
        let lags = lags.lock().unwrap().clone();
        let decoded = lags.len();
        Overload {
            lags,
            peak_bytes,
            decoded,
        }
    }

    #[test]
    fn slow_decoder_skips_to_keyframes_instead_of_lagging() {
        // 600 кадров за 3 с; без пределов к концу кадр ждал бы ~6 с.
        let r = overload(600, 30, None);
        let worst = r.lags.iter().map(|l| l.1).max().unwrap();
        let tail = r.lags.iter().filter(|l| l.0 >= 400).map(|l| l.1).max();
        assert!(worst < SKIP_AFTER + SLACK, "{worst:?}");
        assert!(tail.unwrap() < SKIP_AFTER + SLACK);
        // В очереди не больше ~0,5 с кадров по 50 КБ.
        assert!(r.peak_bytes <= 110 * 50_000, "{}", r.peak_bytes);
        // Декодер работал всё время: примерно 3 с / 15 мс кадров.
        assert!(r.decoded > 120, "{}", r.decoded);
    }

    #[test]
    fn without_keyframes_queue_is_cleared_and_waits_for_next_one() {
        // Как iPhone: ключевой кадр только в начале и при «повороте» (кадр 500).
        let r = overload(600, 0, Some(500));
        let worst = r.lags.iter().map(|l| l.1).max().unwrap();
        assert!(
            worst < FREEZE_AFTER + Duration::from_millis(150),
            "{worst:?}"
        );
        assert!(r.peak_bytes <= 420 * 50_000, "{}", r.peak_bytes);
        // Очередь была очищена: кадры между очисткой и «поворотом» не декодировались,
        // а ключевой кадр «поворота» пошёл в декодер почти сразу.
        let after: Vec<_> = r.lags.iter().filter(|l| l.0 >= 500).collect();
        assert_eq!(after.first().map(|l| l.0), Some(500));
        assert!(after[0].1 < SLACK, "{:?}", after[0].1);
        assert!(r.decoded < 500, "{}", r.decoded);
    }

    #[test]
    fn skip_keeps_new_format_with_its_parameters() {
        let mut q = Units::default();
        let t0 = Instant::now();
        let unit = |fmt: bool, key: bool| {
            let mut a = au(b"x", fmt.then(|| sps(64, 48)));
            a.keyframe = key;
            a
        };
        q.push(Msg::Start(1, String::new()), t0);
        q.push(Msg::Unit(1, unit(false, false), t0), t0);
        q.push(Msg::Unit(1, unit(true, true), t0), t0); // поворот: SPS/PPS + IDR
        q.push(Msg::Unit(1, unit(false, false), t0), t0);
        q.push(Msg::Unit(1, unit(false, true), t0), t0); // IDR без параметров
        let late = t0 + SKIP_AFTER + Duration::from_millis(1);
        q.push(Msg::Unit(1, unit(false, false), late), late);
        let kinds: Vec<_> = std::iter::from_fn(|| q.pop())
            .map(|m| match m {
                Msg::Start(..) => "start",
                Msg::Unit(_, a, _) if a.new_format.is_some() => "format",
                Msg::Unit(_, a, _) if a.keyframe => "key",
                Msg::Unit(..) => "p",
                Msg::End(_) => "end",
            })
            .collect();
        // Перескок к кадру с форматом, а не к более позднему IDR без SPS/PPS.
        assert_eq!(kinds, ["start", "format", "p", "key", "p"]);
        assert_eq!((q.units, q.bytes), (0, 0));
    }

    #[test]
    fn decoded_queue_drops_oldest_frames() {
        let mut q = Decoded::default();
        q.push(Out::Event(UiEvent::FrameReady));
        for i in 0..MAX_DECODED + 5 {
            q.push(Out::Frame(Frame::solid(2, 2, i as u8, 0, 0), None));
        }
        assert_eq!(q.frames, MAX_DECODED);
        assert_eq!(q.dropped, 5);
        assert!(matches!(q.pop(), Some(Out::Event(_))));
        let Some(Out::Frame(f, _)) = q.pop() else {
            panic!("кадр")
        };
        assert_eq!(f.data[0], 5);
    }
}
