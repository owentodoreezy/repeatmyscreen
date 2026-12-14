//! Время телефона и общие часы картинки и звука.
//!
//! Телефон ставит метки по своим часам – секундам с последней загрузки в формате
//! NTP 32.32. В заголовке видео метка как есть, а в пакетах синхронизации звука к
//! ней прибавлены 70 лет (1900→1970), см. `raop_rtp_mirror.c` и `raop_ntp.c` UxPlay.
//! Переведя обе метки в наносекунды с загрузки, получаем одни часы.
//!
//! [`AvClock`] связывает эти часы с местными: окно сообщает, когда показан кадр с
//! такой-то меткой, а проигрыватель звука берёт ту же задержку для своих сэмплов.
//!
//! Пока играет звук, кадры показываются не сразу после декодера, а по меткам: в
//! момент «метка + постоянная задержка» ([`AvClock::video_ready`]). Путь картинки
//! (кодер телефона, Wi-Fi, TCP) то быстрее, то медленнее на сотню мс, и звук,
//! который нельзя ни ускорить, ни замедлить заметно, за таким не успевает. Задержка
//! выбирается по 95-му процентилю за 10 с: почти все кадры успевают к сроку.
//! Меняется она медленно, по 2 мс в секунду, и звук идёт следом незаметно; кадры,
//! опоздавшие из-за короткой заминки Wi-Fi, просто показываются, как пришли. Только
//! если путь надолго стал медленнее (кадры опаздывают на 80 мс дольше секунды) или
//! быстрее (задержка на 80 мс больше нужной за все 10 с), она меняется сразу, и звук
//! один раз перескакивает.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Секунды с 1900 по 1970 год.
pub const SECONDS_1900_TO_1970: u64 = 2_208_988_800;

/// NTP 32.32 → наносекунды.
pub fn ntp_to_ns(q: u64) -> u64 {
    let secs = q >> 32;
    let frac = q & 0xffff_ffff;
    secs * 1_000_000_000 + ((frac * 1_000_000_000) >> 32)
}

/// Метка из заголовка видео → наносекунды с загрузки телефона.
pub fn video_ts_to_ns(raw: u64) -> u64 {
    ntp_to_ns(raw)
}

/// Метка из пакета синхронизации звука → наносекунды с загрузки телефона.
pub fn audio_ntp_to_ns(raw: u64) -> u64 {
    ntp_to_ns(raw).wrapping_sub(SECONDS_1900_TO_1970 * 1_000_000_000)
}

/// Сколько последних кадров учитывать: медиана не боится редких задержек.
const WINDOW: usize = 63;
/// Если задержка показа скачет больше чем на секунду – это другой поток или
/// перезагрузка телефона: начинаем заново.
const RESET_JUMP_NS: i64 = 1_000_000_000;

/// Удержание кадров: окно и процентиль задержки готовности.
const HOLD_WINDOW_NS: i64 = 10_000_000_000;
const HOLD_PERCENTILE: usize = 95;
/// Запас сверх процентиля: неровности потока окна.
const HOLD_MARGIN_NS: i64 = 5_000_000;
/// Задержка больше нужной на столько – начинаем уменьшать.
const HOLD_SLACK_NS: i64 = 10_000_000;
/// С какой скоростью задержка показа меняется в обычной работе (нс в секунду):
/// звук идёт за ней изменением скорости до 0,3 %, незаметно.
const HOLD_RATE_NS_PER_SEC: i64 = 2_000_000;
/// Первые секунды звука задержка выбирается сразу, без ограничения скорости.
const HOLD_FREE_NS: i64 = 3_000_000_000;
/// Замеры старше этого к началу звука не в счёт: в начале потока картинки кадры
/// идут пачкой и поздно (телефон обычно начинает звук через 3 с после картинки).
const HOLD_KEEP_NS: i64 = 1_000_000_000;
/// По скольким последним кадрам видно, что путь картинки сменился надолго.
const SHORT_FRAMES: usize = 15;
/// Кадры опаздывают больше чем на столько дольше `HOLD_SNAP_AFTER_NS` – путь стал
/// медленнее надолго: задержка показа меняется сразу (звук перескочит один раз).
const HOLD_SNAP_LATE_NS: i64 = 80_000_000;
/// Задержка больше нужной на столько (по процентилю за 10 с, то есть путь стал
/// быстрее надолго) – уменьшается сразу, а не минуту по 2 мс/с.
const HOLD_SNAP_EARLY_NS: i64 = 80_000_000;
const HOLD_SNAP_AFTER_NS: i64 = 1_000_000_000;
/// Метки скакнули так (телефон перезапустил часы картинки) – всё заново.
const HOLD_RESET_NS: i64 = 300_000_000;
/// Дольше этого кадр не держим ни при каких метках.
const MAX_HOLD: Duration = Duration::from_secs(1);

