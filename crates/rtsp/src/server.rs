//! TCP-сервер: принимает соединения, режет поток на запросы и отдаёт их [`Service`].

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::capture::{CaptureWriter, Direction};
use crate::message::{parse_request, Request, Response};

/// Ответ обработчика и решение, закрывать ли соединение после него.
pub struct Reply {
    pub response: Response,
    pub close: bool,
    /// Заметки для файла сессии (ключи, порты); в сеть не уходят.
    pub notes: Vec<String>,
}

impl Reply {
    /// Ответ, после которого соединение закрывается.
    pub fn closing(response: Response) -> Self {
        Self {
            response,
            close: true,
            notes: Vec::new(),
        }
    }
}

impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        Self {
            response,
            close: false,
            notes: Vec::new(),
        }
    }
}

/// Обработчик запросов. `Session` – состояние одного TCP-соединения.
pub trait Service: Send + Sync + 'static {
    type Session: Send;
    fn open(&self, peer: SocketAddr) -> Self::Session;
    fn handle(&self, session: &mut Self::Session, req: &Request) -> Reply;
    /// Сколько ждать следующего запроса в этом состоянии сессии; `None` –
    /// [`ServerConfig::idle_timeout`]. Во время повтора телефон шлёт запросы
    /// часто, и тишина значит, что он пропал (оборвался Wi-Fi).
    fn read_timeout(&self, _session: &Self::Session) -> Option<Duration> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Каталог для записи сессий; `None` – не записывать.
    pub capture_dir: Option<PathBuf>,
    /// Сколько ждать следующего запроса. Во время повтора телефон шлёт
    /// `POST /feedback` каждые ~2 с, так что запас большой.
    pub idle_timeout: Duration,
    /// Смена значения отключает все телефоны (например, закрыли окно).
    pub disconnect: Option<watch::Receiver<u64>>,
    /// Сколько ждать конца начатого запроса. Таймаут бездействия считается
    /// от каждого прочитанного куска, и по байту раз в несколько минут запрос
    /// держал бы соединение вечно.
    pub request_timeout: Duration,
    /// Соединений всего и с одного адреса. iPhone держит 1–3 одновременно;
    /// лишние закрываются сразу после accept.
    pub max_connections: usize,
    pub max_per_host: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            capture_dir: None,
            idle_timeout: Duration::from_secs(300),
            disconnect: None,
            request_timeout: Duration::from_secs(10),
            max_connections: 64,
            max_per_host: 16,
        }
    }
}

/// Счёт открытых соединений: всего и по адресам.
#[derive(Default)]
struct Slots {
    total: usize,
    per_host: HashMap<IpAddr, usize>,
    /// Когда последний раз писали в журнал об отказе (не чаще раза в 10 с).
    warned: Option<Instant>,
    refused: u64,
}

/// Место для одного соединения; освобождается при уничтожении.
struct Slot {
    slots: Arc<Mutex<Slots>>,
    host: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut s = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        s.total -= 1;
        if let Some(n) = s.per_host.get_mut(&self.host) {
            *n -= 1;
            if *n == 0 {
                s.per_host.remove(&self.host);
            }
        }
    }
}

fn take_slot(slots: &Arc<Mutex<Slots>>, peer: SocketAddr, config: &ServerConfig) -> Option<Slot> {
    let host = peer.ip().to_canonical();
    let mut s = slots.lock().unwrap_or_else(|e| e.into_inner());
    let here = s.per_host.get(&host).copied().unwrap_or(0);
    if s.total >= config.max_connections || here >= config.max_per_host {
        s.refused += 1;
        if s.warned
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
        {
            s.warned = Some(Instant::now());
            let refused = std::mem::take(&mut s.refused);
            tracing::warn!(
                %peer,
                total = s.total,
                from_host = here,
                refused,
                "слишком много соединений – новые закрываются"
            );
        }
        return None;
    }
    s.total += 1;
    *s.per_host.entry(host).or_default() += 1;
    Some(Slot {
        slots: slots.clone(),
        host,
    })
}

fn listen(addr: SocketAddr, v6only: bool) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(v6only)?;
    }
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(16)?;
    TcpListener::from_std(socket.into())
}

/// Слушает порт на IPv4 и, если получится, на IPv6 (телефон может прийти
/// по link-local IPv6, если ответчик mDNS объявил такие адреса).
pub fn bind(port: u16) -> std::io::Result<Vec<TcpListener>> {
    let v4 = listen(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)), false)?;
    let port = v4.local_addr()?.port();
    let mut out = vec![v4];
    match listen(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)), true) {
        Ok(v6) => out.push(v6),
        Err(e) => tracing::warn!("IPv6 недоступен на порту {port}: {e}"),
    }
    Ok(out)
}

