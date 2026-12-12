//! Кто может подключаться: без кода – любой телефон в сети; с кодом –
//! только те, кто ввёл код с экрана ПК. Сопряжённые по коду телефоны
//! запоминаются (ключ Ed25519) и дальше подключаются без кода.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

/// Что показать на экране: код (`Some`) или убрать (`None`). Второй параметр –
/// телефон только что попросил код, окно надо вынести вперёд.
pub type ShowPin = Box<dyn Fn(Option<String>, bool) + Send + Sync>;

/// Столько неверных кодов подряд – и код меняется на новый: перебрать
/// четыре цифры по сети не выйдет.
const MAX_WRONG: u32 = 3;

pub struct Access {
    required: AtomicBool,
    /// Текущий код; пока вход по коду включён, он постоянно виден в окне.
    code: Mutex<Option<String>>,
    wrong: AtomicU32,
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

impl Access {
    pub fn new(required: bool, file: Option<PathBuf>, show: ShowPin) -> Self {
        let trusted = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|t| t.lines().filter_map(parse_key).collect())
            .unwrap_or_default();
        Self {
            required: AtomicBool::new(required),
            code: Mutex::new(required.then(pairing::pin::random_pin)),
            wrong: AtomicU32::new(0),
            trusted: Mutex::new(trusted),
            file,
            show,
        }
    }

    /// Без кода, никого не запоминает (по умолчанию и в тестах).
    pub fn open() -> Self {
        Self::new(false, None, Box::new(|_, _| {}))
    }

    pub fn required(&self) -> bool {
        self.required.load(Ordering::Relaxed)
    }

    pub fn set_required(&self, on: bool) {
        let was = self.required.swap(on, Ordering::Relaxed);
        if on && !was {
            self.rotate();
        } else if !on && was {
            *self.code() = None;
            (self.show)(None, false);
        }
    }

    fn code(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.code.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Код, который сейчас надо ввести на телефоне (`None` – вход по коду выключен).
    pub fn current_code(&self) -> Option<String> {
        self.code().clone()
    }

    /// Заменить код новым и показать его.
    fn rotate(&self) {
        let code = pairing::pin::random_pin();
        *self.code() = Some(code.clone());
        self.wrong.store(0, Ordering::Relaxed);
        (self.show)(Some(code), false);
    }

    /// Телефон просит код: отдаёт текущий и выносит окно вперёд.
    pub fn code_for_phone(&self) -> String {
        let code = self
            .code()
            .get_or_insert_with(pairing::pin::random_pin)
            .clone();
        (self.show)(Some(code.clone()), true);
        code
    }

    /// Телефон ввёл неверный код. После нескольких подряд код меняется.
    pub fn code_rejected(&self) {
        if self.wrong.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_WRONG {
            tracing::warn!("неверный код {MAX_WRONG} раза подряд – меняю код");
            self.rotate();
        }
    }

    /// Телефон сопряжён: этот код использован, нужен новый.
    pub fn code_used(&self) {
        self.rotate();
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
}
