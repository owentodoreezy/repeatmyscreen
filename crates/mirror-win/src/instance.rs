//! Один экземпляр программы на пользователя: второй запуск занял бы те же
//! порты и объявил бы ПК в сети ещё раз. Вместо этого второй запуск будит
//! первый (именованное событие), и тот показывает своё окно.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MESSAGEBOX_STYLE,
};

/// Держит именованный мьютекс, пока жив.
pub struct SingleInstance(HANDLE);

// Описатель мьютекса можно закрыть из любого потока.
unsafe impl Send for SingleInstance {}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// `None` – программа уже запущена этим пользователем.
pub fn acquire(name: &str) -> Option<SingleInstance> {
    let name = HSTRING::from(format!("Local\\{name}"));
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstance(handle))
}

/// Ждёт в своём потоке, когда второй запуск попросит показать окно, и
/// вызывает `show`. Поток живёт до конца программы.
pub fn listen_show(name: &str, show: impl Fn() + Send + 'static) {
    let name = HSTRING::from(format!("Local\\{name}.show"));
    let Ok(event) = (unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) }) else {
        tracing::warn!("событие «показать окно» не создано");
        return;
    };
    // Описатель события годен в любом потоке; передаём как число.
    let raw = event.0 as usize;
    let spawned = std::thread::Builder::new()
        .name("show-window".into())
        .spawn(move || {
            let event = HANDLE(raw as *mut _);
            loop {
                let r = unsafe { WaitForSingleObject(event, INFINITE) };
                if r.0 != 0 {
                    break; // не WAIT_OBJECT_0: событие испорчено
                }
                show();
            }
        });
    if spawned.is_err() {
        unsafe {
            let _ = CloseHandle(event);
        }
    }
}

/// Просит уже запущенную программу показать окно. `false` – не вышло.
pub fn signal_show(name: &str) -> bool {
    let name = HSTRING::from(format!("Local\\{name}.show"));
    let Ok(event) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) })
    else {
        return false;
    };
    let ok = unsafe { SetEvent(event) }.is_ok();
    unsafe {
        let _ = CloseHandle(event);
    }
    ok
}

/// Окошко с сообщением (у программы нет консоли).
pub fn message(title: &str, text: &str) {
    message_box(title, text, MB_OK | MB_ICONINFORMATION);
}

/// Окошко с ошибкой.
pub fn error(title: &str, text: &str) {
    message_box(title, text, MB_OK | MB_ICONERROR);
}

fn message_box(title: &str, text: &str, flags: MESSAGEBOX_STYLE) {
    let (title, text) = (HSTRING::from(title), HSTRING::from(text));
    unsafe {
        MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), flags);
    }
}
