// Без консоли: программа – окно. Из командной строки журнал всё равно
// виден (консоль родителя подключается в `main`).
#![cfg_attr(windows, windows_subsystem = "windows")]

//! RepeatMyScreen. Объявляет ПК в сети как приёмник AirPlay, проходит с телефоном
//! сопряжение и FairPlay, принимает видео и звук, показывает картинку в окне и
//! играет звук в такт с ней.
//!
//! Запуск: `repeatmyscreen [--name "Мой ПК"] [--decoder auto|hardware|software] [--fullscreen]
//! [--on-top] [--hidden] [--no-window] [--no-audio] [--low-latency]
//! [--mdns windows|mdns-sd] [--capture] [--dump-video] [--dump-audio]`.
//! Настройки из окна хранятся в `config.toml` (см. [`config`]); ключи
//! командной строки действуют только на этот запуск.
//! Журнал: `%APPDATA%\RepeatMyScreen\logs\repeatmyscreen.log`; подробнее – `RUST_LOG=debug`.

mod config;
#[cfg(not(windows))]
mod ffmpeg_dec;
mod sound;
#[cfg(windows)]
mod tray;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use viewer::i18n::Lang;

use discovery::txt::DEFAULT_PORT;
use discovery::{Advertiser, DeviceIdentity, MdnsSdAdvertiser, PinMode, ServiceInfo};

// Обработчик паники может сработать в любом потоке, в том числе
// во время сохранения настроек. Ему нельзя брать блокировку.
static RUSSIAN: AtomicBool = AtomicBool::new(false);

fn current_lang() -> Lang {
    if RUSSIAN.load(Ordering::Relaxed) {
        Lang::Ru
    } else {
        Lang::En
    }
}

fn set_lang(lang: Lang) {
    RUSSIAN.store(lang == Lang::Ru, Ordering::Relaxed);
}

/// Имя программы: мьютекс одного экземпляра, автозапуск.
#[cfg_attr(not(windows), allow(dead_code))]
const APP: &str = "RepeatMyScreen";
/// Предел длины имени ПК (байты UTF-8): метка DNS вместе с префиксом RAOP.
const MAX_NAME_BYTES: usize = discovery::txt::MAX_NAME_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Windows,
    MdnsSd,
}

#[derive(Debug)]
struct Args {
    name: Option<String>,
    hidden: bool,
    backend: Backend,
    capture: bool,
    dump_video: bool,
    window: bool,
    decoder: DecoderChoice,
    fullscreen: bool,
    on_top: bool,
    audio: bool,
    dump_audio: bool,
    low_latency: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderChoice {
    Auto,
    Hardware,
    Software,
}

const USAGE_RU: &str =
    "repeatmyscreen [--name ИМЯ] [--decoder auto|hardware|software] [--fullscreen] [--on-top]\n\
          [--hidden] [--no-window] [--no-audio] [--low-latency] [--mdns windows|mdns-sd]\n\
          [--capture] [--dump-video] [--dump-audio]\n\
  --name        имя ПК в «Повторе экрана» на этот запуск (обычно меняют в окне)\n\
  --decoder     декодер видео: auto (видеокарта, если получится), hardware, software\n\
  --fullscreen  открывать окно на весь экран (F11 – переключить)\n\
  --on-top      окно поверх всех окон (T – переключить)\n\
  --hidden      не показывать окно при запуске, ждать в трее\n\
  --no-window   без окна: только приём (для проверки)\n\
  --no-audio    без звука\n\
  --low-latency показывать кадры сразу, не по меткам: картинка быстрее,\n\
                но звук может расходиться с ней, когда Wi-Fi неровный\n\
  --capture     записывать RTSP-сессии в папку captures рядом с данными программы\n\
  --dump-video  сохранять видео в файлы .h264 туда же (смотреть в VLC или ffplay)\n\
  --dump-audio  сохранять сыгранный звук в файлы .wav туда же";

const USAGE_EN: &str =
    "repeatmyscreen [--name NAME] [--decoder auto|hardware|software] [--fullscreen] [--on-top]\n\
          [--hidden] [--no-window] [--no-audio] [--low-latency] [--mdns windows|mdns-sd]\n\
          [--capture] [--dump-video] [--dump-audio]\n\
  --name        PC name in Screen Mirroring for this run (usually changed in the window)\n\
  --decoder     video decoder: auto (graphics card if possible), hardware, software\n\
  --fullscreen  open the window in full screen (F11 toggles)\n\
  --on-top      keep the window on top (T toggles)\n\
  --hidden      don't show the window at startup, wait in the tray\n\
  --no-window   no window: receive only (for testing)\n\
  --no-audio    no sound\n\
  --low-latency show frames as soon as they arrive, not by timestamps: faster\n\
                picture, but sound may drift from it on an uneven Wi-Fi\n\
  --capture     record RTSP sessions to the captures folder next to the app data\n\
  --dump-video  save video to .h264 files in the same place (open in VLC or ffplay)\n\
  --dump-audio  save played sound to .wav files in the same place";

fn usage(lang: Lang) -> &'static str {
    match lang {
        Lang::Ru => USAGE_RU,
        Lang::En => USAGE_EN,
    }
}

