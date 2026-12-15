//! Проигрыватель: кадры AAC-ELD с метками RTP → сэмплы для звуковой карты.
//!
//! Время. Сэмпл с меткой `s` записан телефоном в момент `phone(s)` (по пакетам
//! синхронизации). Играть его надо в местный момент `phone(s) + D`, где `D` –
//! задержка показа картинки (её меряет окно, см. `stream::AvClock`), чтобы звук
//! совпал с изображением. Если видео нет, `D` – время доставки пакетов плюс запас.
//!
//! Звуковая карта при каждом вызове говорит, когда прозвучит первый сэмпл буфера.
//! Отсюда – какой сэмпл телефона нужен в этот момент. Расхождение с тем, что
//! играем на самом деле, убирается чуть изменённым шагом передискретизации (до
//! ±0,5 %, на слух незаметно), а большое (> 80 мс дольше 0,3 с) – прыжком с
//! плавным затуханием и нарастанием по 5 мс, чтобы не было щелчка.
//!
//! Задержка картинки `D` дрожит (меняется частота кадров, нагрузка), а каждое её
//! резкое изменение – это сдвиг звука. Поэтому звук идёт за ней не сразу: мелкие
//! колебания (до 15 мс) не трогают его вовсе, а более заметные он догоняет
//! плавно, по 3 мс в секунду. Скачок больше 80 мс принимается сразу.
//!
//! Кадры декодируются, только когда их пора играть: всё, что успело прийти, –
//! в дело; не пришедший вовремя кадр заменяется затуханием ([`FrameDecoder::conceal`]).

use std::collections::{BTreeMap, VecDeque};

use crate::eld::{AudioConfig, EldDecoder, FRAME_LEN};
use crate::resample::{Kernel, HALF_TAPS, TAPS};

/// Частота звука телефона и меток RTP.
pub const SOURCE_RATE: u32 = 44_100;
const NS: i64 = 1_000_000_000;
const FRAME: u64 = FRAME_LEN as u64;
#[cfg(test)]
const FRAME_NS: i64 = FRAME_LEN as i64 * NS / SOURCE_RATE as i64;

/// Запас сверх долгого прихода пакета, задержки звуковой карты и длины её буфера:
/// неровности вызовов и декодирование.
const ARRIVAL_MARGIN_NS: i64 = 15_000_000;
/// Отставание звука от картинки меньше этого не заметно – не предупреждаем.
const NOTICEABLE_LAG_MS: f64 = 20.0;
/// «Долгий приход» – 95-й процентиль за 30 с: редкие задержки Wi-Fi (затык на
/// полсекунды) не должны отодвигать звук от картинки – опоздавшие кадры плавно
/// заменятся; а если сеть стала медленнее надолго, это видно через 1–2 с.
const ARRIVAL_WINDOW_NS: i64 = 30 * NS;
const ARRIVAL_PERCENTILE: usize = 95;
/// Без видео спешить некуда: запас на случай плохого Wi-Fi.
const AUDIO_ONLY_EXTRA_NS: i64 = 120_000_000;
/// Расхождение больше, если держится дольше `JUMP_AFTER_SECS`, – прыжок; меньше –
/// плавная подстройка. Совсем большое – прыжок сразу.
const JUMP_NS: f64 = 80_000_000.0;
const JUMP_AFTER_SECS: f64 = 0.3;
const JUMP_NOW_NS: f64 = 250_000_000.0;
/// Подстройка: 1 мс расхождения → 0,02 % скорости, плюс накопленная поправка
/// на уход часов звуковой карты (она убирает постоянный остаток); всего не больше 0,5 %.
const KP_PER_SEC: f64 = 0.2;
const KI_PER_SEC2: f64 = 0.02;
const MAX_ADJUST: f64 = 0.005;
/// Уход часов карты набирается только при малом расхождении (большое – не уход,
/// а смена условий) и не больше 0,1 %.
const DRIFT_LEARN_NS: f64 = 10_000_000.0;
const MAX_DRIFT: f64 = 0.001;
/// Колебания задержки картинки меньше этого звук не трогают.
const VIDEO_DEADBAND_NS: f64 = 15_000_000.0;
/// Как быстро звук догоняет изменившуюся задержку картинки (нс за секунду).
const VIDEO_SLEW_NS_PER_SEC: f64 = 3_000_000.0;
/// Скачок задержки картинки больше этого – новые условия (путь картинки надолго
/// сменился, см. `stream::clock`): принимаем сразу, звук перескочит один раз.
const VIDEO_SNAP_NS: f64 = 80_000_000.0;
/// Первые секунды звука картинка тоже устанавливается (её начинают придерживать
/// под звук): пока идём за ней сразу, без сглаживания.
const SETTLE_SECS: f64 = 3.0;
const FADE_SECS: f64 = 0.005;
/// Кадров вперёд больше этого не храним (защита от мусора).
const MAX_AHEAD: u64 = 10 * SOURCE_RATE as u64;
/// Кадров декодируем заранее перед местом прыжка: перекрытие окон ELD – 3 кадра.
const PREROLL_FRAMES: u64 = 3;
const REPORT_EVERY_SECS: u64 = 30;
/// Сколько уже сыгранных кадров держать: если звук надо сдвинуть назад, их играют снова.
const HISTORY: u64 = 2 * SOURCE_RATE as u64;
/// Больше кадров не храним никогда: история, запас вперёд и немного сверху. Без
/// этого, пока звуковая карта не играет, кадры копились бы без конца.
const MAX_FRAMES: u64 = (HISTORY + MAX_AHEAD) / FRAME + 4;
/// Времён прихода за окно не больше этого (обычно ~2 800 за 30 с): поток пакетов
/// сверх нормы не раздувает историю и сортировку.
const MAX_ARRIVALS: usize = 8192;

/// Декодер кадров. Выдаёт `FRAME_LEN` стереосэмплов (2 канала вперемешку).
pub trait FrameDecoder: Send {
    fn decode(&mut self, frame: &[u8], out: &mut [f32]) -> bool;
    fn conceal(&mut self, out: &mut [f32]);
}

