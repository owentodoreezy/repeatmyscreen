//! Объявление служб в сети. Два способа:
//! - DNS-SD API Windows (`mirror-win::dnssd`) – основной: работает рядом
//!   с Bonjour и не требует своего сокета на UDP 5353;
//! - крейт `mdns-sd` ([`MdnsSdAdvertiser`]) – запасной и для тестов на любой ОС.

use crate::txt::ServiceInfo;

#[derive(Debug, thiserror::Error)]
pub enum AdvertiseError {
    #[error("служба mDNS недоступна: {0}")]
    Unavailable(String),
    #[error("регистрация «{name}» не удалась: {reason}")]
    Register { name: String, reason: String },
}

/// Объявленная служба. Пока значение живо, служба видна в сети;
/// `drop` снимает объявление.
pub struct Registration {
    _guard: Box<dyn Send>,
}

impl Registration {
    pub fn new(guard: impl Send + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

pub trait Advertiser: Send {
    /// Короткое имя способа для журнала.
    fn backend(&self) -> &'static str;
    fn register(&self, info: &ServiceInfo) -> Result<Registration, AdvertiseError>;
}

#[cfg(feature = "mdns-sd")]
pub use mdns::MdnsSdAdvertiser;

#[cfg(feature = "mdns-sd")]
mod mdns {
    use super::*;
    use mdns_sd::ServiceDaemon;

    pub struct MdnsSdAdvertiser {
        daemon: ServiceDaemon,
        host_name: String,
    }

    impl MdnsSdAdvertiser {
        /// `host_label` – имя хоста без `.local.`. Берём своё, а не имя ПК,
        /// чтобы не спорить с ответчиком Windows за запись A.
        pub fn new(host_label: &str) -> Result<Self, AdvertiseError> {
            let daemon =
                ServiceDaemon::new().map_err(|e| AdvertiseError::Unavailable(e.to_string()))?;
            Ok(Self {
                daemon,
                host_name: format!("{host_label}.local."),
            })
        }

        pub fn daemon(&self) -> &ServiceDaemon {
            &self.daemon
        }
    }

    struct Guard {
        daemon: ServiceDaemon,
        fullname: String,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Err(e) = self.daemon.unregister(&self.fullname) {
                tracing::warn!(fullname = %self.fullname, "не удалось снять объявление: {e}");
            }
        }
    }

    impl Advertiser for MdnsSdAdvertiser {
        fn backend(&self) -> &'static str {
            "mdns-sd"
        }

        fn register(&self, info: &ServiceInfo) -> Result<Registration, AdvertiseError> {
            let err = |e: mdns_sd::Error| AdvertiseError::Register {
                name: info.instance_name.clone(),
                reason: e.to_string(),
            };
            let props: Vec<(&str, &str)> = info.txt.entries().collect();
            let svc = mdns_sd::ServiceInfo::new(
                &format!("{}.local.", info.service_type),
                &info.instance_name,
                &self.host_name,
                "",
                info.port,
                &props[..],
            )
            .map_err(err)?
            .enable_addr_auto();
            let fullname = svc.get_fullname().to_owned();
            self.daemon.register(svc).map_err(err)?;
            tracing::info!(%fullname, port = info.port, "служба объявлена (mdns-sd)");
            Ok(Registration::new(Guard {
                daemon: self.daemon.clone(),
                fullname,
            }))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::txt::{PinMode, DEFAULT_PORT};
        use crate::DeviceIdentity;
        use mdns_sd::ServiceEvent;
        use std::time::{Duration, Instant};

        /// Объявляем службу и находим её вторым демоном, как это сделал бы iPhone.
        /// Нужна сеть с multicast; в изолированных песочницах может не пройти.
        #[test]
        #[ignore = "нужна сеть с multicast: cargo test -- --ignored"]
        fn advertised_service_is_resolvable() {
            let id = DeviceIdentity::generate();
            let adv = MdnsSdAdvertiser::new(&format!("repeatmyscreen-test-{}", id.raop_prefix()))
                .unwrap();
            let info =
                ServiceInfo::airplay(&id, "RepeatMyScreen Test", DEFAULT_PORT, PinMode::None);
            let _reg = adv.register(&info).unwrap();

            let browser = ServiceDaemon::new().unwrap();
            let rx = browser.browse("_airplay._tcp.local.").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                if let ServiceEvent::ServiceResolved(s) = ev {
                    if s.fullname.starts_with("RepeatMyScreen Test.") {
                        assert_eq!(s.port, DEFAULT_PORT);
                        let dev = s.get_property_val_str("deviceid");
                        assert_eq!(dev, Some(id.device_id().as_str()));
                        return;
                    }
                }
            }
            panic!("служба не найдена за 10 секунд");
        }
    }
}