fn parse_args(
    lang: impl Fn() -> Lang,
    mut it: impl Iterator<Item = String>,
) -> Result<Args, String> {
    let mut args = Args {
        name: None,
        hidden: false,
        backend: if cfg!(windows) {
            Backend::Windows
        } else {
            Backend::MdnsSd
        },
        capture: false,
        dump_video: false,
        window: true,
        decoder: DecoderChoice::Auto,
        fullscreen: false,
        on_top: false,
        audio: true,
        dump_audio: false,
        low_latency: false,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => args.name = Some(it.next().ok_or_else(|| lang().texts().missing_name)?),
            "--hidden" => args.hidden = true,
            "--mdns" => {
                args.backend = match it.next().as_deref() {
                    Some("windows") => Backend::Windows,
                    Some("mdns-sd") => Backend::MdnsSd,
                    other => return Err(lang().unknown_mdns(other)),
                }
            }
            "--capture" => args.capture = true,
            "--dump-video" => args.dump_video = true,
            "--no-window" => args.window = false,
            "--no-audio" => args.audio = false,
            "--dump-audio" => args.dump_audio = true,
            "--low-latency" => args.low_latency = true,
            "--fullscreen" => args.fullscreen = true,
            "--on-top" => args.on_top = true,
            "--decoder" => {
                args.decoder = match it.next().as_deref() {
                    Some("auto") => DecoderChoice::Auto,
                    Some("hardware") => DecoderChoice::Hardware,
                    Some("software") => DecoderChoice::Software,
                    other => return Err(lang().unknown_decoder(other)),
                }
            }
            "-h" | "--help" => return Err(usage(lang()).to_owned()),
            other => {
                let lang = lang();
                return Err(format!("{}\n{}", lang.unknown_arg(other), usage(lang)));
            }
        }
    }
    Ok(args)
}

/// Журнал программы: пишется всегда, прошлый запуск – в `repeatmyscreen.prev.log`.
fn log_path(dir: &std::path::Path) -> PathBuf {
    dir.join("logs").join("repeatmyscreen.log")
}

/// Открывает файл журнала заново; прошлый сохраняется рядом.
fn open_log(dir: &std::path::Path) -> Option<std::fs::File> {
    let path = log_path(dir);
    std::fs::create_dir_all(path.parent()?).ok()?;
    let _ = std::fs::rename(&path, path.with_extension("prev.log"));
    std::fs::File::create(&path).ok()
}

/// Ключи телефонов, сопряжённых по коду.
const PAIRED_FILE: &str = "paired-phones.txt";

/// Прежнее имя программы: её папка данных и строка автозапуска переносятся.
const OLD_APP: &str = "AirMirror";

/// Переносит данные прежней версии (`%APPDATA%\AirMirror`): идентичность ПК,
/// настройки, журналы. Без идентичности iPhone увидел бы ПК как новый.
fn migrate_old_data() {
    let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) else {
        return;
    };
    let (old, new) = (appdata.join(OLD_APP), data_dir());
    if !old.is_dir() || new.exists() {
        return;
    }
    if std::fs::rename(&old, &new).is_ok() {
        return;
    }
    // Папка занята (например, открыт журнал) – копируем верхний уровень.
    let _ = std::fs::create_dir_all(&new);
    if let Ok(entries) = std::fs::read_dir(&old) {
        for e in entries.flatten() {
            if e.path().is_file() {
                let _ = std::fs::copy(e.path(), new.join(e.file_name()));
            }
        }
    }
}

