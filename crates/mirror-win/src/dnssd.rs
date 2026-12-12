//! Объявление служб через DNS-SD API Windows (`DnsServiceRegister`,
//! Windows 10 1903+). Ответчик mDNS – системный, поэтому мы не занимаем
//! UDP 5353 и уживаемся с установленным Bonjour.
//!
//! Владение памятью:
//! - экземпляр службы (`DNS_SERVICE_INSTANCE`) создаём сами и держим в
//!   [`Context`] до конца снятия объявления;
//! - `Context` живёт в куче и передаётся в обратные вызовы; освобождает его
//!   обратный вызов `DnsServiceDeRegister`;
//! - если регистрация не ответила вовремя, `Context` намеренно не
//!   освобождаем: поздний обратный вызов не должен попасть в освобождённую память.

use std::ffi::c_void;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

use discovery::{AdvertiseError, Advertiser, Registration, ServiceInfo};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::DNS_REQUEST_PENDING;
use windows::Win32::NetworkManagement::Dns::{
    DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
    DnsServiceRegisterCancel, DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_CANCEL, DNS_SERVICE_INSTANCE,
    DNS_SERVICE_REGISTER_REQUEST,
};
use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};

const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);
/// Сколько ждать снятия объявления. Объявиться заново под тем же именем
/// (включили или выключили код) можно только после него.
const DEREGISTER_TIMEOUT: Duration = Duration::from_secs(3);

pub struct WindowsDnsSdAdvertiser {
    host_name: HSTRING,
}

impl WindowsDnsSdAdvertiser {
    pub fn new() -> Result<Self, AdvertiseError> {
        let host = computer_host_name()
            .map_err(|e| AdvertiseError::Unavailable(format!("имя компьютера: {e}")))?;
        Ok(Self {
            host_name: HSTRING::from(format!("{host}.local")),
        })
    }
}

fn computer_host_name() -> windows::core::Result<String> {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: буфер на `len` символов, функция пишет не больше и
    // возвращает в `len` длину без завершающего нуля.
    unsafe {
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        )?
    };
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

struct Context {
    instance: *mut DNS_SERVICE_INSTANCE,
    name: String,
    registered: Mutex<Option<mpsc::Sender<u32>>>,
    deregistered: Mutex<Option<mpsc::Sender<u32>>>,
}

/// Указатель на `Context`, который можно передать в другой поток.
struct Guard(*mut Context);
// SAFETY: `Context` трогают только обратные вызовы Windows и `Drop`,
// а изменяемое поле защищено мьютексом.
unsafe impl Send for Guard {}

impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: `self.0` получен из `Box::into_raw` и ещё не освобождён:
        // освобождение происходит только ниже или в `deregister_complete`.
        let (tx, rx) = mpsc::channel();
        unsafe {
            let ctx = &*self.0;
            if let Ok(mut g) = ctx.deregistered.lock() {
                *g = Some(tx);
            }
            let request = DNS_SERVICE_REGISTER_REQUEST {
                Version: DNS_QUERY_REQUEST_VERSION1.0,
                pServiceInstance: ctx.instance,
                pRegisterCompletionCallback: Some(deregister_complete),
                pQueryContext: self.0.cast(),
                ..Default::default()
            };
            let status = DnsServiceDeRegister(&request, None);
            if status != DNS_REQUEST_PENDING as u32 {
                tracing::warn!(name = %ctx.name, status, "DnsServiceDeRegister отказал");
                free_context(self.0);
                return;
            }
        }
        // `ctx` здесь уже не трогаем: его освобождает обратный вызов.
        if rx.recv_timeout(DEREGISTER_TIMEOUT).is_err() {
            tracing::warn!("снятие объявления не подтвердилось за {DEREGISTER_TIMEOUT:?}");
        }
    }
}

/// SAFETY: `ctx` получен из `Box::into_raw`, и больше никто его не использует.
unsafe fn free_context(ctx: *mut Context) {
    let ctx = unsafe { Box::from_raw(ctx) };
    unsafe { DnsServiceFreeInstance(ctx.instance) };
}

// Экземпляр `pinstance`, который Windows передаёт в обратные вызовы, не
// освобождаем: документация не говорит однозначно, чей он, а утечка пары
// сотен байт за запуск безопаснее двойного освобождения.

