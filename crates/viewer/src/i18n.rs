//! Тексты интерфейса. В каждой паре сначала русский текст, затем английский.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ru,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    #[default]
    Auto,
    Ru,
    En,
}

impl Language {
    pub fn resolve(self, system: Lang) -> Lang {
        match self {
            Self::Auto => system,
            Self::Ru => Lang::Ru,
            Self::En => Lang::En,
        }
    }
}

// Из одного списка получаются обе таблицы и полный перебор строк для теста.
macro_rules! texts {
    ($($key:ident: $ru:literal, $en:literal;)+) => {
        pub struct Texts {
            $(pub $key: &'static str,)+
        }
        pub static RU: Texts = Texts { $($key: $ru,)+ };
        pub static EN: Texts = Texts { $($key: $en,)+ };

        #[cfg(test)]
        fn strings(t: &Texts) -> Vec<&str> {
            vec![$(t.$key,)+]
        }
    };
}

texts! {
    pc: "Мой ПК", "My PC";
    code: "Введите этот код на iPhone", "Enter this code on your iPhone";
    settings: "Настройки", "Settings";
    rename: "Щёлкните, чтобы переименовать", "Click to rename";
    close: "Закрыть (Esc)", "Close (Esc)";
    name: "Имя в «Повторе экрана»", "Name in Screen Mirroring";
    on_top: "Окно поверх всех окон", "Always on top";
    top_hint: "Во время повтора – клавиша T", "Press T while mirroring";
    fullscreen: "Повтор сразу на весь экран", "Start mirroring in full screen";
    fullscreen_hint: "Во время повтора – F11, выйти – Esc", "Press F11 while mirroring and Esc to exit";
    autostart: "Запускать вместе с Windows", "Start with Windows";
    autostart_hint: "Программа запустится свёрнутой в трей", "The app starts minimized to the system tray";
    close_to_tray: "Крестик окна прячет программу в трей, а не закрывает её", "Close to the system tray instead of quitting";
    pin: "Спрашивать код при подключении", "Ask for a code when connecting";
    pin_hint: "Новый телефон должен ввести код с экрана ПК. Телефон, который уже ввёл код, дальше подключается без него", "Enter the code shown on this PC the first time you connect a phone. Paired phones won’t need it again";
    forget: "Забыть сопряжённые телефоны", "Forget paired phones";
    forget_hint: "Каждый телефон снова спросит код", "All phones will need the code again";
    audio: "Звук относительно картинки", "Audio offset";
    ms: " мс", " ms";
    audio_hint: "Плюс – звук позже. Во время повтора – клавиши [ и ]", "Positive values delay audio. Use [ and ] while mirroring";
    log: "Открыть журнал", "Open log";
    pinned: " (поверх окон)", " (always on top)";
    missing_name: "после --name нужно имя", "Enter a name after --name";
    windows_only: "--mdns windows работает только на Windows", "--mdns windows is only available on Windows";
    server_crash: "поток сервера упал", "The server thread crashed";
    already_running: "RepeatMyScreen уже запущен – его значок с бабочкой в трее, рядом с часами.", "RepeatMyScreen is already running. Look for the butterfly icon in the system tray next to the clock.";
    show: "Показать окно", "Show window";
    quit: "Выход", "Exit";
    language: "Язык", "Language";
    system: "Как в Windows", "System";
}

impl Lang {
    pub fn from_locale(locale: &str) -> Self {
        match locale
            .split(['-', '_', '.', '@'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "ru" | "uk" | "be" => Self::Ru,
            _ => Self::En,
        }
    }

    pub fn from_env() -> Self {
        Self::from_locale(&std::env::var("LANG").unwrap_or_default())
    }

    pub fn from_windows(id: u16) -> Self {
        // PRIMARYLANGID: младшие 10 бит, независимо от региона.
        match id & 0x3ff {
            0x19 | 0x22 | 0x23 => Self::Ru,
            _ => Self::En,
        }
    }

    pub fn texts(self) -> &'static Texts {
        match self {
            Self::Ru => &RU,
            Self::En => &EN,
        }
    }

    pub fn connecting(self, title: &str) -> String {
        match self {
            Self::Ru => format!("Подключается «{title}»…"),
            Self::En => format!("Connecting to {title}…"),
        }
    }

    pub fn tray_tooltip(self, name: &str) -> String {
        match self {
            Self::Ru => format!("RepeatMyScreen – «{name}»"),
            Self::En => format!("RepeatMyScreen – {name}"),
        }
    }

    pub fn crashed(self, info: &dyn std::fmt::Display) -> String {
        match self {
            Self::Ru => format!("RepeatMyScreen упал: {info}\n\nПодробности – в журнале."),
            Self::En => "RepeatMyScreen crashed. See the log for details.".into(),
        }
    }

    pub fn stopped(self, e: &str) -> String {
        match self {
            Self::Ru => format!("RepeatMyScreen остановился: {e}"),
            Self::En => format!("RepeatMyScreen stopped: {e}"),
        }
    }

    pub fn port_error(self, port: u16, e: &dyn std::fmt::Display) -> String {
        match self {
            Self::Ru => format!("порт TCP {port} занят или недоступен: {e}"),
            Self::En => format!("TCP port {port} is in use or unavailable. Close any app using this port and try again."),
        }
    }

    pub fn identity_error(self, path: &std::path::Path, e: &dyn std::fmt::Display) -> String {
        match self {
            Self::Ru => format!("идентичность в {}: {e}", path.display()),
            Self::En => format!(
                "Couldn’t load or create the device identity in {}. See the log for details.",
                path.display()
            ),
        }
    }

    pub fn discovery_error(self, detail: &str) -> String {
        match self {
            Self::Ru => detail.into(),
            Self::En => "Couldn’t make this PC available in Screen Mirroring. Check your network connection and try again.".into(),
        }
    }

    pub fn internal_error(self, detail: &str) -> String {
        match self {
            Self::Ru => detail.into(),
            Self::En => "See the log for details.".into(),
        }
    }

    pub fn unknown_mdns(self, other: Option<&str>) -> String {
        match self {
            Self::Ru => format!("неизвестный способ mDNS: {other:?}"),
            Self::En => format!("Unknown mDNS method: {other:?}"),
        }
    }

    pub fn unknown_decoder(self, other: Option<&str>) -> String {
        match self {
            Self::Ru => format!("неизвестный декодер: {other:?}"),
            Self::En => format!("Unknown decoder: {other:?}"),
        }
    }

    pub fn unknown_arg(self, other: &str) -> String {
        match self {
            Self::Ru => format!("неизвестный аргумент «{other}»"),
            Self::En => format!("Unknown argument “{other}”"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_languages_and_overrides() {
        for (locale, id, expected) in [
            ("ru-RU", 0x0419, Lang::Ru),
            ("uk-UA", 0x0422, Lang::Ru),
            ("be-BY", 0x0423, Lang::Ru),
            ("en-US", 0x0409, Lang::En),
            ("de-DE", 0x0407, Lang::En),
            ("unknown", 0, Lang::En),
        ] {
            assert_eq!(Lang::from_locale(locale), expected);
            assert_eq!(Lang::from_windows(id), expected);
            assert_eq!(Language::Auto.resolve(expected), expected);
            assert_eq!(Language::Ru.resolve(expected), Lang::Ru);
            assert_eq!(Language::En.resolve(expected), Lang::En);
        }
        assert_eq!(Lang::from_locale("uk_UA.UTF-8"), Lang::Ru);
        assert_eq!(Lang::from_windows(0x0819), Lang::Ru);
    }

    fn samples(lang: Lang) -> Vec<String> {
        let mut all: Vec<_> = strings(lang.texts())
            .into_iter()
            .map(str::to_owned)
            .collect();
        all.extend([
            lang.connecting("1"),
            lang.tray_tooltip("1"),
            lang.crashed(&1),
            lang.stopped("1"),
            lang.port_error(7000, &1),
            lang.identity_error(std::path::Path::new("1"), &1),
            lang.unknown_mdns(Some("1")),
            lang.unknown_decoder(Some("1")),
            lang.unknown_arg("1"),
            lang.discovery_error("1"),
            lang.internal_error("1"),
        ]);
        all
    }

    #[test]
    fn text_is_present_and_in_the_right_alphabet() {
        for text in samples(Lang::En) {
            assert!(!text.trim().is_empty());
            assert!(
                !text.chars().any(|c| ('\u{400}'..='\u{52f}').contains(&c)),
                "{text}"
            );
        }
        for text in samples(Lang::Ru) {
            assert!(!text.trim().is_empty());
            // В исходных подписях есть клавиша T, названия протоколов,
            // ключи командной строки и отладочное представление Option.
            let mut rest = text.clone();
            for name in [
                "RepeatMyScreen",
                "iPhone",
                "AirPlay",
                "Windows",
                "F11",
                "Esc",
                "--mdns windows",
                "--name",
                "mDNS",
                "TCP",
                "Some",
                "клавиша T",
            ] {
                rest = rest.replace(name, "");
            }
            assert!(!rest.chars().any(|c| c.is_ascii_alphabetic()), "{text}");
        }
    }

    #[test]
    fn original_russian_texts_are_unchanged() {
        // Строки версии 1.0.2 с подстановкой единицы вместо имени или ошибки.
        let actual = samples(Lang::Ru);
        for original in include_str!("ru-1.0.2.txt").lines() {
            assert!(
                actual.contains(&original.replace("\\n", "\n")),
                "{original}"
            );
        }
    }
}