/// Строка автозапуска прежней версии заменяется строкой этой программы.
#[cfg(windows)]
fn migrate_old_autostart() {
    if mirror_win::autostart::command(OLD_APP).is_none() {
        return;
    }
    let _ = mirror_win::autostart::set(OLD_APP, None);
    if mirror_win::autostart::command(APP).is_none() {
        match autostart_command().map(|c| mirror_win::autostart::set(APP, Some(&c))) {
            Some(Ok(())) => tracing::info!("автозапуск перенесён со старого имени"),
            Some(Err(e)) => tracing::warn!("автозапуск не перенесён: {e}"),
            None => {}
        }
    }
}

fn data_dir() -> PathBuf {
    // На Windows – %APPDATA%\RepeatMyScreen, в остальных ОС – для отладки.
    std::env::var_os("APPDATA")
        .map(|p| PathBuf::from(p).join("RepeatMyScreen"))
        .unwrap_or_else(|| PathBuf::from(".repeatmyscreen"))
}

fn mdns_sd(id: &DeviceIdentity) -> Result<Box<dyn Advertiser>, String> {
    let host = format!("repeatmyscreen-{}", id.raop_prefix().to_lowercase());
    Ok(Box::new(
        MdnsSdAdvertiser::new(&host).map_err(|e| e.to_string())?,
    ))
}

fn make_advertiser(backend: Backend, id: &DeviceIdentity) -> Result<Box<dyn Advertiser>, Failure> {
    match backend {
        Backend::MdnsSd => mdns_sd(id).map_err(Failure::discovery),
        #[cfg(windows)]
        Backend::Windows => match mirror_win::dnssd::WindowsDnsSdAdvertiser::new() {
            Ok(a) => Ok(Box::new(a)),
            Err(e) => {
                tracing::warn!("Windows DNS-SD недоступен ({e}), переключаюсь на mdns-sd");
                mdns_sd(id).map_err(Failure::discovery)
            }
        },
        #[cfg(not(windows))]
        Backend::Windows => Err(Failure::localized(|l| l.texts().windows_only.into())),
    }
}

/// Декодер под Windows: Media Foundation. На других ОС окна с видео нет.
fn decoder_factory(choice: DecoderChoice) -> Option<viewer::DecoderFactory> {
    #[cfg(windows)]
    {
        use mirror_win::decoder::{DecoderMode, MfDecoder};
        let mode = match choice {
            DecoderChoice::Auto => DecoderMode::Auto,
            DecoderChoice::Hardware => DecoderMode::Hardware,
            DecoderChoice::Software => DecoderMode::Software,
        };
        Some(Box::new(move |sps| {
            MfDecoder::create(sps, mode).map(|d| Box::new(d) as Box<dyn viewer::Decoder>)
        }))
    }
    #[cfg(not(windows))]
    {
        // Вне Windows – только для разработки: внешний ffmpeg, если он установлен.
        let _ = choice;
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            tracing::warn!("декодер видео есть только в Windows – окна не будет");
            return None;
        }
        tracing::warn!("вне Windows декодирую через ffmpeg – только для разработки");
        Some(Box::new(|sps| {
            ffmpeg_dec::FfmpegDecoder::create(sps).map(|d| Box::new(d) as Box<dyn viewer::Decoder>)
        }))
    }
}

/// Командная строка запуска вместе с Windows: эта же программа, в трее.
#[cfg(windows)]
fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --hidden", exe.display()))
}

/// Включён ли запуск вместе с Windows. Если программу перенесли в другую
/// папку, строка запуска поправляется.
fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        let Some(current) = mirror_win::autostart::command(APP) else {
            return false;
        };
        if let Some(cmd) = autostart_command().filter(|c| *c != current) {
            if let Err(e) = mirror_win::autostart::set(APP, Some(&cmd)) {
                tracing::warn!("строка автозапуска не обновлена: {e}");
            }
        }
        true
    }
    #[cfg(not(windows))]
    false
}

fn set_autostart(on: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let cmd = if on {
            Some(autostart_command().ok_or("путь к программе неизвестен")?)
        } else {
            None
        };
        mirror_win::autostart::set(APP, cmd.as_deref())
    }
    #[cfg(not(windows))]
    {
        let _ = on;
        Err("автозапуск есть только в Windows".into())
    }
}