unsafe extern "system" fn register_complete(
    status: u32,
    context: *const c_void,
    _pinstance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: `context` – наш `Context`; пока регистрация не ответила,
    // его никто не освобождает (см. описание модуля).
    let ctx = unsafe { &*(context as *const Context) };
    if let Some(tx) = ctx.registered.lock().ok().and_then(|mut g| g.take()) {
        let _ = tx.send(status);
    }
}

unsafe extern "system" fn deregister_complete(
    status: u32,
    context: *const c_void,
    _pinstance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: это последний обратный вызов для `context`, дальше его никто не тронет.
    let ctx = context as *mut Context;
    tracing::debug!(name = %unsafe { &(*ctx).name }, status, "объявление снято");
    let done = unsafe { &*ctx }
        .deregistered
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    unsafe { free_context(ctx) };
    if let Some(tx) = done {
        let _ = tx.send(status);
    }
}

impl Advertiser for WindowsDnsSdAdvertiser {
    fn backend(&self) -> &'static str {
        "Windows DNS-SD"
    }

    fn register(&self, info: &ServiceInfo) -> Result<Registration, AdvertiseError> {
        let fail = |reason: String| AdvertiseError::Register {
            name: info.instance_name.clone(),
            reason,
        };

        let service_name = HSTRING::from(format!(
            "{}.{}.local",
            info.instance_name, info.service_type
        ));
        let keys: Vec<HSTRING> = info.txt.entries().map(|(k, _)| HSTRING::from(k)).collect();
        let values: Vec<HSTRING> = info.txt.entries().map(|(_, v)| HSTRING::from(v)).collect();
        let key_ptrs: Vec<PCWSTR> = keys.iter().map(|h| PCWSTR(h.as_ptr())).collect();
        let value_ptrs: Vec<PCWSTR> = values.iter().map(|h| PCWSTR(h.as_ptr())).collect();

        // SAFETY: все строки живы до конца вызова, массивы одной длины;
        // функция копирует их в новый экземпляр.
        let instance = unsafe {
            DnsServiceConstructInstance(
                &service_name,
                &self.host_name,
                None,
                None,
                info.port,
                0,
                0,
                key_ptrs.len() as u32,
                key_ptrs.as_ptr(),
                value_ptrs.as_ptr(),
            )
        };
        if instance.is_null() {
            return Err(fail("DnsServiceConstructInstance вернул NULL".into()));
        }

        let (tx, rx) = mpsc::channel();
        let ctx = Box::into_raw(Box::new(Context {
            instance,
            name: info.instance_name.clone(),
            registered: Mutex::new(Some(tx)),
            deregistered: Mutex::new(None),
        }));
        let request = DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            pServiceInstance: instance,
            pRegisterCompletionCallback: Some(register_complete),
            pQueryContext: ctx.cast(),
            ..Default::default()
        };
        let mut cancel = DNS_SERVICE_CANCEL::default();

        // SAFETY: `request` и `instance` живы; `ctx` освобождается только по правилам модуля.
        let status = unsafe { DnsServiceRegister(&request, Some(&mut cancel)) };
        if status != DNS_REQUEST_PENDING as u32 {
            // Обратного вызова не будет – освобождаем сами.
            unsafe { free_context(ctx) };
            return Err(fail(format!("DnsServiceRegister вернул {status}")));
        }

        match rx.recv_timeout(REGISTER_TIMEOUT) {
            Ok(0) => {
                tracing::info!(name = %info.instance_name, ty = info.service_type, port = info.port,
                    "служба объявлена (Windows DNS-SD)");
                Ok(Registration::new(Guard(ctx)))
            }
            Ok(code) => {
                // Регистрация завершилась ошибкой; снимать нечего.
                unsafe { free_context(ctx) };
                Err(fail(format!("код {code}")))
            }
            Err(_) => {
                // SAFETY: `cancel` заполнен успешным `DnsServiceRegister`.
                unsafe { DnsServiceRegisterCancel(&cancel) };
                // `ctx` не освобождаем: поздний обратный вызов ещё может прийти.
                Err(fail(format!(
                    "нет ответа за {} с",
                    REGISTER_TIMEOUT.as_secs()
                )))
            }
        }
    }
}