#[derive(Default)]
struct HoldState {
    /// (местное время готовности, готовность − метка).
    recent: VecDeque<(i64, i64)>,
    since_update: u32,
    percentile: Option<i64>,
    target: Option<i64>,
    last_at: i64,
    /// До какого момента задержка выбирается без ограничения скорости.
    free_until: i64,
    /// С какого момента кадры сильно опаздывают.
    late_since: Option<i64>,
    /// Звук только что начался: на следующем кадре начать выбор заново.
    restart_pending: bool,
}

impl HoldState {
    /// Начать выбор задержки заново: оставить замеры за последнюю секунду.
    fn restart(&mut self, at: i64) {
        self.recent.retain(|&(t, _)| t >= at - HOLD_KEEP_NS);
        self.percentile = None;
        self.target = None;
        self.late_since = None;
        self.free_until = at + HOLD_FREE_NS;
    }

    /// Медиана последних кадров.
    fn short_median(&self) -> Option<i64> {
        let n = self.recent.len().min(SHORT_FRAMES);
        if n == 0 {
            return None;
        }
        let mut v: Vec<i64> = self.recent.iter().rev().take(n).map(|&(_, d)| d).collect();
        Some(*v.select_nth_unstable(n / 2).1)
    }

    /// Кадр готов в местный момент `at` с задержкой `delay`; возвращает задержку показа.
    fn add(&mut self, at: i64, delay: i64) -> i64 {
        // После паузы длиннее окна замеров старые цель и процентиль уже не
        // относятся к потоку. Иначе первые кадры ждут до очередного пересчёта.
        if std::mem::take(&mut self.restart_pending) || at - self.last_at > HOLD_WINDOW_NS {
            self.restart(at);
        }
        self.recent.push_back((at, delay));
        while self
            .recent
            .front()
            .is_some_and(|&(t, _)| t < at - HOLD_WINDOW_NS)
        {
            self.recent.pop_front();
        }
        let short = self.short_median().unwrap_or(delay);
        if self
            .target
            .is_some_and(|t| (short - t).abs() > HOLD_RESET_NS)
        {
            // Метки скакнули: старые замеры от других часов.
            self.recent.retain(|&(t, _)| t == at);
            self.restart(at);
        }
        self.since_update += 1;
        if self.percentile.is_none() || self.since_update >= 15 {
            self.since_update = 0;
            let mut v: Vec<i64> = self.recent.iter().map(|&(_, d)| d).collect();
            let i = (v.len() - 1) * HOLD_PERCENTILE / 100;
            self.percentile = Some(*v.select_nth_unstable(i).1);
        }
        let want = self.percentile.unwrap_or(delay) + HOLD_MARGIN_NS;
        let target = match self.target {
            Some(t) if at >= self.free_until => {
                if short > t + HOLD_SNAP_LATE_NS {
                    self.late_since.get_or_insert(at);
                } else {
                    self.late_since = None;
                }
                let step = HOLD_RATE_NS_PER_SEC * (at - self.last_at).clamp(0, 1_000_000_000)
                    / 1_000_000_000;
                if self
                    .late_since
                    .is_some_and(|since| at - since >= HOLD_SNAP_AFTER_NS)
                {
                    self.late_since = None;
                    want.max(short + HOLD_MARGIN_NS)
                } else if want > t {
                    (t + step).min(want)
                } else if want < t - HOLD_SNAP_EARLY_NS {
                    want
                } else if want < t - HOLD_SLACK_NS {
                    (t - step).max(want)
                } else {
                    t
                }
            }
            _ => want,
        };
        self.target = Some(target);
        self.last_at = at;
        target
    }
}

