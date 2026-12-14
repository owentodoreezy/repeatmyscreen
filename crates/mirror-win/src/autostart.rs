//! Запуск вместе с Windows: строка в
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn string_buffer(bytes: u32) -> Vec<u16> {
    vec![0u16; (bytes as usize).div_ceil(2)]
}

/// Строка автозапуска для `name`, если она есть.
pub fn command(name: &str) -> Option<String> {
    let (key, value) = (HSTRING::from(RUN), HSTRING::from(name));
    let mut size = 0u32;
    // SAFETY: обе строки с завершающим нулём живы. Без буфера API пишет только размер.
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
    let mut buf = string_buffer(size);
    // SAFETY: буфер вмещает size байт даже при нечётной длине, строки ещё живы.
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
            // SAFETY: строки и данные неизменны до возврата, длина REG_SZ в байтах с нулём.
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
        // SAFETY: оба указателя на строки с завершающим нулём живы до возврата.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_buffer_covers_reported_byte_count() {
        for size in 2..=17 {
            let buf = string_buffer(size);
            assert!(std::mem::size_of_val(buf.as_slice()) >= size as usize);
        }
    }
}
