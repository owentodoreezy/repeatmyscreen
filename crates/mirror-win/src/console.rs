//! Консоль Windows: цветной журнал.

use windows::Win32::System::Console::{
    AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleMode, ATTACH_PARENT_PROCESS,
    CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
};

/// Включает в консоли обработку цветовых кодов ANSI. Старый `cmd.exe` без этого
/// печатает их как `←[2m`. Возвращает `false`, если включить не удалось:
/// тогда журнал надо писать без цвета.
pub fn enable_ansi() -> bool {
    // SAFETY: вызовы WinAPI с дескриптором стандартного вывода процесса.
    unsafe {
        let Ok(out) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return false;
        };
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(out, &mut mode).is_err() {
            return false;
        }
        mode.0 & ENABLE_VIRTUAL_TERMINAL_PROCESSING.0 != 0
            || SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
    }
}

/// Программа запущена без своей консоли (окно, а не консольное приложение).
/// Если её запустили из командной строки, журнал пойдёт в ту же консоль.
/// `true` – консоль подключена.
pub fn attach_parent() -> bool {
    // SAFETY: простой вызов WinAPI без указателей.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok()
}
