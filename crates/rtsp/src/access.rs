//! Кто может подключаться: без кода – любой телефон в сети; с кодом –
//! только те, кто ввёл код с экрана ПК. Сопряжённые по коду телефоны
//! запоминаются (ключ Ed25519) и дальше подключаются без кода.
//!
//! Код – четыре цифры, и каждая попытка угадывает его с шансом 1 из 10 000,
//! как бы часто код ни менялся. Поэтому попыток на один код немного, они
//! считаются по всем соединениям сразу, а после серии неверных кодов новые
//! попытки откладываются. Без этого код перебирается по сети за минуту.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Что показать на экране: код (`Some`) или убрать (`None`). Второй параметр –
/// телефон только что попросил код, окно надо вынести вперёд.
pub type ShowPin = Box<dyn Fn(Option<String>, bool) + Send + Sync>;

/// Столько проверок кода на один код. Потом код меняется на новый.
pub const TRIES_PER_CODE: u32 = 3;
/// Пауза после трёх неверных кодов; каждая следующая серия подряд – вдвое
/// дольше, но не больше [`LOCKOUT_MAX`]. Верный код сбрасывает паузу.
pub const LOCKOUT_FIRST: Duration = Duration::from_secs(30);
pub const LOCKOUT_MAX: Duration = Duration::from_secs(15 * 60);
/// Окно выносится вперёд по просьбе телефона не чаще: иначе любой в сети
/// может постоянно отнимать фокус.
const RAISE_EVERY: Duration = Duration::from_secs(10);

/// Почему код сейчас не проверяется.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("вход по коду выключен")]
    Off,
    #[error("слишком много неверных кодов, попытки на паузе ещё {} с", .0.as_secs() + 1)]
    Locked(Duration),
    #[error("код сменился, нужен новый с экрана")]
    Stale,
    #[error("попытки для этого кода закончились")]
    NoTriesLeft,
}

/// Разрешение проверить код, выданное на шаге 1 сопряжения по коду.
#[derive(Debug, Clone)]
pub struct Ticket {
    /// Код, из которого строится верификатор SRP.
    pub code: String,
    generation: u64,
}

struct Pin {
    code: Option<String>,
    /// Номер кода: растёт при каждой смене. Попытка для старого кода не считается.
    generation: u64,
    /// Сколько проверок уже потрачено на этот код.
    tries: u32,
    /// Сколько раз подряд коды кончались неверными попытками.
    failed_series: u32,
    locked_until: Option<Instant>,
    raised_at: Option<Instant>,
}