/// AAC-ELD как у iPhone (44100 Гц, стерео, 480 сэмплов).
pub struct Eld {
    dec: EldDecoder,
    mono: Vec<f32>,
}

impl Eld {
    pub fn iphone() -> Self {
        let cfg = AudioConfig::parse(&AudioConfig::IPHONE).expect("конфигурация iPhone");
        Self {
            dec: EldDecoder::new(cfg),
            mono: vec![0.0; FRAME_LEN],
        }
    }

    fn widen(&mut self, out: &mut [f32]) {
        for (i, s) in self.mono.iter().enumerate() {
            out[2 * i] = *s;
            out[2 * i + 1] = *s;
        }
    }
}

impl FrameDecoder for Eld {
    fn decode(&mut self, frame: &[u8], out: &mut [f32]) -> bool {
        if self.dec.config().channels == 1 {
            let mut m = std::mem::take(&mut self.mono);
            let ok = self.dec.decode(frame, &mut m).is_ok();
            self.mono = m;
            self.widen(out);
            ok
        } else {
            self.dec.decode(frame, out).is_ok()
        }
    }
    fn conceal(&mut self, out: &mut [f32]) {
        if self.dec.config().channels == 1 {
            let mut m = std::mem::take(&mut self.mono);
            self.dec.conceal(&mut m);
            self.mono = m;
            self.widen(out);
        } else {
            self.dec.conceal(out);
        }
    }
}

pub type DecoderFactory = Box<dyn Fn() -> Box<dyn FrameDecoder> + Send>;

/// Задержка картинки на этот вызов (из `AvClock`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    /// Местное время показа кадра минус его время на телефоне; `None` – видео нет.
    pub video_delay_ns: Option<i64>,
    /// Поправка пользователя: плюс – звук позже.
    pub user_offset_ns: i64,
    /// Задержка звуковой карты: от вызова до звучания первого сэмпла буфера.
    pub output_latency_ns: i64,
}

/// Счётчики для журнала.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PlayerStats {
    pub decoded: u64,
    /// Кадры, не пришедшие к сроку (заменены затуханием).
    pub missing: u64,
    pub bad: u64,
    /// Пришли, когда их место уже проиграно.
    pub late: u64,
    /// Телефон сообщил, что звука нет (пакеты «нет данных»): тишина, не потеря.
    pub silent: u64,
    pub jumps: u64,
    /// Последнее сглаженное расхождение, мс: плюс – звук опережает нужное.
    pub error_ms: f64,
    /// С какой задержкой играем, мс (от времени телефона).
    pub delay_ms: f64,
    /// Задержка показа видео, мс, если оно есть.
    pub video_delay_ms: Option<f64>,
    /// Долгий приход пакета (95-й процентиль), мс.
    pub arrival_ms: f64,
    /// Насколько сейчас изменена скорость, доли процента.
    pub adjust_percent: f64,
    /// Задержка звуковой карты (от вызова до звучания), мс.
    pub output_ms: f64,
    /// Размах задержки показа видео с прошлого отчёта, мс.
    pub video_swing_ms: Option<f64>,
    video_min_ms: f64,
    video_max_ms: f64,
}

/// Сколько идут пакеты: местное время прихода минус время записи на телефоне.
/// Включает разницу часов, поэтому имеет смысл только в сравнении.
#[derive(Default)]
struct Arrivals {
    recent: VecDeque<(i64, i64)>,
    since_update: u32,
    percentile: Option<i64>,
}

impl Arrivals {
    fn add(&mut self, at: i64, delay: i64) {
        self.recent.push_back((at, delay));
        while self.recent.len() > MAX_ARRIVALS
            || self
                .recent
                .front()
                .is_some_and(|&(t, _)| t < at - ARRIVAL_WINDOW_NS)
        {
            self.recent.pop_front();
        }
        self.since_update += 1;
        if self.percentile.is_none() || self.since_update >= 25 {
            self.since_update = 0;
            let mut v: Vec<i64> = self.recent.iter().map(|&(_, d)| d).collect();
            let i = (v.len() - 1) * ARRIVAL_PERCENTILE / 100;
            self.percentile = Some(*v.select_nth_unstable(i).1);
        }
    }
}

#[derive(Clone, Copy)]
struct SyncPoint {
    rtp: u64,
    phone_ns: i64,
    /// Из пакета синхронизации, а не прикидка по первому пакету.
    real: bool,
}

struct Stream {
    id: u64,
    decoder: Box<dyn FrameDecoder>,
    frames: BTreeMap<u64, Vec<u8>>,
    last_ext: Option<u64>,
    phase: Option<u64>,
    sync: Option<SyncPoint>,
    arrivals: Arrivals,
    pos: Option<f64>,
    pcm: VecDeque<f32>,
    pcm_start: u64,
    next_decode: u64,
    /// С какого места отсутствие кадра – потеря, а не начало потока или разгон декодера.
    count_from: u64,
    err_ema: f64,
    /// Накопленная поправка скорости (уход часов карты).
    drift: f64,
    fade: f64,
    jump: Option<f64>,
    /// Сколько секунд расхождение уже больше `JUMP_NS`.
    over_secs: f64,
    /// Задержка картинки, за которой идёт звук (сглаженная), нс.
    video_target: Option<f64>,
    /// Догоняем изменившуюся задержку картинки.
    slewing: bool,
    /// Как быстро сейчас растёт задержка звука (с за с) из-за догона картинки.
    pace: f64,
    /// Сколько секунд уже играем.
    played_secs: f64,
    ending: bool,
    audio_lags_video: bool,
    user_offset_ms: f64,
}

impl Stream {
    fn new(id: u64, decoder: Box<dyn FrameDecoder>) -> Self {
        Self {
            id,
            decoder,
            frames: BTreeMap::new(),
            last_ext: None,
            phase: None,
            sync: None,
            arrivals: Arrivals::default(),
            pos: None,
            pcm: VecDeque::new(),
            pcm_start: 0,
            next_decode: 0,
            count_from: u64::MAX,
            err_ema: 0.0,
            drift: 0.0,
            fade: 0.0,
            jump: None,
            over_secs: 0.0,
            video_target: None,
            slewing: false,
            pace: 0.0,
            played_secs: 0.0,
            ending: false,
            audio_lags_video: false,
            user_offset_ms: 0.0,
        }
    }