/// Открывает файл программой, которая для него выбрана в системе.
fn open_file(path: &std::path::Path) {
    let opener = if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(opener).arg(path).spawn() {
        tracing::warn!("{} не открылся: {e}", path.display());
    }
}

/// Как ПК объявлен в сети: имя и нужен ли код.
#[derive(Debug, Clone, PartialEq)]
struct Advert {
    name: String,
    pin: bool,
}

/// Что окно просит у программы.
struct AppHost {
    dir: PathBuf,
    config: std::cell::RefCell<config::Config>,
    kick: tokio::sync::watch::Sender<u64>,
    quit: tokio::sync::watch::Sender<bool>,
    advert: tokio::sync::watch::Sender<Advert>,
    access: Arc<rtsp::Access>,
    #[cfg(windows)]
    tray: Option<tray::Tray>,
}

impl viewer::window::Host for AppHost {
    fn disconnect(&self) {
        // Окно повтора закрыли – отключаем телефон, повтор на нём остановится.
        self.kick.send_modify(|n| *n += 1);
    }

    fn quit(&self) {
        let _ = self.quit.send(true);
    }

    fn settings_changed(&self, s: &mut viewer::home::Settings) {
        if s.autostart != autostart_enabled() {
            match set_autostart(s.autostart) {
                Ok(()) => tracing::info!(on = s.autostart, "запуск вместе с Windows"),
                Err(e) => {
                    tracing::warn!("автозапуск не изменён: {e}");
                    s.autostart = !s.autostart;
                }
            }
        }
        let mut c = self.config.borrow_mut();
        // Смена языка не должна записывать временное имя из --name в файл.
        let renamed = self.advert.borrow().name != s.name;
        if renamed {
            tracing::info!(
                "ПК переименован: «{}» → «{}»",
                self.advert.borrow().name,
                s.name
            );
        }
        if c.language != s.language || renamed {
            set_lang(s.lang());
            #[cfg(windows)]
            if let Some(t) = &self.tray {
                t.update(s.lang(), &s.name);
            }
        }
        if c.pin != s.pin {
            tracing::info!(on = s.pin, "код при подключении");
            self.access.set_required(s.pin);
        }
        let advert = Advert {
            name: s.name.clone(),
            pin: s.pin,
        };
        self.advert.send_if_modified(|a| {
            let changed = *a != advert;
            *a = advert;
            changed
        });
        let new = config::Config {
            language: s.language,
            name: if renamed {
                s.name.clone()
            } else {
                c.name.clone()
            },
            on_top: s.on_top,
            fullscreen: s.fullscreen,
            close_to_tray: s.close_to_tray,
            pin: s.pin,
            audio_offset_ms: s.audio_offset_ms,
        };
        if *c != new {
            *c = new;
            if let Err(e) = config::save(&self.dir, &c) {
                tracing::warn!("настройки не сохранены: {e}");
            }
        }
    }

    fn open_log(&self) {
        open_file(&log_path(&self.dir));
    }

    fn forget_phones(&self) {
        tracing::info!(
            count = self.access.trusted_count(),
            "сопряжённые телефоны забыты – каждый снова спросит код"
        );
        self.access.forget_all();
    }
}

// Диагностика для журнала остаётся прежней. В окне на английском
// вместо внутренних ошибок библиотек показываем причину и что делать.
struct Failure {
    log: String,
    english: String,
}

impl Failure {
    fn localized(message: impl Fn(Lang) -> String) -> Self {
        Self {
            log: message(Lang::Ru),
            english: message(Lang::En),
        }
    }

    fn discovery(log: String) -> Self {
        Self::localized(|lang| lang.discovery_error(&log))
    }
}

impl From<String> for Failure {
    fn from(log: String) -> Self {
        Self::localized(|lang| lang.internal_error(&log))
    }
}