pub struct Access {
    required: AtomicBool,
    /// Текущий код и учёт попыток; пока вход по коду включён, код виден в окне.
    pin: Mutex<Pin>,
    lockout_first: Duration,
    trusted: Mutex<Vec<[u8; 32]>>,
    /// Файл со списком: по ключу на строке, в шестнадцатеричном виде.
    file: Option<PathBuf>,
    show: ShowPin,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access")
            .field("required", &self.required())
            .field("trusted", &self.trusted_count())
            .finish()
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn parse_key(line: &str) -> Option<[u8; 32]> {
    let line = line.trim();
    if line.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(line.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(k)
}

impl Pin {
    /// Новый код; возвращает его для показа.
    fn rotate(&mut self) -> String {
        let code = pairing::pin::random_pin();
        self.code = Some(code.clone());
        self.generation += 1;
        self.tries = 0;
        code
    }

    fn locked_for(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }
}

impl Access {
    pub fn new(required: bool, file: Option<PathBuf>, show: ShowPin) -> Self {
        let trusted = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|t| t.lines().filter_map(parse_key).collect())
            .unwrap_or_default();
        Self {
            required: AtomicBool::new(required),
            pin: Mutex::new(Pin {
                code: required.then(pairing::pin::random_pin),
                generation: 0,
                tries: 0,
                failed_series: 0,
                locked_until: None,
                raised_at: None,
            }),
            lockout_first: LOCKOUT_FIRST,
            trusted: Mutex::new(trusted),
            file,
            show,
        }
    }

    /// Без кода, никого не запоминает (по умолчанию и в тестах).
    pub fn open() -> Self {
        Self::new(false, None, Box::new(|_, _| {}))
    }

    /// Другая первая пауза после неверных кодов (для проверок).
    pub fn with_lockout(mut self, first: Duration) -> Self {
        self.lockout_first = first;
        self
    }

    pub fn required(&self) -> bool {
        self.required.load(Ordering::Relaxed)
    }

    fn pin(&self) -> std::sync::MutexGuard<'_, Pin> {
        self.pin.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_required(&self, on: bool) {
        let was = self.required.swap(on, Ordering::Relaxed);
        if on && !was {
            // Включает человек у экрана – начинаем с чистого листа.
            let code = {
                let mut p = self.pin();
                p.failed_series = 0;
                p.locked_until = None;
                p.rotate()
            };
            (self.show)(Some(code), false);
        } else if !on && was {
            self.pin().code = None;
            (self.show)(None, false);
        }
    }

    /// Код, который сейчас надо ввести на телефоне (`None` – вход по коду выключен).
    pub fn current_code(&self) -> Option<String> {
        self.pin().code.clone()
    }

    /// Телефон просит код (`/pair-pin-start`): показать его и вынести окно
    /// вперёд (не чаще раза в [`RAISE_EVERY`]).
    pub fn code_for_phone(&self) {
        if !self.required() {
            return;
        }
        let (code, raise) = {
            let mut p = self.pin();
            if p.code.is_none() {
                p.rotate();
            }
            let now = Instant::now();
            let raise = p
                .raised_at
                .is_none_or(|t| now.duration_since(t) >= RAISE_EVERY);
            if raise {
                p.raised_at = Some(now);
            }
            (p.code.clone(), raise)
        };
        // Код и так на экране; звать показ нужно, только чтобы поднять окно.
        if raise {
            (self.show)(code, true);
        }
    }

    /// Шаг 1: можно ли начинать проверку кода и с каким кодом.
    pub fn ticket(&self) -> Result<Ticket, Refusal> {
        if !self.required() {
            return Err(Refusal::Off);
        }
        let p = self.pin();
        if let Some(d) = p.locked_for(Instant::now()) {
            return Err(Refusal::Locked(d));
        }
        let code = p.code.clone().ok_or(Refusal::Off)?;
        Ok(Ticket {
            code,
            generation: p.generation,
        })
    }

    /// Шаг 2, перед проверкой кода: тратит одну попытку. Отказ – код не
    /// проверять. Проверка и учёт – под одной блокировкой, поэтому
    /// параллельные соединения не получат больше [`TRIES_PER_CODE`] попыток.
    pub fn begin_attempt(&self, t: &Ticket) -> Result<(), Refusal> {
        if !self.required() {
            return Err(Refusal::Off);
        }
        let mut p = self.pin();
        if let Some(d) = p.locked_for(Instant::now()) {
            return Err(Refusal::Locked(d));
        }
        if p.generation != t.generation {
            return Err(Refusal::Stale);
        }
        if p.tries >= TRIES_PER_CODE {
            return Err(Refusal::NoTriesLeft);
        }
        p.tries += 1;
        Ok(())
    }

    /// Код в попытке `t` оказался неверным. Когда попытки этого кода
    /// кончились – новый код и пауза.
    pub fn code_rejected(&self, t: &Ticket) {
        let code = {
            let mut p = self.pin();
            if p.generation != t.generation || p.tries < TRIES_PER_CODE {
                return;
            }
            let pause = self
                .lockout_first
                .saturating_mul(1 << p.failed_series.min(16))
                .min(LOCKOUT_MAX);
            p.failed_series = p.failed_series.saturating_add(1);
            p.locked_until = Some(Instant::now() + pause);
            tracing::warn!(
                "неверный код {TRIES_PER_CODE} раза подряд – меняю код, новые попытки через {} с",
                pause.as_secs()
            );
            p.rotate()
        };
        (self.show)(Some(code), false);
    }

    /// Телефон сопряжён: этот код использован, нужен новый.
    pub fn code_used(&self) {
        let code = {
            let mut p = self.pin();
            p.failed_series = 0;
            p.locked_until = None;
            p.rotate()
        };
        (self.show)(Some(code), false);
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<[u8; 32]>> {
        self.trusted.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_trusted(&self, key: &[u8; 32]) -> bool {
        self.list().contains(key)
    }

    pub fn trusted_count(&self) -> usize {
        self.list().len()
    }

    /// Запомнить телефон, прошедший сопряжение по коду.
    pub fn trust(&self, key: [u8; 32]) {
        let mut list = self.list();
        if !list.contains(&key) {
            list.push(key);
            self.save(&list);
        }
    }

    /// Забыть все телефоны: каждый снова спросит код.
    pub fn forget_all(&self) {
        let mut list = self.list();
        list.clear();
        self.save(&list);
    }

    fn save(&self, list: &[[u8; 32]]) {
        let Some(file) = &self.file else {
            return;
        };
        let text: String = list.iter().map(|k| hex(k) + "\n").collect();
        if let Err(e) = std::fs::write(file, text) {
            tracing::warn!("список сопряжённых телефонов не сохранён: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_phones_in_file() {
        let file = std::env::temp_dir().join(format!("rms-access-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let a = Access::new(true, Some(file.clone()), Box::new(|_, _| {}));
        assert!(a.required() && !a.is_trusted(&[1; 32]));
        a.trust([1; 32]);
        a.trust([1; 32]);
        a.trust([2; 32]);
        let b = Access::new(false, Some(file.clone()), Box::new(|_, _| {}));
        assert_eq!(b.trusted_count(), 2);
        assert!(b.is_trusted(&[2; 32]));
        b.forget_all();
        assert_eq!(
            Access::new(false, Some(file.clone()), Box::new(|_, _| {})).trusted_count(),
            0
        );
        // Мусор в файле пропускается.
        std::fs::write(&file, "zz\n".to_owned() + &hex(&[3; 32]) + "\n").unwrap();
        assert!(Access::new(false, Some(file.clone()), Box::new(|_, _| {})).is_trusted(&[3; 32]));
        let _ = std::fs::remove_file(&file);
    }

    fn fail_code(a: &Access) {
        let t = a.ticket().unwrap();
        a.begin_attempt(&t).unwrap();
        a.code_rejected(&t);
    }

    #[test]
    fn three_tries_per_code_then_pause_doubles() {
        let a = Access::new(true, None, Box::new(|_, _| {})).with_lockout(Duration::from_secs(30));
        let first = a.current_code().unwrap();
        // Билеты на один код, взятые заранее, дают всего три попытки.
        let tickets: Vec<_> = (0..5).map(|_| a.ticket().unwrap()).collect();
        for t in &tickets[..3] {
            a.begin_attempt(t).unwrap();
        }
        assert_eq!(a.begin_attempt(&tickets[3]), Err(Refusal::NoTriesLeft));
        a.code_rejected(&tickets[2]);
        assert_ne!(a.current_code().unwrap(), first, "код сменился");
        assert!(matches!(a.ticket(), Err(Refusal::Locked(d)) if d <= Duration::from_secs(30)));
        // Старый билет после смены кода не работает, даже когда пауза пройдёт.
        a.pin().locked_until = None;
        assert_eq!(a.begin_attempt(&tickets[4]), Err(Refusal::Stale));
        // Вторая серия – пауза вдвое длиннее.
        for _ in 0..3 {
            fail_code(&a);
        }
        assert!(matches!(a.ticket(), Err(Refusal::Locked(d)) if d > Duration::from_secs(30)));
        // Верный код сбрасывает паузу и серию.
        a.code_used();
        assert!(a.ticket().is_ok());
        assert_eq!(a.pin().failed_series, 0);
    }

    #[test]
    fn pause_is_capped() {
        let a = Access::new(true, None, Box::new(|_, _| {}));
        for _ in 0..40 {
            a.pin().locked_until = None;
            for _ in 0..3 {
                fail_code(&a);
            }
        }
        let left = a.pin().locked_for(Instant::now()).unwrap();
        assert!(left <= LOCKOUT_MAX && left > LOCKOUT_MAX - Duration::from_secs(1));
    }

    #[test]
    fn no_code_when_off() {
        let shown = std::sync::Arc::new(Mutex::new(Vec::new()));
        let s = shown.clone();
        let a = Access::new(
            false,
            None,
            Box::new(move |c, r| s.lock().unwrap().push((c, r))),
        );
        a.code_for_phone();
        assert_eq!(a.ticket().unwrap_err(), Refusal::Off);
        assert_eq!(a.current_code(), None);
        assert!(shown.lock().unwrap().is_empty());
        // Включили – код есть; окно вперёд не чаще раза в 10 с.
        a.set_required(true);
        a.code_for_phone();
        a.code_for_phone();
        let raised = shown.lock().unwrap().iter().filter(|(_, r)| *r).count();
        assert_eq!(raised, 1);
    }
}