    /// Метка RTP (32 бита, по кругу) → сплошной номер. Начало сдвинуто на 2³²,
    /// чтобы номера не уходили в минус.
    fn extend(&mut self, rtp: u32) -> u64 {
        let ext = match self.last_ext {
            None => u64::from(rtp) + (1 << 32),
            Some(last) => {
                let delta = rtp.wrapping_sub(last as u32) as i32;
                last.wrapping_add_signed(i64::from(delta))
            }
        };
        self.last_ext = Some(ext);
        ext
    }

    fn phone_ns(&self, s: f64) -> Option<f64> {
        let p = self.sync?;
        Some(p.phone_ns as f64 + (s - p.rtp as f64) * NS as f64 / f64::from(SOURCE_RATE))
    }

    fn boundary(&self, x: u64) -> u64 {
        let phase = self.phase.unwrap_or(0);
        x - (x + FRAME - phase % FRAME) % FRAME
    }

    /// Задержка картинки, за которой идёт звук: `v` – свежая, `dt` – секунд с прошлого раза.
    fn follow_video(&mut self, v: f64, dt: f64) -> f64 {
        self.pace = 0.0;
        let target = match self.video_target {
            // Пока не играем – подстраиваться незачем: сразу как надо.
            Some(t)
                if self.pos.is_some()
                    && self.played_secs >= SETTLE_SECS
                    && (v - t).abs() <= VIDEO_SNAP_NS =>
            {
                let diff = v - t;
                if diff.abs() > VIDEO_DEADBAND_NS {
                    self.slewing = true;
                }
                let step = VIDEO_SLEW_NS_PER_SEC * dt;
                if !self.slewing {
                    t
                } else if diff.abs() <= step {
                    self.slewing = false;
                    v
                } else {
                    self.pace = (VIDEO_SLEW_NS_PER_SEC / NS as f64).copysign(diff);
                    t + step.copysign(diff)
                }
            }
            _ => {
                self.slewing = false;
                v
            }
        };
        self.video_target = Some(target);
        target
    }

    /// Начать декодирование заново с места `pos`.
    fn restart_at(&mut self, pos: f64, factory: &DecoderFactory) {
        let first = (pos.floor() as u64).saturating_sub(HALF_TAPS as u64);
        let start = self.boundary(first).saturating_sub(PREROLL_FRAMES * FRAME);
        self.decoder = factory();
        self.pcm.clear();
        self.pcm_start = start;
        self.next_decode = start;
        self.count_from = start + PREROLL_FRAMES * FRAME;
        self.pos = Some(pos);
    }

    /// Декодирует, пока в `pcm` нет сэмпла `idx`.
    fn fill_to(&mut self, idx: u64, stats: &mut PlayerStats) {
        let mut buf = [0f32; 2 * FRAME_LEN];
        while self.next_decode <= idx {
            match self.frames.get(&self.next_decode) {
                Some(data) if data.is_empty() => {
                    self.decoder.conceal(&mut buf);
                    stats.silent += 1;
                }
                Some(data) => {
                    if self.decoder.decode(data, &mut buf) {
                        stats.decoded += 1;
                    } else {
                        stats.bad += 1;
                    }
                }
                None => {
                    self.decoder.conceal(&mut buf);
                    // До первого кадра и после конца – не потери, а тишина.
                    let has_earlier = self.frames.range(..self.next_decode).next().is_some();
                    let has_later = self.frames.range(self.next_decode..).next().is_some();
                    if has_earlier && has_later && self.next_decode >= self.count_from {
                        stats.missing += 1;
                    }
                }
            }
            self.pcm.extend(buf);
            self.next_decode += FRAME;
        }
        self.forget_before(self.next_decode.saturating_sub(HISTORY));
    }

    /// Кладёт кадр; сверх [`MAX_FRAMES`] выбрасываются самые старые.
    fn store(&mut self, ext: u64, data: Vec<u8>) {
        self.frames.entry(ext).or_insert(data);
        while self.frames.len() as u64 > MAX_FRAMES {
            self.frames.pop_first();
        }
    }

    fn forget_before(&mut self, ext: u64) {
        while let Some((&k, _)) = self.frames.first_key_value() {
            if k >= ext {
                break;
            }
            self.frames.pop_first();
        }
    }

    fn trim(&mut self) {
        if let Some(pos) = self.pos {
            let keep_from = (pos.floor() as u64).saturating_sub(HALF_TAPS as u64);
            if keep_from > self.pcm_start {
                let n = ((keep_from - self.pcm_start) as usize).min(self.pcm.len() / 2);
                self.pcm.drain(..2 * n);
                self.pcm_start += n as u64;
            }
        }
    }
}

pub struct Player {
    out_rate: u32,
    out_channels: usize,
    kernel: Kernel,
    factory: DecoderFactory,
    stream: Option<Stream>,
    gain: f32,
    target_gain: f32,
    stats: PlayerStats,
    rendered: u64,
}

impl Player {
    /// Проигрыватель AAC-ELD для звуковой карты с частотой `out_rate` и `out_channels` каналами.
    pub fn new(out_rate: u32, out_channels: usize) -> Self {
        Self::with_decoder(out_rate, out_channels, Box::new(|| Box::new(Eld::iphone())))
    }

    pub fn with_decoder(out_rate: u32, out_channels: usize, factory: DecoderFactory) -> Self {
        Self {
            out_rate,
            out_channels: out_channels.max(1),
            kernel: Kernel::new(SOURCE_RATE, out_rate),
            factory,
            stream: None,
            gain: 1.0,
            target_gain: 1.0,
            stats: PlayerStats::default(),
            rendered: 0,
        }
    }

