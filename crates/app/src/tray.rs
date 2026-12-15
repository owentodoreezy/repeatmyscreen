//! Значок в трее (Windows): белая бабочка и меню «Показать окно», «Настройки»,
//! «Открыть журнал», «Выход». Двойной щелчок – показать окно.
//!
//! Значок живёт в главном потоке: его сообщения разбирает цикл событий окна.

use std::path::PathBuf;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use viewer::i18n::Lang;
use viewer::UiEvent;

pub struct Tray {
    icon: TrayIcon,
    show: MenuItem,
    settings: MenuItem,
    log: MenuItem,
    quit: MenuItem,
}

impl Tray {
    pub fn update(&self, lang: Lang, name: &str) {
        let t = lang.texts();
        self.show.set_text(t.show);
        self.settings.set_text(t.settings);
        self.log.set_text(t.log);
        self.quit.set_text(t.quit);
        if let Err(e) = self.icon.set_tooltip(Some(lang.tray_tooltip(name))) {
            tracing::warn!("подсказка значка не обновлена: {e}");
        }
    }
}

/// Номер белой бабочки в ресурсах (repeatmyscreen.rc).
const TRAY_ICON: u16 = 2;

/// Что делать по пунктам меню.
pub struct Actions {
    /// Будит окно.
    pub notify: Box<dyn Fn(UiEvent) + Send + Sync>,
    /// Остановить сервер и выйти.
    pub quit: Box<dyn Fn() + Send + Sync>,
    pub log_file: PathBuf,
}

/// Создаёт значок. Держать, пока программа работает: удаление убирает его из трея.
pub fn create(lang: Lang, name: &str, actions: Actions) -> Result<Tray, String> {
    let t = lang.texts();
    let icon = Icon::from_resource(TRAY_ICON, None).map_err(|e| e.to_string())?;
    let show = MenuItem::new(t.show, true, None);
    let settings = MenuItem::new(t.settings, true, None);
    let log = MenuItem::new(t.log, true, None);
    let quit = MenuItem::new(t.quit, true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &show,
        &settings,
        &log,
        &PredefinedMenuItem::separator(),
        &quit,
    ])
    .map_err(|e| e.to_string())?;
    let tray = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip(lang.tray_tooltip(name))
        .with_menu(Box::new(menu))
        .build()
        .map_err(|e| e.to_string())?;

    let actions = std::sync::Arc::new(actions);
    let (show_id, settings_id) = (show.id().clone(), settings.id().clone());
    let (log_id, quit_id) = (log.id().clone(), quit.id().clone());
    let a = actions.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        if e.id == show_id {
            (a.notify)(UiEvent::ShowWindow);
        } else if e.id == settings_id {
            (a.notify)(UiEvent::ShowSettings);
        } else if e.id == log_id {
            crate::open_file(&a.log_file);
        } else if e.id == quit_id {
            tracing::info!("выход из меню в трее");
            (a.quit)();
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = e
        {
            (actions.notify)(UiEvent::ShowWindow);
        }
    }));
    Ok(Tray {
        icon: tray,
        show,
        settings,
        log,
        quit,
    })
}