fn run(args: Args, mut cfg: config::Config) -> Result<(), Failure> {
    let dir = data_dir();
    #[cfg(windows)]
    migrate_old_autostart();
    let id = DeviceIdentity::load_or_create(&dir)
        .map_err(|e| Failure::localized(|l| l.identity_error(&dir, &e)))?;
    tracing::info!(device_id = %id.device_id(), dir = %dir.display(), "идентичность загружена");

    let system_lang = config::system_language();
    let fallback = cfg.language.resolve(system_lang).texts().pc.to_owned();
    cfg.name = viewer::home::clean_name(&cfg.name, MAX_NAME_BYTES).unwrap_or(fallback);
    // Файл пишем сразу: иначе при следующем запуске новая установка
    // выглядела бы как обновление с версии, где файла ещё не было.
    if !config::path(&dir).exists() {
        if let Err(e) = config::save(&dir, &cfg) {
            tracing::warn!("настройки не сохранены: {e}");
        }
    }
    // Ключи командной строки – только на этот запуск, в файл не пишутся.
    let name = args
        .name
        .as_deref()
        .and_then(|n| viewer::home::clean_name(n, MAX_NAME_BYTES))
        .unwrap_or_else(|| cfg.name.clone());

    let (kick_tx, kick_rx) = tokio::sync::watch::channel(0u64);
    // Выход из окна или трея: сервер останавливается так же, как по Ctrl+C.
    let (quit_tx, quit_rx) = tokio::sync::watch::channel(false);
    let (advert_tx, advert_rx) = tokio::sync::watch::channel(Advert {
        name: name.clone(),
        pin: cfg.pin,
    });

    // Общие часы: окно отмечает показ кадров, звук подстраивается под них.
    let clock = Arc::new(stream::AvClock::new());
    clock.set_pacing(!args.low_latency);
    clock.adjust_user_offset_ms(cfg.audio_offset_ms);
    let audio = args.audio.then(|| {
        rtsp::SharedAudioSink(sound::Sound::spawn(
            clock.clone(),
            args.dump_audio.then(|| dir.join("captures")),
        ))
    });
    if audio.is_none() {
        tracing::info!("звук выключен (--no-audio)");
    }

    // Окно: цикл событий обязан жить в главном потоке, сервер уходит в свой.
    let event_loop = if args.window {
        match viewer::window::event_loop() {
            Ok(el) => Some(el),
            Err(e) => {
                tracing::warn!("окно недоступно ({e}) – работаю без него");
                None
            }
        }
    } else {
        None
    };
    let Some(event_loop) = event_loop else {
        let access = Arc::new(rtsp::Access::new(
            cfg.pin,
            Some(dir.join(PAIRED_FILE)),
            Box::new(|pin, _| {
                if let Some(pin) = pin {
                    tracing::info!("код для телефона: {pin}");
                }
            }),
        ));
        return serve(
            args, dir, id, None, audio, access, kick_rx, quit_rx, advert_rx,
        );
    };
    let slot = viewer::FrameSlot::default();
    // Без декодера окно всё равно есть: главный экран и настройки.
    let sink = decoder_factory(args.decoder).map(|factory| {
        rtsp::SharedSink(viewer::VideoBridge::spawn(
            factory,
            slot.clone(),
            viewer::window::notifier(event_loop.create_proxy()),
            audio.is_some().then(|| clock.clone()),
        ))
    });

    // Второй запуск просит показать окно.
    #[cfg(windows)]
    let _show_listener = {
        let notify = viewer::window::notifier(event_loop.create_proxy());
        mirror_win::instance::listen_show(APP, move || notify(viewer::UiEvent::ShowWindow))
    };
    // Значок в трее: создаётся в главном потоке, где крутится цикл событий окна.
    #[cfg(windows)]
    let tray = {
        let notify = viewer::window::notifier(event_loop.create_proxy());
        let quit = quit_tx.clone();
        tray::create(
            cfg.language.resolve(system_lang),
            &name,
            tray::Actions {
                notify: Box::new(notify),
                quit: Box::new(move || {
                    let _ = quit.send(true);
                }),
                log_file: log_path(&dir),
            },
        )
        .map_err(|e| tracing::warn!("значок в трее не создан: {e}"))
        .ok()
    };
    #[cfg(windows)]
    let has_tray = tray.is_some();
    #[cfg(not(windows))]
    let has_tray = false;

    let mut options = viewer::ViewerOptions {
        settings: viewer::home::Settings {
            language: cfg.language,
            system_lang,
            name,
            on_top: cfg.on_top || args.on_top,
            fullscreen: cfg.fullscreen || args.fullscreen,
            close_to_tray: cfg.close_to_tray,
            pin: cfg.pin,
            autostart: autostart_enabled(),
            audio_offset_ms: clock.user_offset_ms(),
        },
        features: viewer::home::Features {
            tray: has_tray,
            autostart: cfg!(windows),
            audio: audio.is_some(),
        },
        max_name_bytes: MAX_NAME_BYTES,
        // Без трея спрятанное окно не вернуть.
        start_hidden: args.hidden && has_tray,
        clock: audio.is_some().then_some(clock),
        pin_code: None,
    };
    // Код для телефона показывается в окне.
    let access = {
        let notify = viewer::window::notifier(event_loop.create_proxy());
        Arc::new(rtsp::Access::new(
            cfg.pin,
            Some(dir.join(PAIRED_FILE)),
            Box::new(move |pin, raise| notify(viewer::UiEvent::Pin { code: pin, raise })),
        ))
    };
    options.pin_code = access.current_code();
    let host = AppHost {
        dir: dir.clone(),
        config: std::cell::RefCell::new(cfg),
        kick: kick_tx,
        quit: quit_tx,
        advert: advert_tx,
        access: access.clone(),
        #[cfg(windows)]
        tray,
    };

    let shutdown = viewer::window::notifier(event_loop.create_proxy());
    let server = std::thread::Builder::new()
        .name("server".into())
        .spawn(move || {
            let res = serve(
                args, dir, id, sink, audio, access, kick_rx, quit_rx, advert_rx,
            );
            shutdown(viewer::UiEvent::Shutdown);
            res
        })
        .map_err(|e| e.to_string())?;
    viewer::window::run(event_loop, slot, options, host)?;
    server
        .join()
        .map_err(|_| Failure::localized(|l| l.texts().server_crash.to_owned()))?
}

