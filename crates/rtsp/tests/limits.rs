//! Пределы сервера: число соединений и время на один запрос.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rtsp::message::{Request, Response};
use rtsp::server::{serve, Reply, ServerConfig, Service};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Считает открытые сеансы; на любой запрос отвечает 200.
#[derive(Default)]
struct Counting {
    open: Arc<AtomicUsize>,
}

struct Session(Arc<AtomicUsize>);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Service for Counting {
    type Session = Session;
    fn open(&self, _: SocketAddr) -> Session {
        self.open.fetch_add(1, Ordering::SeqCst);
        Session(self.open.clone())
    }
    fn handle(&self, _: &mut Session, _: &Request) -> Reply {
        Response::new(200, "OK").into()
    }
}

async fn start(config: ServerConfig) -> (SocketAddr, Arc<AtomicUsize>) {
    let listeners = rtsp::server::bind(0).unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], listeners[0].local_addr().unwrap().port()));
    let service = Arc::new(Counting::default());
    let open = service.open.clone();
    tokio::spawn(serve(listeners, service, config, std::future::pending()));
    (addr, open)
}

async fn settle(open: &AtomicUsize, want: impl Fn(usize) -> bool) -> usize {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let n = open.load(Ordering::SeqCst);
        if want(n) || Instant::now() > until {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn connections_from_one_host_are_limited() {
    let (addr, open) = start(ServerConfig::default()).await;
    let mut conns = Vec::new();
    for _ in 0..300 {
        conns.push(TcpStream::connect(addr).await.unwrap());
    }
    let n = settle(&open, |n| n >= 300).await;
    eprintln!("открыто сеансов: {n} из 300 соединений");
    assert!(n <= ServerConfig::default().max_per_host, "{n}");
    // Лишние соединения закрыты сразу, а не висят.
    let mut closed = 0;
    for c in &mut conns {
        let mut b = [0u8; 1];
        if let Ok(Ok(0)) = tokio::time::timeout(Duration::from_millis(5), c.read(&mut b)).await {
            closed += 1;
        }
    }
    assert!(closed >= 300 - n - 5, "{closed}");
    // Освободились места – новое соединение снова обслуживается.
    drop(conns);
    settle(&open, |n| n == 0).await;
    let mut c = TcpStream::connect(addr).await.unwrap();
    c.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
        .await
        .unwrap();
    let mut b = [0u8; 64];
    let n = c.read(&mut b).await.unwrap();
    assert!(b[..n].starts_with(b"RTSP/1.0 200"));
}

#[tokio::test]
async fn slow_request_is_cut_off() {
    let config = ServerConfig {
        request_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let (addr, open) = start(config).await;
    let mut c = TcpStream::connect(addr).await.unwrap();
    // «Медленный» запрос: по байту раз в 100 мс – каждое чтение укладывается в
    // таймаут бездействия, но запрос не кончается никогда.
    let started = Instant::now();
    let mut cut = None;
    for b in b"GET /info RTSP/1.0\r\nCSeq: 1\r\nX-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        .iter()
        .cycle()
        .take(40)
    {
        if c.write_all(&[*b]).await.is_err() {
            cut = Some(started.elapsed());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if open.load(Ordering::SeqCst) == 0 {
            cut = Some(started.elapsed());
            break;
        }
    }
    let cut = cut.expect("соединение не закрыто за 4 с");
    eprintln!("медленный запрос оборван через {cut:?}");
    assert!(cut < Duration::from_millis(1000), "{cut:?}");
}

#[tokio::test]
async fn idle_between_requests_still_allowed() {
    // Пауза между запросами – не медленный запрос: таймаут на запрос её не считает.
    let config = ServerConfig {
        request_timeout: Duration::from_millis(200),
        ..Default::default()
    };
    let (addr, _) = start(config).await;
    let mut c = TcpStream::connect(addr).await.unwrap();
    for cseq in 1..=2 {
        let req = format!("OPTIONS * RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
        c.write_all(req.as_bytes()).await.unwrap();
        let mut b = [0u8; 64];
        let n = c.read(&mut b).await.unwrap();
        assert!(b[..n].starts_with(b"RTSP/1.0 200"));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
