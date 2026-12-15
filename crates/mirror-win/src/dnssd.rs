//! Объявление служб через DNS-SD API Windows (`DnsServiceRegister`,
//! Windows 10 1903+). Ответчик mDNS – системный, поэтому мы не занимаем
//! UDP 5353 и уживаемся с установленным Bonjour.
//!
//! Владение памятью:
//! - экземпляр службы (`DNS_SERVICE_INSTANCE`) создаём сами и держим в
//!   [`Context`] до конца снятия объявления;
//! - `Context` живёт в куче и передаётся в обратные вызовы; освобождает его
//!   обратный вызов `DnsServiceDeRegister`;
//! - если регистрация не ответила вовремя или снятие не началось, `Context`
//!   намеренно не освобождаем: поздний обратный вызов или запись Windows в
//!   `pCancel` не должны попасть в освобождённую память.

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
    // Windows требует неизменного адреса pCancel до отмены регистрации.
    // Ячейку заполняет DNS API, код обратных вызовов её не читает.
    cancel: std::cell::UnsafeCell<DNS_SERVICE_CANCEL>,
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
                // Служба, возможно, ещё объявлена, и Windows держит адрес pCancel
                // из контекста («до отмены регистрации»). Освободить контекст –
                // дать ей писать в чужую память; лучше оставить его (сотни байт).
                tracing::warn!(name = %ctx.name, status, "DnsServiceDeRegister отказал");
                return;
            }
        }
        // `ctx` здесь уже не трогаем: его освобождает обратный вызов.
        if rx.recv_timeout(DEREGISTER_TIMEOUT).is_err() {
            tracing::warn!("снятие объявления не подтвердилось за {DEREGISTER_TIMEOUT:?}");
        }
    }
}

/// SAFETY: вызывающий владеет экземпляром, выделенным DNS API, или передаёт NULL.
unsafe fn release_instance(instance: *const DNS_SERVICE_INSTANCE) {
    if !instance.is_null() {
        // SAFETY: каждый экземпляр DNS API передаётся сюда один раз.
        unsafe { DnsServiceFreeInstance(instance) };
        #[cfg(test)]
        tests::FREED.with(|n| n.set(n.get() + 1));
    }
}

/// SAFETY: `ctx` получен из `Box::into_raw`, и больше никто его не использует.
unsafe fn free_context(ctx: *mut Context) {
    // SAFETY: владение контекстом передано сюда после завершения операции.
    let ctx = unsafe { Box::from_raw(ctx) };
    // SAFETY: исходный экземпляр принадлежит контексту.
    unsafe { release_instance(ctx.instance) };
}

// SAFETY: Windows возвращает наш контекст и отдельную копию экземпляра
// (DNS_SERVICE_REGISTER_COMPLETE). Копия принадлежит обратному вызову.
unsafe extern "system" fn register_complete(
    status: u32,
    context: *const c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: освобождаем только возвращённую копию до извещения владельца.
    unsafe { release_instance(instance) };
    // SAFETY: `context` – наш `Context`; пока регистрация не ответила,
    // его никто не освобождает (см. описание модуля).
    let ctx = unsafe { &*(context as *const Context) };
    if let Some(tx) = ctx.registered.lock().ok().and_then(|mut g| g.take()) {
        let _ = tx.send(status);
    }
}