#[derive(Default)]
struct VideoState {
    samples: Vec<i64>,
    next: usize,
    median: Option<i64>,
}

/// Общие часы картинки и звука. Местное время – наносекунды от создания часов.
pub struct AvClock {
    origin: Instant,
    video: Mutex<VideoState>,
    hold: Mutex<HoldState>,
    /// Показывать кадры по меткам (выключается флагом низкой задержки).
    pacing: AtomicBool,
    /// Идёт звук: только тогда кадры стоит придерживать.
    audio_active: AtomicBool,
    /// Поправка пользователя: на сколько позже играть звук (клавиши `[` и `]`).
    user_offset_ns: AtomicI64,
}

impl std::fmt::Debug for AvClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AvClock")
            .field("video_delay_ns", &self.video_delay_ns())
            .field("user_offset_ns", &self.user_offset_ns())
            .finish()
    }
}

impl Default for AvClock {
    fn default() -> Self {
        Self::new()
    }
}

impl AvClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            video: Mutex::default(),
            hold: Mutex::default(),
            pacing: AtomicBool::new(true),
            audio_active: AtomicBool::new(false),
            user_offset_ns: AtomicI64::new(0),
        }
    }

    pub fn local_ns(&self, at: Instant) -> i64 {
        match at.checked_duration_since(self.origin) {
            Some(d) => d.as_nanos() as i64,
            None => -(self.origin.duration_since(at).as_nanos() as i64),
        }
    }

    pub fn now_ns(&self) -> i64 {
        self.local_ns(Instant::now())
    }

    /// Показывать ли кадры по меткам, пока играет звук (по умолчанию да).
    pub fn set_pacing(&self, on: bool) {
        self.pacing.store(on, Ordering::Relaxed);
    }

    /// Звук начался или закончился.
    pub fn set_audio_active(&self, on: bool) {
        if on && !self.audio_active.swap(true, Ordering::Relaxed) {
            self.hold.lock().expect("часы").restart_pending = true;
        }
        self.audio_active.store(on, Ordering::Relaxed);
    }

    /// Декодер выдал кадр с меткой `phone_ns` в момент `at`. Возвращает, когда его
    /// отдать окну; `None` – сразу (звука нет, кадр опоздал или удержание выключено).
    pub fn video_ready(&self, phone_ns: u64, at: Instant) -> Option<Instant> {
        let now = self.local_ns(at);
        let target = self
            .hold
            .lock()
            .expect("часы")
            .add(now, now - phone_ns as i64);
        if !self.pacing.load(Ordering::Relaxed) || !self.audio_active.load(Ordering::Relaxed) {
            return None;
        }
        let wait = phone_ns as i64 + target - now;
        if wait <= 0 {
            return None;
        }
        let wait = Duration::from_nanos(wait as u64);
        (wait <= MAX_HOLD).then(|| at + wait)
    }

    /// Окно показало кадр с меткой телефона `phone_ns` в момент `at`.
    pub fn video_shown(&self, phone_ns: u64, at: Instant) {
        let delay = self.local_ns(at) - phone_ns as i64;
        let mut v = self.video.lock().expect("часы");
        if v.median.is_some_and(|m| (delay - m).abs() > RESET_JUMP_NS) {
            *v = VideoState::default();
        }
        if v.samples.len() < WINDOW {
            v.samples.push(delay);
        } else {
            let i = v.next;
            v.samples[i] = delay;
            v.next = (i + 1) % WINDOW;
        }
        let mut sorted = v.samples.clone();
        sorted.sort_unstable();
        v.median = Some(sorted[sorted.len() / 2]);
    }

    /// Видео закончилось: звук больше не подстраивается под картинку.
    pub fn video_stopped(&self) {
        *self.video.lock().expect("часы") = VideoState::default();
        *self.hold.lock().expect("часы") = HoldState::default();
    }

    /// Местное время показа минус время телефона (медиана последних кадров).
    /// Включает и разницу часов, и задержку всего пути картинки.
    pub fn video_delay_ns(&self) -> Option<i64> {
        self.video.lock().expect("часы").median
    }

    pub fn user_offset_ms(&self) -> i64 {
        self.user_offset_ns.load(Ordering::Relaxed) / 1_000_000
    }

    /// Сдвигает звук на `delta_ms` (плюс – позже) и возвращает новую поправку в мс.
    pub fn adjust_user_offset_ms(&self, delta_ms: i64) -> i64 {
        let limit = 2_000_000_000;
        let mut cur = self.user_offset_ns.load(Ordering::Relaxed);
        loop {
            let new = cur
                .saturating_add(delta_ms.saturating_mul(1_000_000))
                .clamp(-limit, limit);
            match self.user_offset_ns.compare_exchange(
                cur,
                new,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return new / 1_000_000,
                Err(c) => cur = c,
            }
        }
    }

    pub fn user_offset_ns(&self) -> i64 {
        self.user_offset_ns.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_conversion() {
        assert_eq!(ntp_to_ns(5 << 32), 5_000_000_000);
        assert_eq!(ntp_to_ns((1 << 32) | 0x8000_0000), 1_500_000_000);
        // Звук и видео одного момента дают одно время.
        let video = (1234u64 << 32) | 0x4000_0000;
        let audio = ((1234 + SECONDS_1900_TO_1970) << 32) | 0x4000_0000;
        assert_eq!(video_ts_to_ns(video), audio_ntp_to_ns(audio));
        assert_eq!(video_ts_to_ns(video), 1_234_250_000_000);
    }

    #[test]
    fn median_ignores_rare_late_frames() {
        let c = AvClock::new();
        assert_eq!(c.video_delay_ns(), None);
        let t0 = c.origin + Duration::from_secs(10);
        let phone0 = 500_000_000_000u64;
        for i in 0..100u64 {
            let phone = phone0 + i * 16_666_667;
            // Обычно 80 мс, каждый десятый кадр – 300 мс.
            let delay = if i % 10 == 0 { 300 } else { 80 };
            let at = t0 + Duration::from_nanos(i * 16_666_667) + Duration::from_millis(delay);
            c.video_shown(phone, at);
        }
        let base = c.local_ns(t0) - phone0 as i64;
        assert_eq!(c.video_delay_ns(), Some(base + 80_000_000));
        // Скачок больше секунды – новые часы.
        c.video_shown(1_000, t0);
        assert_eq!(c.video_delay_ns(), Some(c.local_ns(t0) - 1_000));
        c.video_stopped();
        assert_eq!(c.video_delay_ns(), None);
    }

    /// Путь картинки то короче, то длиннее: кадры отдаются окну с ровной задержкой,
    /// которая меняется плавно; короткая заминка её не трогает, долгая – сразу.
    #[test]
    fn frames_are_held_to_a_steady_delay() {
        let c = AvClock::new();
        let t0 = c.origin + Duration::from_secs(10);
        let phone0 = 500_000_000_000u64;
        let base = c.local_ns(t0) - phone0 as i64;
        let frame = 16_666_667u64;
        let mut i = 0u64;
        // Кадры за `secs` секунд, путь `path_ms`; возвращает задержку показа каждого, мс.
        let mut run = |secs: f64, path_ms: i64, c: &AvClock| -> Vec<i64> {
            let mut shown = Vec::new();
            for _ in 0..(secs * 60.0) as u64 {
                let phone = phone0 + i * frame;
                let at = t0 + Duration::from_nanos(i * frame);
                let at = if path_ms >= 0 {
                    at + Duration::from_millis(path_ms as u64)
                } else {
                    at - Duration::from_millis(path_ms.unsigned_abs())
                };
                let due = c.video_ready(phone, at).unwrap_or(at);
                shown.push((c.local_ns(due) - phone as i64 - base) / 1_000_000);
                i += 1;
            }
            shown
        };
        // Без звука кадры не держатся. Начало потока – пачкой, с опозданием.
        assert!(run(0.5, 200, &c).iter().all(|&d| d == 200));
        assert!(run(2.0, 40, &c).iter().all(|&d| d == 40));
        c.set_audio_active(true);
        let held = run(5.0, 40, &c);
        assert!(held.iter().all(|&d| d == 45), "{held:?}");
        // Заминка Wi-Fi на полсекунды: опоздавшие показываются, как пришли,
        // задержка почти не меняется.
        let spike = run(0.5, 300, &c);
        assert!(spike.iter().all(|&d| d == 300));
        let after = run(15.0, 40, &c);
        assert!(after.iter().all(|&d| (45..=70).contains(&d)), "{after:?}");
        // Путь стал длиннее надолго: через секунду задержка встаёт под него сразу.
        let up = run(5.0, 140, &c);
        assert!(up[90..].iter().all(|&d| d == 145), "{up:?}");
        // Путь снова короткий: задержка держится, пока это может быть заминкой, а
        // когда за все 10 с видно, что она на 80 мс больше нужной, – сходит сразу.
        let down = run(20.0, 40, &c);
        assert!(down[..540].iter().all(|&d| d == 145), "{down:?}");
        assert!(down[600..].iter().all(|&d| d == 45), "{down:?}");
        // Путь быстрее на 60 мс: только плавно.
        run(12.0, 100, &c);
        let small = run(15.0, 40, &c);
        for w in small.windows(2) {
            assert!((w[0] - w[1]).abs() <= 1, "{w:?}");
        }
        // Телефон перезапустил часы картинки (метки на 0,5 с вперёд): кадры не
        // держатся по полсекунды, задержка выбирается заново.
        let jump = run(2.0, -460, &c);
        assert!(jump[30..].iter().all(|&d| d == -455), "{jump:?}");
        // Выключено – сразу.
        c.set_pacing(false);
        assert!(run(1.0, 40, &c).iter().all(|&d| d == 40));
    }

    #[test]
    fn hour_of_video_with_fifty_periods_without_presentation() {
        let c = AvClock::new();
        c.set_audio_active(true);
        let mut resumed = 0;
        let mut hidden = false;
        for i in 0..60 * 3600_u64 {
            let elapsed = i * 1_000_000_000 / 60;
            // Часы телефона спешат на 100 ppm, готовность гуляет от 40 до 46 мс.
            let phone = elapsed + elapsed / 10_000;
            let path = 40_000_000 + (i % 7) * 1_000_000;
            let at = c.origin + Duration::from_nanos(elapsed + path);
            let due = c.video_ready(phone, at).unwrap_or(at);
            let latency = c.local_ns(due) - elapsed as i64;
            assert!(
                (40_000_000..=65_000_000).contains(&latency),
                "{i}: {latency}"
            );
            // Каждые 72 с окно не сообщает о показе 10 с, декодер продолжает работать.
            if (i / 60) % 72 < 10 {
                hidden = true;
                continue;
            }
            if std::mem::take(&mut hidden) {
                resumed += 1;
            }
            c.video_shown(phone, due);
            let delay = c.video_delay_ns().unwrap() + (phone - elapsed) as i64;
            assert!((39_000_000..=67_000_000).contains(&delay), "{i}: {delay}");
        }
        assert_eq!(resumed, 50);
    }

    #[test]
    fn first_frame_after_long_pause_uses_fresh_delay() {
        let c = AvClock::new();
        c.set_audio_active(true);
        for i in 0..299 {
            let phone = i * 16_666_667;
            let at = c.origin + Duration::from_nanos(phone + 240_000_000);
            c.video_ready(phone, at);
        }
        // После паузы в потоке от старого окна замеров не осталось ни одного кадра.
        let at = c.origin + Duration::from_millis(20_040);
        let due = c.video_ready(20_000_000_000, at).unwrap_or(at);
        assert_eq!(due - at, Duration::from_millis(5));
    }

    #[test]
    fn extreme_saved_offset_is_clamped_before_conversion() {
        let c = AvClock::new();
        assert_eq!(c.adjust_user_offset_ms(i64::MAX), 2000);
        assert_eq!(c.adjust_user_offset_ms(i64::MIN), -2000);
    }

    #[test]
    fn user_offset_is_clamped() {
        let c = AvClock::new();
        assert_eq!(c.adjust_user_offset_ms(10), 10);
        assert_eq!(c.adjust_user_offset_ms(-30), -20);
        assert_eq!(c.adjust_user_offset_ms(-10_000), -2000);
        assert_eq!(c.user_offset_ns(), -2_000_000_000);
    }
}