/// Объявляет обе службы под именем `name`. Если системный DNS-SD отказал на
/// первой же службе, переходит на mdns-sd целиком.
fn advertise(
    adv: &mut Box<dyn Advertiser>,
    id: &DeviceIdentity,
    advert: &Advert,
) -> Result<Vec<discovery::Registration>, String> {
    let (name, pin) = (
        advert.name.as_str(),
        if advert.pin {
            PinMode::OnscreenPin
        } else {
            PinMode::None
        },
    );
    let services = [
        ServiceInfo::airplay(id, name, DEFAULT_PORT, pin),
        ServiceInfo::raop(id, name, DEFAULT_PORT, pin),
    ];
    let mut regs = Vec::new();
    for s in &services {
        match adv.register(s) {
            Ok(r) => regs.push(r),
            Err(e) if regs.is_empty() && adv.backend() != "mdns-sd" => {
                tracing::warn!("{e}; переключаюсь на mdns-sd");
                *adv = mdns_sd(id)?;
                regs.push(adv.register(s).map_err(|e| e.to_string())?);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    tracing::info!(name = %services[0].instance_name, backend = adv.backend(), pin = advert.pin,
        "ПК виден в «Повторе экрана»");
    Ok(regs)
}

/// Адреса ПК в локальных сетях (без петлевых), по порядку.
fn local_addresses() -> Vec<std::net::IpAddr> {
    let mut v: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Как часто проверять, не сменилась ли сеть ПК.
const NETWORK_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Сервер: порт, объявление в сети, приём до выхода.
#[allow(clippy::too_many_arguments)]
fn serve(
    args: Args,
    dir: PathBuf,
    id: DeviceIdentity,
    sink: Option<rtsp::SharedSink>,
    audio: Option<rtsp::SharedAudioSink>,
    access: Arc<rtsp::Access>,
    disconnect: tokio::sync::watch::Receiver<u64>,
    mut quit: tokio::sync::watch::Receiver<bool>,
    mut adverts: tokio::sync::watch::Receiver<Advert>,
) -> Result<(), Failure> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("tokio: {e}"))?;

    // Сначала занимаем порт: объявлять службу без работающего сервера бессмысленно.
    let listeners = runtime
        .block_on(async { rtsp::bind(DEFAULT_PORT) })
        .map_err(|e| Failure::localized(|l| l.port_error(DEFAULT_PORT, &e)))?;
    tracing::info!("RTSP-сервер слушает порт {DEFAULT_PORT}");

    let advert = adverts.borrow_and_update().clone();
    let mut adv = make_advertiser(args.backend, &id)?;
    let mut regs = advertise(&mut adv, &id, &advert).map_err(Failure::discovery)?;
    let name = advert.name;

    let receiver = Arc::new(rtsp::Receiver::new(
        id.clone(),
        rtsp::ReceiverConfig {
            name,
            port: DEFAULT_PORT,
            video_dump_dir: args.dump_video.then(|| dir.join("captures")),
            video_sink: sink,
            audio_sink: audio,
            access,
            ..Default::default()
        },
    ));
    let config = rtsp::ServerConfig {
        capture_dir: args.capture.then(|| dir.join("captures")),
        disconnect: Some(disconnect),
        ..Default::default()
    };
    if let Some(d) = &config.capture_dir {
        tracing::info!(dir = %d.display(), "сессии записываются");
    }
    let quit = async move {
        // Канал закрыт (окна и трея нет) – выходим только по Ctrl+C.
        if quit.wait_for(|q| *q).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let server = rtsp::serve(listeners, receiver.clone(), config, async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = quit => {}
        }
    });
    runtime.block_on(async {
        tokio::pin!(server);
        let mut open = true;
        let mut addrs = local_addresses();
        let mut check = tokio::time::interval(NETWORK_CHECK);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = &mut server => break,
                _ = check.tick() => {
                    // Wi-Fi пропал, вернулся или сменился: объявляемся заново, иначе
                    // телефоны могут не увидеть ПК до перезапуска программы.
                    let now = local_addresses();
                    if now == addrs {
                        continue;
                    }
                    let lost = now.is_empty();
                    addrs = now;
                    if lost {
                        tracing::warn!("сеть пропала – жду, когда вернётся");
                        continue;
                    }
                    tracing::info!(?addrs, "сеть изменилась – объявляюсь заново");
                    let advert = adverts.borrow().clone();
                    regs.clear();
                    match advertise(&mut adv, &id, &advert) {
                        Ok(r) => regs = r,
                        Err(e) => tracing::error!("ПК не объявлен заново: {e}"),
                    }
                }
                changed = adverts.changed(), if open => {
                    if changed.is_err() {
                        open = false;
                        continue;
                    }
                    // Переименовали или включили код: объявляемся заново.
                    let advert = adverts.borrow_and_update().clone();
                    regs.clear();
                    receiver.set_name(&advert.name);
                    match advertise(&mut adv, &id, &advert) {
                        Ok(r) => regs = r,
                        Err(e) => tracing::error!("ПК не объявлен заново: {e}"),
                    }
                }
            }
        }
    });

    tracing::info!("снимаю объявление");
    drop(regs);
    // Дать обратным вызовам и демону mdns-sd отправить «прощальные» пакеты.
    std::thread::sleep(std::time::Duration::from_millis(500));
    Ok(())
}

