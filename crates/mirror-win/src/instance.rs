//! Один экземпляр программы на пользователя: второй запуск занял бы те же
//! порты и объявил бы ПК в сети ещё раз. Вместо этого второй запуск будит
//! первый (именованное событие), и тот показывает своё окно.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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

// SAFETY: мьютекс не захватываем, его единственный описатель можно закрыть из любого потока.
unsafe impl Send for SingleInstance {}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: этот описатель получен от CreateMutexW, других владельцев нет.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// `None` – программа уже запущена этим пользователем.
pub fn acquire(name: &str) -> Option<SingleInstance> {
    let name = HSTRING::from(format!("Local\\{name}"));
    // SAFETY: строка с завершающим нулём жива на время вызова.
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
    // SAFETY: читаем код последнего вызова в том же потоке.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: CreateMutexW открыл ещё один описатель, которым владеем только мы.
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstance(handle))
}

/// При выходе будит поток ожидания и закрывает событие после его завершения.
pub struct ShowListener {
    event: Arc<OwnedHandle>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ShowListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // SAFETY: событием владеем вместе с потоком, оно ещё открыто.
        if unsafe { SetEvent(HANDLE(self.event.as_raw_handle())) }.is_ok() {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

/// Пока жив слушатель, второй запуск может попросить показать окно.
pub fn listen_show(name: &str, show: impl Fn() + Send + 'static) -> Option<ShowListener> {
    let name = HSTRING::from(format!("Local\\{name}.show"));
    // SAFETY: имя живо до возврата из CreateEventW, свои атрибуты не передаём.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) }) else {
        tracing::warn!("событие «показать окно» не создано");
        return None;
    };
    // SAFETY: CreateEventW вернул новый открытый описатель, передаём владение один раз.
    let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) });
    let stop = Arc::new(AtomicBool::new(false));
    let (wait, stopping) = (event.clone(), stop.clone());
    let thread = std::thread::Builder::new()
        .name("show-window".into())
        .spawn(move || {
            loop {
                // SAFETY: wait владеет событием на всё время ожидания.
                let r = unsafe { WaitForSingleObject(HANDLE(wait.as_raw_handle()), INFINITE) };
                if r.0 != 0 || stopping.load(Ordering::Acquire) {
                    break;
                }
                show();
            }
        })
        .ok()?;
    Some(ShowListener {
        event,
        stop,
        thread: Some(thread),
    })
}

/// Просит уже запущенную программу показать окно. `false` – не вышло.
pub fn signal_show(name: &str) -> bool {
    let name = HSTRING::from(format!("Local\\{name}.show"));
    // SAFETY: строка с завершающим нулём жива до возврата из OpenEventW.
    let Ok(event) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) })
    else {
        return false;
    };
    // SAFETY: событие открыто с правом изменения состояния.
    let ok = unsafe { SetEvent(event) }.is_ok();
    // SAFETY: закрываем собственный описатель после последнего использования.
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
    // SAFETY: обе строки с завершающим нулём живы до закрытия диалога.
    unsafe {
        MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_stops_and_releases_named_event() {
        let name = format!("RepeatMyScreen-test-{}", std::process::id());
        let first = acquire(&name).unwrap();
        assert!(acquire(&name).is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        let listener = listen_show(&name, move || {
            let _ = tx.send(());
        });
        assert!(signal_show(&name));
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        drop(listener);
        assert!(!signal_show(&name));
        drop(first);
        assert!(acquire(&name).is_some());
    }
}