    /// Звуковая карта сменилась (или открылась): другая частота или число каналов.
    pub fn set_output(&mut self, out_rate: u32, out_channels: usize) {
        if (out_rate, out_channels.max(1)) != (self.out_rate, self.out_channels) {
            self.out_rate = out_rate;
            self.out_channels = out_channels.max(1);
            self.kernel = Kernel::new(SOURCE_RATE, out_rate);
        }
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn out_channels(&self) -> usize {
        self.out_channels
    }

    /// Играет ли что-то (или собирается).
    pub fn active(&self) -> bool {
        self.stream.is_some()
    }

    /// Какой поток играет.
    pub fn stream_id(&self) -> Option<u64> {
        self.stream.as_ref().map(|s| s.id)
    }

    pub fn stats(&self) -> PlayerStats {
        self.stats
    }

    pub fn start(&mut self, id: u64) {
        self.stream = Some(Stream::new(id, (self.factory)()));
        self.stats = PlayerStats::default();
        self.rendered = 0;
    }

    /// Конец потока: доигрывать нечего, но обрывать – щелчок. Затухание за 5 мс.
    pub fn end(&mut self, id: u64) {
        if let Some(s) = self.stream.as_mut().filter(|s| s.id == id) {
            if s.pos.is_some() && s.fade > 0.0 {
                s.ending = true;
            } else {
                self.stream = None;
            }
        }
    }

    pub fn flush(&mut self, id: u64) {
        if let Some(s) = self.stream.as_mut().filter(|s| s.id == id) {
            s.frames.clear();
            s.jump = None;
            if s.pos.is_some() && s.fade > 0.0 {
                // Плавно выйти и начать заново, когда придут новые кадры.
                s.jump = Some(f64::NAN);
            } else {
                s.pos = None;
            }
        }
    }

    /// Громкость телефона в дБ (−144 – без звука).
    pub fn set_volume(&mut self, db: f32) {
        self.target_gain = if db <= -100.0 {
            0.0
        } else {
            10f32.powf(db.min(0.0) / 20.0)
        };
    }

    /// Пакет пришёл в местный момент `arrived_ns`. Пустой `data` – телефон сообщил,
    /// что на этом месте звука нет.
    pub fn packet(&mut self, id: u64, rtp: u32, data: Vec<u8>, arrived_ns: i64) {
        let Some(s) = self.stream.as_mut().filter(|s| s.id == id) else {
            return;
        };
        let ext = s.extend(rtp);
        if s.phase.is_none() {
            s.phase = Some(ext % FRAME);
        }
        if s.sync.is_none() {
            // Синхронизации ещё не было: считаем, что телефон «сейчас» на этом сэмпле.
            s.sync = Some(SyncPoint {
                rtp: ext,
                phone_ns: arrived_ns,
                real: false,
            });
        }
        if data.is_empty() {
            // Тишина: на время прихода не смотрим, опоздавшую не считаем.
            if s.pos.is_none() && s.arrivals.percentile.is_none() {
                // До первого звука render ещё не знает задержку и не чистит историю.
                s.forget_before(ext.saturating_sub(HISTORY));
            }
            if ext >= s.next_decode || s.pos.is_none() {
                s.store(ext, data);
            }
            return;
        }
        if let Some(phone) = s.phone_ns(ext as f64) {
            s.arrivals.add(arrived_ns, arrived_ns - phone as i64);
        }
        if ext < s.next_decode && s.pos.is_some() {
            self.stats.late += 1;
            return;
        }
        if let Some(pos) = s.pos {
            if ext as f64 > pos + MAX_AHEAD as f64 {
                return;
            }
        }
        s.store(ext, data);
    }

    pub fn sync(&mut self, id: u64, rtp: u32, phone_ns: u64) {
        let Some(s) = self.stream.as_mut().filter(|s| s.id == id) else {
            return;
        };
        let ext = s.extend(rtp);
        let was_real = s.sync.is_some_and(|p| p.real);
        s.sync = Some(SyncPoint {
            rtp: ext,
            phone_ns: phone_ns as i64,
            real: true,
        });
        if !was_real {
            // Прикидка по первому пакету была в других часах: всё заново.
            s.arrivals = Arrivals::default();
        }
    }

    /// С какой задержкой играть: под картинку, но не раньше, чем приходят пакеты.
    /// Кадр нужен к вызову звуковой карты, который его играет: это на её задержку
    /// и длину буфера раньше, чем он прозвучит.
    fn delay_ns(&mut self, timing: Timing, chunk_ns: i64) -> Option<i64> {
        let s = self.stream.as_mut()?;
        let arrival = s.arrivals.percentile?;
        let floor = arrival + timing.output_latency_ns.max(0) + chunk_ns + ARRIVAL_MARGIN_NS;
        let real = s.sync.is_some_and(|p| p.real);
        let video = timing.video_delay_ns.filter(|_| real);
        let video = video.map(|v| s.follow_video(v as f64, chunk_ns as f64 / NS as f64) as i64);
        if video.is_none() {
            s.video_target = None;
            s.pace = 0.0;
        }
        let d = match video {
            Some(v) => {
                let want = v + timing.user_offset_ns;
                s.audio_lags_video = want < floor;
                if want < floor {
                    s.pace = 0.0;
                }
                s.user_offset_ms = timing.user_offset_ns as f64 / 1e6;
                want.max(floor)
            }
            None => floor + AUDIO_ONLY_EXTRA_NS + timing.user_offset_ns.max(0),
        };
        let st = &mut self.stats;
        st.arrival_ms = arrival as f64 / 1e6;
        st.video_delay_ms = timing.video_delay_ns.map(|v| v as f64 / 1e6);
        st.delay_ms = d as f64 / 1e6;
        st.output_ms = timing.output_latency_ns as f64 / 1e6;
        if let Some(v) = timing.video_delay_ns.map(|v| v as f64 / 1e6) {
            if st.video_swing_ms.is_none() {
                (st.video_min_ms, st.video_max_ms) = (v, v);
            }
            st.video_min_ms = st.video_min_ms.min(v);
            st.video_max_ms = st.video_max_ms.max(v);
            st.video_swing_ms = Some(st.video_max_ms - st.video_min_ms);
        }
        Some(d)
    }

    /// Заполняет `out` (каналы вперемешку). `playback_ns` – местное время, когда
    /// прозвучит первый сэмпл `out`.
    pub fn render(&mut self, out: &mut [f32], playback_ns: i64, timing: Timing) {
        out.fill(0.0);
        let frames = out.len() / self.out_channels;
        self.rendered += frames as u64;
        let chunk_ns = frames as i64 * NS / i64::from(self.out_rate);
        let delay = self.delay_ns(timing, chunk_ns);
        let Some(s) = self.stream.as_mut() else {
            return;
        };
        let (Some(delay), Some(sync)) = (delay, s.sync) else {
            return;
        };
        let rate = f64::from(SOURCE_RATE);
        let want =
            sync.rtp as f64 + (playback_ns - delay - sync.phone_ns) as f64 * rate / NS as f64;
        let nominal = rate / f64::from(self.out_rate);
        let fade_step = 1.0 / (FADE_SECS * f64::from(self.out_rate));

        match s.pos {
            None => {
                // Ждём кадров: начинаем, когда есть хоть один не раньше нужного места.
                let ready = s
                    .frames
                    .range((want.max(0.0) as u64).saturating_sub(FRAME)..)
                    .next()
                    .is_some();
                if !ready {
                    s.forget_before((want.max(0.0) as u64).saturating_sub(HISTORY));
                    return;
                }
                s.restart_at(want, &self.factory);
                s.err_ema = 0.0;
                s.over_secs = 0.0;
                s.fade = 0.0;
            }
            Some(pos) if s.jump.is_none() && !s.ending => {
                let err = (pos - want) / rate * NS as f64;
                s.err_ema += (err - s.err_ema) * 0.2;
                let dt = frames as f64 / f64::from(self.out_rate);
                if s.err_ema.abs() < DRIFT_LEARN_NS {
                    s.drift = (s.drift + KI_PER_SEC2 * s.err_ema / NS as f64 * dt)
                        .clamp(-MAX_DRIFT, MAX_DRIFT);
                }
                s.over_secs = if s.err_ema.abs() > JUMP_NS {
                    s.over_secs + dt
                } else {
                    0.0
                };
                if s.over_secs >= JUMP_AFTER_SECS || s.err_ema.abs() > JUMP_NOW_NS {
                    s.jump = Some(want - pos);
                    s.over_secs = 0.0;
                    self.stats.jumps += 1;
                }
            }
            Some(_) => {}
        }
        // Пока звук догоняет картинку, нужное место само идёт медленнее или быстрее:
        // учитываем это сразу, а не ждём, пока набежит расхождение.
        if s.pos.is_some() {
            s.played_secs += frames as f64 / f64::from(self.out_rate);
        }
        let adjust =
            (-KP_PER_SEC * s.err_ema / NS as f64 - s.drift - s.pace).clamp(-MAX_ADJUST, MAX_ADJUST);
        let step = nominal * (1.0 + adjust);
        self.stats.error_ms = s.err_ema / 1e6;
        self.stats.adjust_percent = adjust * 100.0;

        let oc = self.out_channels;
        let mut lr = [0f32; 2];
        for frame in out.chunks_exact_mut(oc) {
            // Затухание перед прыжком, концом или сбросом; нарастание после.
            if s.jump.is_some() || s.ending {
                s.fade -= fade_step;
                if s.fade <= 0.0 {
                    s.fade = 0.0;
                    if s.ending {
                        self.stream = None;
                        return;
                    }
                    let delta = s.jump.take().expect("прыжок");
                    if delta.is_nan() {
                        // FLUSH: ждём новых кадров.
                        s.pos = None;
                        s.pcm.clear();
                        return;
                    }
                    let to = s.pos.expect("играем") + delta;
                    s.restart_at(to, &self.factory);
                    s.err_ema = 0.0;
                }
            } else if s.fade < 1.0 {
                s.fade = (s.fade + fade_step).min(1.0);
            }
            let pos = s.pos.expect("играем");
            let i = pos.floor() as u64;
            s.fill_to(i + HALF_TAPS as u64, &mut self.stats);
            let from = (i + 1 - HALF_TAPS as u64 - s.pcm_start) as usize * 2;
            // Обычно все отсчёты соседние. Собирать окно нужно только на стыке
            // двух частей кольцевого буфера, когда фильтр пересекает его конец.
            let mut scratch = [0.0; 2 * TAPS];
            let window = stereo_window(&s.pcm, from, &mut scratch);
            self.kernel.interpolate(window, 2, pos - i as f64, &mut lr);
            self.gain += (self.target_gain - self.gain) * 0.002;
            let g = self.gain * s.fade as f32;
            match oc {
                1 => frame[0] = (lr[0] + lr[1]) * 0.5 * g,
                _ => {
                    frame[0] = lr[0] * g;
                    frame[1] = lr[1] * g;
                }
            }
            s.pos = Some(pos + step);
        }
        s.trim();
        if self.rendered >= REPORT_EVERY_SECS * u64::from(self.out_rate) {
            self.rendered = 0;
            self.report();
            self.stats.video_swing_ms = None;
        }
    }

    /// Пишет состояние в журнал.
    pub fn report(&self) {
        let st = self.stats;
        let Some(s) = &self.stream else {
            return;
        };
        // Абсолютные задержки включают разницу часов телефона и ПК – в журнал
        // идут только разности: запас буфера и отставание звука от картинки.
        tracing::info!(
            buffer_ms = format!("{:.0}", st.delay_ms - st.arrival_ms),
            behind_video_ms = st
                .video_delay_ms
                .map(|v| format!("{:+.0}", st.delay_ms - v)),
            error_ms = format!("{:+.1}", st.error_ms),
            speed = format!("{:+.3}%", st.adjust_percent),
            output_ms = format!("{:.0}", st.output_ms),
            video_swing_ms = st.video_swing_ms.map(|v| format!("{v:.0}")),
            decoded = st.decoded,
            missing = st.missing,
            late = st.late,
            silent = st.silent,
            bad = st.bad,
            jumps = st.jumps,
            "звук: статистика"
        );
        let lag = st.delay_ms - st.video_delay_ms.unwrap_or(st.delay_ms) - s.user_offset_ms;
        if s.audio_lags_video && lag > NOTICEABLE_LAG_MS {
            tracing::warn!(
                "звук приходит позже, чем показывается картинка: отстаёт на {lag:.0} мс"
            );
        }
    }
}

fn stereo_window<'a>(
    pcm: &'a VecDeque<f32>,
    from: usize,
    scratch: &'a mut [f32; 2 * TAPS],
) -> &'a [f32] {
    let (a, b) = pcm.as_slices();
    if from >= a.len() {
        let start = from - a.len();
        return &b[start..start + 2 * TAPS];
    }
    let tail = &a[from..];
    if tail.len() >= 2 * TAPS {
        return &tail[..2 * TAPS];
    }
    scratch[..tail.len()].copy_from_slice(tail);
    scratch[tail.len()..].copy_from_slice(&b[..2 * TAPS - tail.len()]);
    scratch
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const TONE: f64 = 441.0;

    /// «Декодер»: кадр – 8 байт метки RTP, на выходе синус по сквозному номеру сэмпла.
    struct Sine;

    fn tone(s: u64) -> f32 {
        (2.0 * PI * TONE * s as f64 / f64::from(SOURCE_RATE)).sin() as f32 * 0.5
    }

    impl FrameDecoder for Sine {
        fn decode(&mut self, frame: &[u8], out: &mut [f32]) -> bool {
            let start = u64::from_be_bytes(frame.try_into().unwrap());
            for i in 0..FRAME_LEN {
                let v = tone(start + i as u64);
                out[2 * i] = v;
                out[2 * i + 1] = -v;
            }
            true
        }
        fn conceal(&mut self, out: &mut [f32]) {
            out.fill(0.0);
        }
    }

    fn player(rate: u32) -> Player {
        Player::with_decoder(rate, 2, Box::new(|| Box::new(Sine)))
    }

    /// Имитация: телефон шлёт кадры с задержкой сети `net_ms`, звуковая карта
    /// просит по 10 мс с задержкой вывода 20 мс, её часы спешат на `drift_ppm`.
    struct Sim {
        p: Player,
        rate: u32,
        /// Местное время = время телефона + `offset` (разница часов).
        offset: i64,
        net_ms: i64,
        next_rtp: u32,
        sent_until: i64,
        local: i64,
        drift_ppm: f64,
        out: Vec<f32>,
        timing: Timing,
        drop_seqs: Vec<u32>,
        /// Затык сети: кадры с этого номера приходят на столько мс позже (и все после
        /// них ждут в очереди).
        stall: Option<(u32, i64)>,
        frame_no: u32,
    }

    const RTP0: u32 = 4_294_960_000; // переход через 2³² в начале
    const PHONE0: i64 = 5_000 * NS;

    impl Sim {
        fn new(rate: u32) -> Self {
            let mut p = player(rate);
            p.start(1);
            p.sync(1, RTP0, PHONE0 as u64);
            Self {
                p,
                rate,
                offset: 123 * NS,
                net_ms: 15,
                next_rtp: RTP0,
                sent_until: PHONE0,
                local: PHONE0 + 123 * NS,
                drift_ppm: 0.0,
                out: Vec::new(),
                timing: Timing::default(),
                drop_seqs: Vec::new(),
                stall: None,
                frame_no: 0,
            }
        }

        fn phone_of(&self, rtp: u32) -> i64 {
            PHONE0 + i64::from(rtp.wrapping_sub(RTP0)) * NS / i64::from(SOURCE_RATE)
        }

        /// Прогнать `secs` секунд.
        fn run(&mut self, secs: f64) {
            let chunk = (self.rate / 100) as usize;
            let dt = (chunk as f64 / f64::from(self.rate) * NS as f64
                / (1.0 + self.drift_ppm * 1e-6)) as i64;
            let steps = (secs * 100.0) as usize;
            let mut buf = vec![0f32; chunk * 2];
            for _ in 0..steps {
                // Кадры, записанные телефоном к этому моменту и уже дошедшие.
                loop {
                    let phone = self.phone_of(self.next_rtp);
                    let mut arrive = phone + self.offset + self.net_ms * 1_000_000 + FRAME_NS;
                    if let Some((n, ms)) = self.stall {
                        if self.frame_no == n {
                            arrive += ms * 1_000_000;
                        }
                    }
                    if arrive > self.local {
                        break;
                    }
                    let ext = u64::from(self.next_rtp.wrapping_sub(RTP0)) + 1_000_000;
                    if !self.drop_seqs.contains(&self.frame_no) {
                        self.p
                            .packet(1, self.next_rtp, ext.to_be_bytes().to_vec(), arrive);
                    }
                    self.frame_no += 1;
                    self.next_rtp = self.next_rtp.wrapping_add(480);
                    if self.frame_no.is_multiple_of(16) {
                        self.p
                            .sync(1, self.next_rtp, self.phone_of(self.next_rtp) as u64);
                    }
                    self.sent_until = phone;
                }
                self.timing.output_latency_ns = 20_000_000;
                self.p
                    .render(&mut buf, self.local + 20_000_000, self.timing);
                self.out.extend_from_slice(&buf);
                self.local += dt;
            }
        }

        /// Какой сэмпл телефона звучит в выходном сэмпле `j` (по форме сигнала):
        /// сравниваем с синусом и находим сдвиг.
        fn check_alignment(&self, from_sec: f64, want_delay_ns: i64) -> f64 {
            // Выход j звучит в момент local0 + 20 мс + j/rate. Нужный сэмпл
            // телефона: phone = local - offset - delay.
            let local0 = PHONE0 + 123 * NS;
            let j0 = (from_sec * f64::from(self.rate)) as usize;
            let mut worst = 0f64;
            for j in (j0..self.out.len() / 2).step_by(97) {
                let t_local = local0 as f64
                    + 20e6
                    + j as f64 * NS as f64 / f64::from(self.rate)
                        * (1.0 / (1.0 + self.drift_ppm * 1e-6));
                let phone = t_local - self.offset as f64 - want_delay_ns as f64;
                let s = (phone - PHONE0 as f64) * f64::from(SOURCE_RATE) / NS as f64 + 1_000_000.0;
                let expect = (2.0 * PI * TONE * s / f64::from(SOURCE_RATE)).sin() * 0.5;
                worst = worst.max((f64::from(self.out[2 * j]) - expect).abs());
            }
            worst
        }
    }

    /// Звук встаёт ровно под картинку и держится при спешащих часах карты.
    #[test]
    fn follows_video_delay_with_drift() {
        let mut sim = Sim::new(48_000);
        sim.drift_ppm = 150.0;
        let video = sim.offset + 90_000_000; // картинка показывается через 90 мс
        sim.timing.video_delay_ns = Some(video);
        sim.run(5.0);
        assert!(sim.p.stats().error_ms.abs() < 1.0, "{:?}", sim.p.stats());
        sim.run(55.0);
        let st = sim.p.stats();
        assert!(st.error_ms.abs() < 0.05, "{st:?}");
        assert!((st.adjust_percent + 0.015).abs() < 0.001, "{st:?}");
        assert_eq!((st.missing, st.late, st.jumps), (0, 0, 0), "{st:?}");
        // Тон 441 Гц: ошибка 0,5 мс – сдвиг фазы ~0,7 рад; требуем точнее 0,1 мс.
        let worst = sim.check_alignment(55.0, 90_000_000);
        assert!(worst < 0.15, "ошибка формы {worst}");
        assert!((st.delay_ms - 90.0 - 123_000.0).abs() < 0.01, "{st:?}");
    }

    /// Без видео – задержка по приходу пакетов плюс запас; потерянный кадр
    /// заменяется, остальное на месте.
    #[test]
    fn audio_only_and_lost_frame() {
        let mut sim = Sim::new(44_100);
        sim.drop_seqs = vec![300];
        sim.run(6.0);
        let st = sim.p.stats();
        assert_eq!((st.missing, st.jumps), (1, 0), "{st:?}");
        // Приход: 15 мс сети + 10,9 мс кадра.
        let arrival = 15.0 + FRAME_NS as f64 / 1e6;
        assert!(
            (st.arrival_ms - (arrival + 123_000.0)).abs() < 0.01,
            "{st:?}"
        );
        // + задержка карты 20 мс, буфер 10 мс, запас 15 мс и 120 мс без видео.
        let delay = arrival + 20.0 + 10.0 + 15.0 + 120.0;
        assert!((st.delay_ms - delay - 123_000.0).abs() < 0.01, "{st:?}");
        assert!(st.error_ms.abs() < 1.0, "{st:?}");
    }

    /// Затык Wi-Fi на 300 мс: часть кадров теряется, но звук не уезжает от картинки.
    #[test]
    fn network_stall_keeps_sync() {
        let mut sim = Sim::new(48_000);
        sim.timing.video_delay_ns = Some(sim.offset + 90_000_000);
        sim.stall = Some((400, 300));
        sim.run(10.0);
        let st = sim.p.stats();
        assert_eq!(st.jumps, 0, "{st:?}");
        let lost = st.missing + st.late;
        assert!(lost > 10 && lost < 40, "{st:?}");
        assert!(st.error_ms.abs() < 1.0, "{st:?}");
        assert!(sim.check_alignment(8.0, 90_000_000) < 0.15);
    }

    /// Задержка картинки скачком выросла на 300 мс: прыжок без щелчка.
    #[test]
    fn jumps_smoothly() {
        let mut sim = Sim::new(48_000);
        sim.timing.video_delay_ns = Some(sim.offset + 80_000_000);
        sim.run(3.0);
        let before = sim.out.len();
        sim.timing.video_delay_ns = Some(sim.offset + 380_000_000);
        sim.run(3.0);
        let st = sim.p.stats();
        assert_eq!(st.jumps, 1, "{st:?}");
        assert!(st.error_ms.abs() < 1.0, "{st:?}");
        assert_smooth(&sim.out, before, 48_000);
        let w = sim.check_alignment(4.5, 380_000_000);
        assert!(w < 0.15, "{w} {:?}", sim.p.stats());
    }

    /// Нет ли в выходе скачков сильнее, чем у самого синуса (щелчков и провалов).
    fn assert_smooth(out: &[f32], from: usize, rate: u32) {
        let max_step = 2.0 * PI * TONE / f64::from(rate) * 0.5 * 1.05;
        for j in (from / 2)..(out.len() / 2 - 1) {
            let d = (out[2 * (j + 1)] - out[2 * j]).abs() as f64;
            assert!(d <= max_step, "скачок {d} на {j}");
        }
    }

    /// Задержка картинки дрожит на ±12 мс и прыгает между двумя значениями
    /// (как при смене частоты кадров): звук не трогается и не прыгает.
    #[test]
    fn video_jitter_is_ignored() {
        let mut sim = Sim::new(48_000);
        let base = sim.offset + 150_000_000;
        sim.timing.video_delay_ns = Some(base);
        sim.run(3.0);
        let before = sim.out.len();
        for i in 0..200 {
            let wobble = [0, 12, -9, 5, -12, 8][i % 6] * 1_000_000;
            sim.timing.video_delay_ns = Some(base + wobble);
            sim.run(0.1);
        }
        let st = sim.p.stats();
        assert_eq!((st.jumps, st.missing, st.late), (0, 0, 0), "{st:?}");
        assert!((st.delay_ms - 150.0 - 123_000.0).abs() < 0.01, "{st:?}");
        assert_eq!(st.video_swing_ms.map(f64::round), Some(24.0), "{st:?}");
        assert_smooth(&sim.out, before, 48_000);
    }

    /// Задержка картинки то и дело уходит на 60 мс и возвращается: звук плавно
    /// идёт за ней, без прыжков; надолго сменившуюся – догоняет.
    #[test]
    fn video_shift_glides() {
        let mut sim = Sim::new(48_000);
        let base = sim.offset + 150_000_000;
        sim.timing.video_delay_ns = Some(base);
        sim.run(3.0);
        let before = sim.out.len();
        for i in 0..20 {
            let shift = if i % 2 == 0 { 60_000_000 } else { 0 };
            sim.timing.video_delay_ns = Some(base + shift);
            sim.run(2.0);
        }
        sim.timing.video_delay_ns = Some(base + 60_000_000);
        sim.run(40.0);
        let st = sim.p.stats();
        assert_eq!((st.jumps, st.missing, st.late), (0, 0, 0), "{st:?}");
        assert!(st.error_ms.abs() < 1.0, "{st:?}");
        assert!(sim.check_alignment(80.0, 210_000_000) < 0.15);
        assert_smooth(&sim.out, before, 48_000);
    }

    #[test]
    fn stereo_window_matches_indexing_across_wrap() {
        let mut pcm = VecDeque::from_iter((0..256).map(|i| i as f32));
        pcm.drain(..128);
        pcm.extend((256..384).map(|i| i as f32));
        assert!(!pcm.as_slices().1.is_empty());
        let mut scratch = [0.0; 2 * TAPS];
        for from in 0..=pcm.len() - 2 * TAPS {
            let window = stereo_window(&pcm, from, &mut scratch);
            for (i, &x) in window.iter().enumerate() {
                assert_eq!(x, pcm[from + i]);
            }
        }
    }

    #[test]
    fn half_hour_with_device_drift() {
        let mut sim = Sim::new(48_000);
        sim.drift_ppm = -150.0;
        sim.timing.video_delay_ns = Some(sim.offset + 90_000_000);
        let mut worst = 0.0_f64;
        for second in 1..=1800 {
            sim.run(1.0);
            let st = sim.p.stats();
            assert!(sim.p.active() && st.decoded > 0);
            assert_eq!(
                (st.missing, st.late, st.jumps),
                (0, 0, 0),
                "{second}: {st:?}"
            );
            if second >= 60 {
                worst = worst.max(st.error_ms.abs());
                assert!(st.error_ms.abs() < 0.05, "{second}: {st:?}");
            }
            // Не накапливаем полчаса стереозвука в памяти теста.
            sim.out.clear();
        }
        eprintln!("Наибольшая ошибка после прогрева за 30 минут – {worst:.6} мс");
    }

    #[test]
    fn manual_half_second_offsets_and_output_rates() {
        for (rate, shift) in [(44_100, -500), (48_000, 500), (96_000, -500)] {
            let mut sim = Sim::new(rate);
            sim.timing.video_delay_ns = Some(sim.offset + 600_000_000);
            sim.timing.user_offset_ns = shift * 1_000_000;
            sim.run(4.0);
            let expected = (600 + shift) * 1_000_000;
            assert!(sim.check_alignment(2.0, expected) < 0.15, "{rate}, {shift}");
            let st = sim.p.stats();
            assert!((st.delay_ms - 123_000.0 - expected as f64 / 1e6).abs() < 0.01);
            assert_eq!((st.late, st.jumps, st.missing), (0, 0, 0));
        }
    }

    #[test]
    fn initial_silence_does_not_accumulate_packets() {
        let mut p = player(48_000);
        p.start(1);
        p.sync(1, RTP0, PHONE0 as u64);
        let mut buf = [0.0; 960];
        for i in 0..6_000 {
            let now = PHONE0 + i64::from(i) * FRAME_NS;
            p.packet(1, RTP0.wrapping_add(i * 480), Vec::new(), now);
            p.render(&mut buf, now, Timing::default());
        }
        let s = p.stream.as_ref().unwrap();
        assert!(
            s.frames.len() as u64 <= HISTORY / FRAME + 1,
            "{}",
            s.frames.len()
        );
        assert_eq!(s.pos, None);
    }

    #[test]
    fn packets_without_sound_card_do_not_pile_up() {
        // Звуковая карта не открылась – render не вызывается, а телефон шлёт звук
        // 10 минут, в том числе пачками (много пакетов за одно и то же время).
        let mut p = player(48_000);
        p.start(1);
        p.sync(1, RTP0, PHONE0 as u64);
        for i in 0..55_000u32 {
            let now = PHONE0 + i64::from(i / 4) * FRAME_NS;
            p.packet(1, RTP0.wrapping_add(i * 480), vec![0x8c; 200], now);
        }
        let s = p.stream.as_ref().unwrap();
        assert!(s.frames.len() as u64 <= MAX_FRAMES, "{}", s.frames.len());
        assert!(
            s.arrivals.recent.len() <= MAX_ARRIVALS,
            "{}",
            s.arrivals.recent.len()
        );
        // Остались самые свежие кадры.
        let last = s.frames.last_key_value().map(|(&k, _)| k).unwrap();
        assert_eq!(
            last - s.frames.first_key_value().unwrap().0,
            (MAX_FRAMES - 1) * FRAME
        );
    }

    #[test]
    fn volume_and_end() {
        let mut sim = Sim::new(48_000);
        sim.run(1.0);
        sim.p.set_volume(-6.0206);
        sim.run(1.0);
        let peak = sim.out[sim.out.len() - 9600..]
            .iter()
            .fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.25).abs() < 0.01, "{peak}");
        sim.p.set_volume(-144.0);
        sim.run(0.5);
        assert!(sim.out[sim.out.len() - 4800..]
            .iter()
            .all(|s| s.abs() < 1e-4));
        sim.p.end(1);
        sim.run(0.1);
        assert!(!sim.p.active());
    }

    #[test]
    fn flush_restarts_on_new_frames() {
        let mut sim = Sim::new(48_000);
        sim.run(1.0);
        sim.p.flush(1);
        let mut buf = vec![0f32; 960];
        sim.p.render(&mut buf, sim.local, sim.timing);
        assert!(sim.p.stream.as_ref().unwrap().pos.is_none());
        sim.run(1.0);
        assert!(sim.p.stream.as_ref().unwrap().pos.is_some());
        assert!(sim.out[sim.out.len() - 960..].iter().any(|s| s.abs() > 0.1));
    }
}