/// Сообщение для человека: окошком (консоли у программы обычно нет) и в консоль.
fn tell(text: &str, error: bool) {
    eprintln!("{text}");
    #[cfg(windows)]
    if error {
        mirror_win::instance::error(APP, text);
    } else {
        mirror_win::instance::message(APP, text);
    }
    #[cfg(not(windows))]
    let _ = error;
}

fn main() {
    // Запустили из командной строки – журнал и подсказки идут в неё.
    #[cfg(windows)]
    let console = mirror_win::console::attach_parent();
    #[cfg(not(windows))]
    let console = true;

    // До переноса данных и открытия журнала читаем файл только для сообщений.
    let early_lang = || {
        config::load(&data_dir())
            .language
            .resolve(config::system_language())
    };
    let args = match parse_args(early_lang, std::env::args().skip(1)) {
        Ok(a) => a,
        Err(msg) => {
            tell(&msg, false);
            std::process::exit(2);
        }
    };
    // Второй экземпляр занял бы те же порты: он только показывает окно первого.
    // Проверяем до журнала, чтобы не затереть журнал работающей программы.
    #[cfg(windows)]
    let _single = match mirror_win::instance::acquire(APP) {
        Some(guard) => guard,
        None => {
            if !mirror_win::instance::signal_show(APP) {
                tell(early_lang().texts().already_running, false);
            }
            return;
        }
    };

    // Цвет – только в консоли, которая его понимает; в файл пишем без кодов.
    let ansi = console && std::io::IsTerminal::is_terminal(&std::io::stdout()) && {
        #[cfg(windows)]
        {
            mirror_win::console::enable_ansi()
        }
        #[cfg(not(windows))]
        {
            true
        }
    };
    migrate_old_data();
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let file = open_log(&data_dir()).map(|f| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
    });
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "info,mdns_sd=warn,wgpu_core=warn,wgpu_hal=warn,naga=warn,tray_icon=warn".into()
            }),
        )
        .with(console.then(|| tracing_subscriber::fmt::layer().with_ansi(ansi)))
        .with(file)
        .init();
    let cfg = config::load(&data_dir());
    set_lang(cfg.language.resolve(config::system_language()));
    // Без консоли сообщение о падении иначе не увидеть: пишем его в журнал
    // (с местом в коде) и показываем окном.
    std::panic::set_hook(Box::new(|info| {
        let trace = std::backtrace::Backtrace::force_capture();
        tracing::error!("программа упала: {info}\n{trace}");
        tell(&current_lang().crashed(info), true);
    }));

    if let Err(e) = run(args, cfg) {
        tracing::error!("{}", e.log);
        let lang = current_lang();
        let reason = match lang {
            Lang::Ru => e.log,
            Lang::En => e.english,
        };
        tell(&lang.stopped(&reason), true);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Версия в сведениях о файле (Свойства → Подробно) та же, что у программы.
    #[test]
    fn file_version_matches() {
        let rc = include_str!("../repeatmyscreen.rc");
        let v = env!("CARGO_PKG_VERSION");
        assert!(
            rc.contains(&format!("\"FileVersion\", \"{v}\"")),
            "FileVersion ≠ {v}"
        );
        assert!(
            rc.contains(&format!("\"ProductVersion\", \"{v}\"")),
            "ProductVersion ≠ {v}"
        );
        let num = format!("{},0", v.replace('.', ","));
        assert!(
            rc.contains(&format!("FILEVERSION {num}")),
            "FILEVERSION ≠ {num}"
        );
    }

    fn parse(v: &[&str]) -> Result<Args, String> {
        parse_args(|| Lang::Ru, v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn help_follows_language() {
        let cyrillic = |t: &str| t.chars().any(|c| ('\u{400}'..='\u{52f}').contains(&c));
        let help = |lang| parse_args(move || lang, ["--help".to_owned()].into_iter()).err();
        assert!(cyrillic(&help(Lang::Ru).unwrap()));
        assert!(!cyrillic(&help(Lang::En).unwrap()));
        let bad = parse_args(|| Lang::En, ["--bad".to_owned()].into_iter())
            .err()
            .unwrap();
        assert!(bad.starts_with("Unknown argument “--bad”\n"));
        assert!(!cyrillic(&bad));
        // Ключи в обеих справках одни и те же.
        let keys = |t: &str| -> Vec<String> {
            t.split_whitespace()
                .filter(|w| w.starts_with("--"))
                .map(|w| w.trim_matches(|c| c == '[' || c == ']').to_owned())
                .collect()
        };
        assert_eq!(keys(USAGE_RU), keys(USAGE_EN));
    }

    #[test]
    fn parses_args() {
        let a = parse(&["--name", "Кухня", "--mdns", "mdns-sd"]).unwrap();
        assert_eq!(a.name.as_deref(), Some("Кухня"));
        assert!(!a.hidden && parse(&["--hidden"]).unwrap().hidden);
        assert_eq!(parse(&[]).unwrap().name, None);
        assert_eq!(a.backend, Backend::MdnsSd);
        assert!(!a.capture);
        assert!(parse(&["--capture"]).unwrap().capture);
        assert!(parse(&["--dump-video"]).unwrap().dump_video);
        assert!(!a.dump_video);
        assert!(a.window);
        assert_eq!(a.decoder, DecoderChoice::Auto);
        let b = parse(&[
            "--decoder",
            "software",
            "--no-window",
            "--fullscreen",
            "--on-top",
        ])
        .unwrap();
        assert_eq!(b.decoder, DecoderChoice::Software);
        assert!(!b.window && b.fullscreen && b.on_top);
        assert!(a.audio && !a.dump_audio);
        let c = parse(&["--no-audio", "--dump-audio", "--low-latency"]).unwrap();
        assert!(!c.audio && c.dump_audio && c.low_latency && !a.low_latency);
        assert!(parse(&["--decoder", "gpu"]).is_err());
        assert!(parse(&["--mdns", "bonjour"]).is_err());
        assert!(parse(&["--name"]).is_err());
        assert!(parse(&["--wat"]).is_err());
    }
}