/// Обслуживает соединения, пока не завершится `shutdown`.
pub async fn serve<S: Service>(
    listeners: Vec<TcpListener>,
    service: Arc<S>,
    config: ServerConfig,
    shutdown: impl Future<Output = ()>,
) {
    let (stop_tx, stop_rx) = watch::channel(false);
    let slots = Arc::new(Mutex::new(Slots::default()));
    let mut tasks = tokio::task::JoinSet::new();
    for l in listeners {
        let (service, config, mut stop) = (service.clone(), config.clone(), stop_rx.clone());
        let slots = slots.clone();
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    res = l.accept() => match res {
                        Ok((stream, peer)) => {
                            // Нет места – соединение закрывается сразу (drop).
                            let Some(slot) = take_slot(&slots, peer, &config) else {
                                continue;
                            };
                            let (service, config, stop) = (service.clone(), config.clone(), stop.clone());
                            tokio::spawn(async move {
                                connection(stream, peer, service, config, stop).await;
                                drop(slot);
                            });
                        }
                        Err(e) => {
                            tracing::warn!("accept: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                }
            }
        });
    }
    shutdown.await;
    let _ = stop_tx.send(true);
    while tasks.join_next().await.is_some() {}
}

async fn disconnect_requested(d: &mut Option<watch::Receiver<u64>>) {
    if let Some(rx) = d {
        if rx.changed().await.is_ok() {
            return;
        }
    }
    // Отключать некому (или отправитель исчез) – ждём вечно.
    std::future::pending().await
}

async fn connection<S: Service>(
    mut stream: TcpStream,
    peer: SocketAddr,
    service: Arc<S>,
    config: ServerConfig,
    mut stop: watch::Receiver<bool>,
) {
    tracing::info!(%peer, "подключение");
    let _ = stream.set_nodelay(true);
    // Пропавший без единого пакета телефон система заметит сама.
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(10))
        .with_interval(Duration::from_secs(5));
    let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
    let mut capture =
        config
            .capture_dir
            .as_ref()
            .and_then(|dir| match CaptureWriter::create(dir, peer) {
                Ok(w) => {
                    tracing::info!(path = %w.path().display(), "запись сессии");
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!("не удалось начать запись сессии: {e}");
                    None
                }
            });
    let mut session = service.open(peer);
    let mut disconnect = config.disconnect.clone();
    if let Some(d) = disconnect.as_mut() {
        d.mark_unchanged();
    }
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    // Когда пришёл первый байт ещё не разобранного запроса.
    let mut request_started: Option<Instant> = None;

    let reason = 'conn: loop {
        // Разбираем всё, что уже пришло.
        loop {
            match parse_request(&buf) {
                Ok(Some((req, used))) => {
                    buf.drain(..used);
                    let reply = service.handle(&mut session, &req);
                    let bytes = reply.response.to_bytes(&req.protocol);
                    if let Some(c) = capture.as_mut() {
                        for note in &reply.notes {
                            let _ = c.record(Direction::Note, note.as_bytes());
                        }
                        let _ = c.record(Direction::ToPeer, &bytes);
                    }
                    if let Err(e) = stream.write_all(&bytes).await {
                        break 'conn format!("ошибка записи: {e}");
                    }
                    if reply.close {
                        break 'conn "закрыто обработчиком".to_owned();
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let (code, text) = e.status();
                    let resp = Response::new(code, text).to_bytes("RTSP/1.0");
                    let _ = stream.write_all(&resp).await;
                    break 'conn format!("некорректный запрос: {e}");
                }
            }
        }

        let short = service.read_timeout(&session);
        let mut wait = short.map_or(config.idle_timeout, |t| t.min(config.idle_timeout));
        if buf.is_empty() {
            request_started = None;
        } else {
            let started = *request_started.get_or_insert_with(Instant::now);
            wait = wait.min(config.request_timeout.saturating_sub(started.elapsed()));
        }
        let n = tokio::select! {
            _ = stop.changed() => break 'conn "остановка сервера".to_owned(),
            _ = disconnect_requested(&mut disconnect) => break 'conn "отключено с ПК".to_owned(),
            r = tokio::time::timeout(wait, stream.read(&mut chunk)) => match r {
                Err(_) if request_started.is_some() => break 'conn format!(
                    "запрос не пришёл целиком за {} с",
                    config.request_timeout.as_secs_f32()
                ),
                Err(_) if short.is_some() => break 'conn format!(
                    "телефон пропал: нет связи {} с (оборвался Wi-Fi?)",
                    wait.as_secs_f32()
                ),
                Err(_) => break 'conn "нет запросов слишком долго".to_owned(),
                Ok(Err(e)) => break 'conn format!("ошибка чтения: {e}"),
                Ok(Ok(0)) => break 'conn "телефон закрыл соединение".to_owned(),
                Ok(Ok(n)) => n,
            },
        };
        if let Some(c) = capture.as_mut() {
            let _ = c.record(Direction::FromPeer, &chunk[..n]);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let _ = stream.shutdown().await;
    tracing::info!(%peer, "отключение: {reason}");
}
