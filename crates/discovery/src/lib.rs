//! Обнаружение в сети (этап 1): идентичность устройства и TXT-записи
//! служб `_airplay._tcp` и `_raop._tcp`.
//!
//! Сама регистрация через DNS-SD API Windows живёт в `mirror-win`:
//! этот крейт не зависит от ОС и тестируется где угодно.

pub mod advertise;
pub mod identity;
pub mod txt;

#[cfg(feature = "mdns-sd")]
pub use advertise::MdnsSdAdvertiser;
pub use advertise::{AdvertiseError, Advertiser, Registration};
pub use identity::{DeviceIdentity, IdentityError};
pub use txt::{sanitize_device_name, PinMode, ServiceInfo, TxtRecord};