// SAFETY: Windows возвращает контекст снятия и копию исходного экземпляра.
unsafe extern "system" fn deregister_complete(
    status: u32,
    context: *const c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: DnsServiceDeRegister передаёт копию, независимую от ctx.instance.
    unsafe { release_instance(instance) };
    let ctx = context as *mut Context;
    // SAFETY: до завершения снятия контекст остаётся жив даже после таймаута.
    let context = unsafe { &*ctx };
    tracing::debug!(name = %context.name, status, "объявление снято");
    let done = context.deregistered.lock().ok().and_then(|mut g| g.take());
    // SAFETY: это последний вызов, ссылка и блокировка выше уже не используются.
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
        let ctx = Box::new(Context {
            instance,
            cancel: Default::default(),
            name: info.instance_name.clone(),
            registered: Mutex::new(Some(tx)),
            deregistered: Mutex::new(None),
        });
        let ctx = Box::into_raw(ctx);
        // SAFETY: контекст уже размещён по окончательному адресу и жив до снятия.
        let cancel = unsafe { (*ctx).cancel.get() };
        let request = DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            pServiceInstance: instance,
            pRegisterCompletionCallback: Some(register_complete),
            pQueryContext: ctx.cast(),
            ..Default::default()
        };
        // SAFETY: request жив на время вызова, instance и cancel принадлежат ctx.
        let status = unsafe { DnsServiceRegister(&request, Some(cancel)) };
        if status != DNS_REQUEST_PENDING as u32 {
            // SAFETY: обратного вызова не будет – освобождаем сами.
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
                // SAFETY: регистрация завершилась ошибкой, снимать нечего.
                unsafe { free_context(ctx) };
                Err(fail(format!("код {code}")))
            }
            Err(_) => {
                // SAFETY: `cancel` заполнен успешным `DnsServiceRegister`.
                unsafe { DnsServiceRegisterCancel(cancel) };
                // `ctx` не освобождаем: поздний обратный вызов ещё может прийти.
                Err(fail(format!(
                    "нет ответа за {} с",
                    REGISTER_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::Dns::DnsServiceCopyInstance;

    thread_local! {
        pub(super) static FREED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    #[ignore = "объявляет две тестовые службы в локальной сети Windows"]
    fn reregister_after_pin_changes() {
        let advertiser = WindowsDnsSdAdvertiser::new().unwrap();
        let id = discovery::DeviceIdentity::generate();
        let name = format!("RMS-test-{}", std::process::id());
        for index in 0..20 {
            let pin = if index % 2 == 0 {
                discovery::PinMode::OnscreenPin
            } else {
                discovery::PinMode::None
            };
            // Те же TXT и порядок снятия, но без появления приёмника на чужих телефонах.
            let mut video = ServiceInfo::airplay(&id, &name, 7000, pin);
            let mut audio = ServiceInfo::raop(&id, &name, 7000, pin);
            video.service_type = "_rmsvideo._tcp";
            audio.service_type = "_rmsaudio._tcp";
            let services = [
                advertiser.register(&video).unwrap(),
                advertiser.register(&audio).unwrap(),
            ];
            drop(services);
        }
    }

    #[test]
    fn callbacks_release_both_copies_and_original() {
        FREED.with(|n| n.set(0));
        // SAFETY: создаём настоящий экземпляр и две независимые копии, без регистрации
        // в сети. Передаём по одной копии каждому вызову, а исходный – контексту.
        unsafe {
            let instance = DnsServiceConstructInstance(
                &HSTRING::from("test._test._tcp.local"),
                &HSTRING::from("test.local"),
                None,
                None,
                7000,
                0,
                0,
                0,
                std::ptr::null(),
                std::ptr::null(),
            );
            assert!(!instance.is_null());
            let first = DnsServiceCopyInstance(instance);
            let second = DnsServiceCopyInstance(instance);
            assert!(!first.is_null() && !second.is_null());
            let (tx, rx) = mpsc::channel();
            let ctx = Box::into_raw(Box::new(Context {
                instance,
                cancel: Default::default(),
                name: String::new(),
                registered: Mutex::new(Some(tx)),
                deregistered: Mutex::new(None),
            }));
            register_complete(0, ctx.cast(), first);
            assert_eq!(rx.try_recv(), Ok(0));
            // Снятие завершилось после таймаута – получатель уже не ждёт.
            deregister_complete(0, ctx.cast(), second);
        }
        assert_eq!(FREED.with(|n| n.get()), 3);
    }

    /// Пишет ли Windows в `pCancel` после возврата из `DnsServiceRegister`. В 1.0.0
    /// эта ячейка была переменной на стеке `register`: если запись есть, она
    /// портила чужой стек при снятии и новом объявлении – как раз при смене
    /// галочки «код». Тест печатает, что увидел, и проверяет только, что
    /// ячейка в куче переживает всё это.
    #[test]
    #[ignore = "объявляет тестовую службу в локальной сети Windows"]
    fn cancel_cell_after_register_returns() {
        const SENTINEL: usize = 0x5a5a_5a5a;
        let host = HSTRING::from(format!("{}.local", computer_host_name().unwrap()));
        let read = |c: *const DNS_SERVICE_CANCEL| unsafe { (*c).reserved as usize };
        let mut changes = Vec::new();
        for round in 0..10 {
            let cell = Box::into_raw(Box::new(DNS_SERVICE_CANCEL {
                reserved: SENTINEL as *mut c_void,
            }));
            // SAFETY: как в `register`, но pCancel – отдельная ячейка в куче,
            // которую тест не освобождает.
            unsafe {
                let instance = DnsServiceConstructInstance(
                    &HSTRING::from(format!(
                        "RMS-cancel-{}-{round}._rmstest._tcp.local",
                        std::process::id()
                    )),
                    &host,
                    None,
                    None,
                    7000,
                    0,
                    0,
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                );
                assert!(!instance.is_null());
                let (tx, rx) = mpsc::channel();
                let ctx = Box::into_raw(Box::new(Context {
                    instance,
                    cancel: Default::default(),
                    name: format!("cancel-{round}"),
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
                let status = DnsServiceRegister(&request, Some(cell));
                assert_eq!(status, DNS_REQUEST_PENDING as u32);
                let returned = read(cell);
                assert_eq!(rx.recv_timeout(REGISTER_TIMEOUT), Ok(0));
                let after_callback = read(cell);
                std::thread::sleep(Duration::from_millis(300));
                let later = read(cell);
                drop(Guard(ctx)); // DnsServiceDeRegister и ожидание его ответа
                std::thread::sleep(Duration::from_millis(300));
                let after_deregister = read(cell);
                eprintln!(
                    "круг {round}: после возврата {returned:#x}, после ответа {after_callback:#x}, \
                     через 0,3 с {later:#x}, после снятия {after_deregister:#x}"
                );
                if [after_callback, later, after_deregister] != [returned; 3] {
                    changes.push(round);
                }
            }
        }
        eprintln!(
            "Windows писала в pCancel после возврата из DnsServiceRegister в кругах: {changes:?} \
             (пусто – не писала, тогда причина вылета 1.0.0 не в этом)"
        );
    }
}
