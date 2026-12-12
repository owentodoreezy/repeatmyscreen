//! Запуск вместе с Windows: строка в
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Строка автозапуска для `name`, если она есть.
pub fn command(name: &str) -> Option<String> {
    let (key, value) = (HSTRING::from(RUN), HSTRING::from(name));
    let mut size = 0u32;
    // Сначала узнаём размер, потом читаем.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; size as usize / 2];
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Включает автозапуск командой `command` или выключает (`None`).
pub fn set(name: &str, command: Option<&str>) -> Result<(), String> {
    let (key, value) = (HSTRING::from(RUN), HSTRING::from(name));
    let r = match command {
        Some(cmd) => {
            let data: Vec<u16> = cmd.encode_utf16().chain([0]).collect();
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(key.as_ptr()),
                    PCWSTR(value.as_ptr()),
                    REG_SZ.0,
                    Some(data.as_ptr().cast()),
                    (data.len() * 2) as u32,
                )
            }
        }
        None => match unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
            )
        } {
            ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
            r => r,
        },
    };
    if r == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(windows::core::Error::from(r.to_hresult()).message())
    }
}
