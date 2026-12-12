//! Показывает приёмники AirPlay в сети – так их видит iPhone.
//! `cargo run -p discovery --example browse [секунд]`

use std::collections::HashSet;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};

fn main() {
    let secs = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let daemon = ServiceDaemon::new().expect("mDNS недоступен");
    let rxs: Vec<_> = ["_airplay._tcp.local.", "_raop._tcp.local."]
        .iter()
        .map(|t| daemon.browse(t).expect("browse"))
        .collect();
    let mut seen = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        for rx in &rxs {
            while let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
                if let ServiceEvent::ServiceResolved(s) = ev {
                    if !seen.insert(s.fullname.clone()) {
                        continue;
                    }
                    let mut props: Vec<String> =
                        s.get_properties().iter().map(|p| p.to_string()).collect();
                    props.sort();
                    println!("{}  {}:{}  {}", s.fullname, s.host, s.port, props.join(" "));
                }
            }
        }
    }
    let _ = daemon.shutdown();
}
