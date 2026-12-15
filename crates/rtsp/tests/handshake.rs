//! Путь iPhone до SETUP на настоящем TCP-сервере:
//! GET /info → pair-setup → pair-verify (2 шага) → fp-setup (2 шага) → SETUP.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use aes::cipher::StreamCipher;
use discovery::DeviceIdentity;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use plist::Value;
use rtsp::{bind, serve, MediaEvent, Receiver, ReceiverConfig, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use x25519_dalek::{PublicKey, StaticSecret};

struct Resp {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

struct Client {
    stream: TcpStream,
    cseq: u32,
    buf: Vec<u8>,
}

impl Client {
    async fn send(&mut self, method: &str, uri: &str, ctype: Option<&str>, body: &[u8]) -> Resp {
        self.cseq += 1;
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: AirPlay/690.7.1\r\n",
            self.cseq
        );
        if let Some(ct) = ctype {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend_from_slice(body);
        self.stream.write_all(&bytes).await.unwrap();
        self.read().await
    }

    async fn read(&mut self) -> Resp {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8(self.buf[..end].to_vec()).unwrap();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .map_or(0, |v| v.parse().unwrap());
                if self.buf.len() >= end + 4 + len {
                    let body = self.buf[end + 4..end + 4 + len].to_vec();
                    self.buf.drain(..end + 4 + len);
                    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
                    return Resp { status, head, body };
                }
            }
            let n = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut chunk))
                .await
                .expect("ответ не пришёл")
                .unwrap();
            assert!(n > 0, "сервер закрыл соединение");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

type Started = (
    u16,
    DeviceIdentity,
    tokio::sync::oneshot::Sender<()>,
    broadcast::Receiver<MediaEvent>,
);

async fn start(capture: Option<std::path::PathBuf>) -> Started {
    start_with(capture, None).await
}

async fn start_with(
    capture: Option<std::path::PathBuf>,
    video_dump_dir: Option<std::path::PathBuf>,
) -> Started {
    start_full(
        ReceiverConfig {
            video_dump_dir,
            ..Default::default()
        },
        ServerConfig {
            capture_dir: capture,
            ..Default::default()
        },
    )
    .await
}

async fn start_full(
    receiver_config: ReceiverConfig,
    config: ServerConfig,
) -> (
    u16,
    DeviceIdentity,
    tokio::sync::oneshot::Sender<()>,
    broadcast::Receiver<MediaEvent>,
) {
    let id = DeviceIdentity::generate();
    let listeners = bind(0).unwrap();
    let port = listeners[0].local_addr().unwrap().port();
    let receiver = Arc::new(Receiver::new(
        id.clone(),
        ReceiverConfig {
            name: "Тест".into(),
            port,
            ..receiver_config
        },
    ));
    let events = receiver.subscribe();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(serve(listeners, receiver, config, async move {
        let _ = rx.await;
    }));
    (port, id, tx, events)
}

async fn connect(port: u16) -> Client {
    Client {
        stream: TcpStream::connect(("127.0.0.1", port)).await.unwrap(),
        cseq: 0,
        buf: Vec::new(),
    }
}

fn bplist(v: Value) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &v).unwrap();
    out
}

#[tokio::test]
async fn phone_reaches_setup() {
    let dir = tempfile::tempdir().unwrap();
    let (port, id, _stop, mut events) = start(Some(dir.path().to_owned())).await;
    let mut c = connect(port).await;

    // 1. GET /info с квалификатором txtAirPlay: в ответе только TXT.
    let mut q = plist::Dictionary::new();
    q.insert("qualifier".into(), Value::Array(vec!["txtAirPlay".into()]));
    let r = c
        .send(
            "GET",
            "/info",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(q)),
        )
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("CSeq"), Some("1"));
    assert_eq!(r.header("Server"), Some("AirTunes/220.68"));
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let d = v.as_dictionary().unwrap();
    let txt = d.get("txtAirPlay").unwrap().as_data().unwrap();
    assert!(txt.windows(16).any(|w| w == b"model=AppleTV3,2"));
    assert!(d.get("deviceID").is_none());

    // 2. GET /info без тела: полное описание приёмника.
    let r = c.send("GET", "/info", None, &[]).await;
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let d = v.as_dictionary().unwrap();
    assert_eq!(
        d.get("deviceID").unwrap().as_string(),
        Some(id.device_id().as_str())
    );
    assert_eq!(
        d.get("features").unwrap().as_unsigned_integer(),
        Some(0x5A7F_FEE6)
    );
    assert_eq!(d.get("name").unwrap().as_string(), Some("Тест"));
    assert_eq!(
        d.get("pk").unwrap().as_data(),
        Some(&id.verifying_key().to_bytes()[..])
    );
    let disp = d.get("displays").unwrap().as_array().unwrap()[0]
        .as_dictionary()
        .unwrap();
    assert_eq!(disp.get("maxFPS").unwrap().as_unsigned_integer(), Some(60));

    // 3. pair-setup: в ответ постоянный ключ Ed25519 приёмника.
    let phone_ed = SigningKey::from_bytes(&rand::random());
    let r = c
        .send(
            "POST",
            "/pair-setup",
            Some("application/octet-stream"),
            phone_ed.verifying_key().as_bytes(),
        )
        .await;
    assert_eq!(r.status, 200);
    let receiver_ed = VerifyingKey::from_bytes(r.body[..].try_into().unwrap()).unwrap();
    assert_eq!(receiver_ed, id.verifying_key());

    // 4. pair-verify, шаг 1.
    let phone_x = StaticSecret::from(rand::random::<[u8; 32]>());
    let phone_x_pub = PublicKey::from(&phone_x);
    let mut body = vec![1, 0, 0, 0];
    body.extend_from_slice(phone_x_pub.as_bytes());
    body.extend_from_slice(phone_ed.verifying_key().as_bytes());
    let r = c
        .send(
            "POST",
            "/pair-verify",
            Some("application/octet-stream"),
            &body,
        )
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body.len(), 96);
    let server_x = PublicKey::from(<[u8; 32]>::try_from(&r.body[..32]).unwrap());
    let shared = phone_x.diffie_hellman(&server_x).to_bytes();
    let mut cipher = pairing::verify_cipher(&shared);
    let mut sig: [u8; 64] = r.body[32..].try_into().unwrap();
    cipher.apply_keystream(&mut sig);
    let msg = [server_x.as_bytes().as_slice(), phone_x_pub.as_bytes()].concat();
    receiver_ed
        .verify(&msg, &Signature::from_bytes(&sig))
        .expect("подпись приёмника");

    // 5. pair-verify, шаг 2.
    let msg = [phone_x_pub.as_bytes().as_slice(), server_x.as_bytes()].concat();
    let mut sig = phone_ed.sign(&msg).to_bytes();
    cipher.apply_keystream(&mut sig);
    let r = c
        .send(
            "POST",
            "/pair-verify",
            Some("application/octet-stream"),
            &[&[0u8, 0, 0, 0][..], &sig].concat(),
        )
        .await;
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());

    // 6. fp-setup, оба сообщения.
    let fp1 = [
        0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, 0x02, 0xbb,
    ];
    let r = c
        .send("POST", "/fp-setup", Some("application/octet-stream"), &fp1)
        .await;
    assert_eq!((r.status, r.body.len()), (200, 142));
    let mut fp2 = [0u8; 164];
    fp2[..12].copy_from_slice(&[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x03, 0, 0, 0, 0, 0x98]);
    fp2[12] = 2;
    fp2[144..].copy_from_slice(&[7u8; 20]);
    let r = c
        .send("POST", "/fp-setup", Some("application/octet-stream"), &fp2)
        .await;
    assert_eq!((r.status, r.body.len()), (200, 32));
    assert_eq!(&r.body[12..], &[7u8; 20]);

    // 7. Громкость.
    let r = c
        .send(
            "GET_PARAMETER",
            "rtsp://x/1",
            Some("text/parameters"),
            b"volume\r\n",
        )
        .await;
    assert_eq!(r.body, b"volume:  0.000000\r\n");

    // 8. Первый SETUP: ключ FairPlay. Телефон сам знает, какой ключ получится.
    let ekey: [u8; 72] = core::array::from_fn(|i| (i * 13 + 5) as u8);
    let eiv = [9u8; 16];
    let mut fp = fairplay::FairPlay::new();
    fp.fp_setup(&fp1).unwrap();
    fp.fp_setup(&fp2).unwrap();
    let phone_key = stream::session_key(&fp.decrypt_key(&ekey).unwrap(), Some(&shared));

    let mut d = plist::Dictionary::new();
    d.insert("ekey".into(), Value::Data(ekey.to_vec()));
    d.insert("eiv".into(), Value::Data(eiv.to_vec()));
    d.insert("timingPort".into(), Value::Integer(55555.into()));
    d.insert("timingProtocol".into(), "NTP".into());
    d.insert("name".into(), "Тестовый iPhone".into());
    d.insert("model".into(), "iPhone99,1".into());
    let r = c
        .send(
            "SETUP",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    assert!(
        v.as_dictionary()
            .unwrap()
            .get("timingPort")
            .unwrap()
            .as_unsigned_integer()
            .unwrap()
            > 0
    );

    // 9. Второй SETUP: видеопоток с отрицательным streamConnectionID.
    let conn_id: i64 = -4_242_424_242;
    let video_port = setup_video(&mut c, conn_id).await;

    // 10. Подключаемся к видео и шлём SPS/PPS + три кадра, зашифрованных ключом телефона.
    let mut v = TcpStream::connect(("127.0.0.1", video_port)).await.unwrap();
    send_frames(&mut v, &phone_key, conn_id as u64).await;
    expect_event(&mut events, |e| {
        matches!(e, MediaEvent::VideoConnected { .. })
    })
    .await;
    // Сначала приходят SPS/PPS (формат), потом кадры (проверка ключа), потом поворот.
    let fmt = expect_event(&mut events, |e| matches!(e, MediaEvent::VideoFormat { .. })).await;
    assert_eq!(
        fmt,
        MediaEvent::VideoFormat {
            width: 64,
            height: 48
        }
    );
    let ok = expect_event(&mut events, |e| {
        matches!(e, MediaEvent::VideoKeyCheck { .. })
    })
    .await;
    assert_eq!(ok, MediaEvent::VideoKeyCheck { ok: true });
    let fmt = expect_event(&mut events, |e| matches!(e, MediaEvent::VideoFormat { .. })).await;
    assert_eq!(
        fmt,
        MediaEvent::VideoFormat {
            width: 48,
            height: 64
        }
    );

    // 11. TEARDOWN видео закрывает поток.
    let mut d = plist::Dictionary::new();
    let mut st = plist::Dictionary::new();
    st.insert("type".into(), Value::Integer(110.into()));
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
    let r = c
        .send(
            "TEARDOWN",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let mut rest = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), v.read(&mut rest))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0, "видеопоток должен закрыться");

    // Сессия записана: 11 ответов и заметки с ключами.
    drop(c);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let file = std::fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let recs = rtsp::capture::read_capture(std::fs::File::open(file).unwrap()).unwrap();
    let count = |d| recs.iter().filter(|r| r.direction == d).count();
    assert_eq!(count(rtsp::capture::Direction::ToPeer), 11);
    let notes: Vec<String> = recs
        .iter()
        .filter(|r| r.direction == rtsp::capture::Direction::Note)
        .map(|r| String::from_utf8(r.data.clone()).unwrap())
        .collect();
    let hexkey: String = phone_key.iter().map(|b| format!("{b:02x}")).collect();
    assert!(notes[0].contains(&format!("aes_key={hexkey}")), "{notes:?}");
    assert_eq!(
        notes[1],
        format!("video streamConnectionID={}", conn_id as u64)
    );
}

async fn setup_video(c: &mut Client, conn_id: i64) -> u16 {
    let mut st = plist::Dictionary::new();
    st.insert("type".into(), Value::Integer(110.into()));
    st.insert("streamConnectionID".into(), Value::Integer(conn_id.into()));
    let mut d = plist::Dictionary::new();
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
    let r = c
        .send(
            "SETUP",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let s0 = v
        .as_dictionary()
        .unwrap()
        .get("streams")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .as_dictionary()
        .unwrap()
        .clone();
    assert_eq!(s0.get("type").unwrap().as_unsigned_integer(), Some(110));
    s0.get("dataPort").unwrap().as_unsigned_integer().unwrap() as u16
}

fn packet(ty: u8, sub: u8, payload: &[u8]) -> Vec<u8> {
    let mut h = vec![0u8; 128];
    h[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    h[4] = ty;
    h[5] = sub;
    h.extend_from_slice(payload);
    h
}

const SAMPLE: &[u8] = include_bytes!("../../stream/tests/data/rotate.h264");

/// Поток для имитации телефона. Для ручной проверки на длинном видео:
/// `REPEATMYSCREEN_SAMPLE=путь.h264 REPEATMYSCREEN_KEEP_DUMP=куда.h264 cargo test video_dump`.
fn sample() -> &'static [u8] {
    static DATA: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    DATA.get_or_init(|| match std::env::var_os("REPEATMYSCREEN_SAMPLE") {
        Some(p) => std::fs::read(p).expect("REPEATMYSCREEN_SAMPLE"),
        None => SAMPLE.to_vec(),
    })
}

/// Поток как от iPhone: настоящий H.264 (24 кадра, поворот после 12-го),
/// SPS/PPS открытым текстом, кадры зашифрованы AES-CTR.
async fn send_frames(v: &mut TcpStream, key: &[u8; 16], conn_id: u64) {
    let mut enc = stream::VideoDecryptor::new(key, conn_id); // CTR симметричен
    for chunk in stream::sim::phone_chunks(sample()) {
        let (ty, sub, mut payload) = chunk.packet_fields();
        if ty == 0 {
            enc.decrypt(&mut payload);
        }
        v.write_all(&packet(ty, sub, &payload)).await.unwrap();
    }
    // «Пульс» и отчёт между кадрами игнорируются.
    v.write_all(&packet(2, 0, &[])).await.unwrap();
    v.write_all(&packet(5, 0, b"bplist00")).await.unwrap();
}

/// FairPlay без сопряжения и SETUP с ключами. Возвращает ключ сессии телефона.
async fn setup_unpaired(c: &mut Client, ekey: [u8; 72]) -> [u8; 16] {
    let fp1 = [
        0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, 0x00, 0xbb,
    ];
    c.send("POST", "/fp-setup", None, &fp1).await;
    let mut fp2 = [0u8; 164];
    fp2[..12].copy_from_slice(&[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x03, 0, 0, 0, 0, 0x98]);
    c.send("POST", "/fp-setup", None, &fp2).await;
    let mut fp = fairplay::FairPlay::new();
    fp.fp_setup(&fp1).unwrap();
    fp.fp_setup(&fp2).unwrap();
    let key = stream::session_key(&fp.decrypt_key(&ekey).unwrap(), None);
    let mut d = plist::Dictionary::new();
    d.insert("ekey".into(), Value::Data(ekey.to_vec()));
    d.insert("eiv".into(), Value::Data(vec![2; 16]));
    let r = c
        .send(
            "SETUP",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    key
}

async fn expect_event(
    events: &mut broadcast::Receiver<MediaEvent>,
    want: impl Fn(&MediaEvent) -> bool,
) -> MediaEvent {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("нет события")
            .unwrap();
        if want(&e) {
            return e;
        }
    }
}

#[tokio::test]
async fn wrong_key_is_detected() {
    let (port, _id, _stop, mut events) = start(None).await;
    let mut c = connect(port).await;
    setup_unpaired(&mut c, [1; 72]).await;
    let video_port = setup_video(&mut c, 7).await;
    let mut v = TcpStream::connect(("127.0.0.1", video_port)).await.unwrap();
    send_frames(&mut v, &[0xee; 16], 7).await;
    let e = expect_event(&mut events, |e| {
        matches!(e, MediaEvent::VideoKeyCheck { .. })
    })
    .await;
    assert_eq!(e, MediaEvent::VideoKeyCheck { ok: false });
}

#[tokio::test]
async fn video_dump_matches_phone_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (port, _id, _stop, mut events) = start_with(None, Some(dir.path().to_owned())).await;
    let mut c = connect(port).await;
    let key = setup_unpaired(&mut c, [3; 72]).await;
    let video_port = setup_video(&mut c, 99).await;
    let mut v = TcpStream::connect(("127.0.0.1", video_port)).await.unwrap();
    send_frames(&mut v, &key, 99).await;
    drop(v); // iOS 27 так и заканчивает повтор: просто закрывает поток

    let mut formats = Vec::new();
    loop {
        match expect_event(&mut events, |_| true).await {
            MediaEvent::VideoFormat { width, height } => formats.push((width, height)),
            MediaEvent::VideoKeyCheck { ok } => assert!(ok),
            MediaEvent::VideoEnded { .. } => break,
            MediaEvent::VideoConnected { .. } | MediaEvent::AudioConnected { .. } => {}
        }
    }
    if std::env::var_os("REPEATMYSCREEN_SAMPLE").is_none() {
        assert_eq!(formats, [(64, 48), (48, 64)]);
    }

    // При повороте запись продолжается в новом файле; по имени – в порядке записи.
    let mut files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let names: Vec<String> = files
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    if std::env::var_os("REPEATMYSCREEN_SAMPLE").is_none() {
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[0].ends_with("-001-64x48.h264"), "{names:?}");
        assert!(names[1].ends_with("-002-48x64.h264"), "{names:?}");
    }
    let mut dump = Vec::new();
    for f in &files {
        let part = std::fs::read(f).unwrap();
        assert_eq!(
            &part[..5],
            &[0, 0, 0, 1, 0x67],
            "каждый файл начинается с SPS"
        );
        dump.extend(part);
    }
    if let Some(keep) = std::env::var_os("REPEATMYSCREEN_KEEP_DUMP") {
        std::fs::write(keep, &dump).unwrap();
    }
    assert_eq!(
        stream::h264::split_annexb(&dump),
        stream::h264::split_annexb(sample()),
        "в файле те же NAL-единицы, что отправил телефон"
    );
}

#[tokio::test]
async fn setup_rejects_bad_input() {
    let (port, _id, _stop, _events) = start(None).await;
    let mut c = connect(port).await;
    // Не plist.
    let r = c
        .send(
            "SETUP",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            b"junk",
        )
        .await;
    assert_eq!(r.status, 400);
    // ekey до обмена FairPlay.
    let mut d = plist::Dictionary::new();
    d.insert("ekey".into(), Value::Data(vec![1; 72]));
    d.insert("eiv".into(), Value::Data(vec![2; 16]));
    let r = c
        .send("SETUP", "rtsp://x/1", None, &bplist(Value::Dictionary(d)))
        .await;
    assert_eq!(r.status, 400);
    // ekey неверной длины.
    let mut d = plist::Dictionary::new();
    d.insert("ekey".into(), Value::Data(vec![1; 71]));
    d.insert("eiv".into(), Value::Data(vec![2; 16]));
    let r = c
        .send("SETUP", "rtsp://x/1", None, &bplist(Value::Dictionary(d)))
        .await;
    assert_eq!(r.status, 400);
    // Видео до ключей – отказ и закрытие.
    let mut st = plist::Dictionary::new();
    st.insert("type".into(), Value::Integer(110.into()));
    st.insert("streamConnectionID".into(), Value::Integer(1.into()));
    let mut d = plist::Dictionary::new();
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
    let r = c
        .send("SETUP", "rtsp://x/1", None, &bplist(Value::Dictionary(d)))
        .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn forged_pair_verify_closes_connection() {
    let (port, _id, _stop, _events) = start(None).await;
    let mut c = connect(port).await;
    c.send("POST", "/pair-setup", None, &[0; 32]).await;
    let phone_x = PublicKey::from(&StaticSecret::from(rand::random::<[u8; 32]>()));
    let phone_ed = SigningKey::from_bytes(&rand::random());
    let body = [
        &[1u8, 0, 0, 0][..],
        phone_x.as_bytes(),
        phone_ed.verifying_key().as_bytes(),
    ]
    .concat();
    c.send("POST", "/pair-verify", None, &body).await;
    let r = c.send("POST", "/pair-verify", None, &[0u8; 68]).await;
    assert_eq!(r.status, 403);
    let mut rest = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), c.stream.read(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "соединение должно закрыться");
}

#[tokio::test]
async fn garbage_gets_400_and_close() {
    let (port, _id, _stop, _events) = start(None).await;
    let mut c = connect(port).await;
    c.stream
        .write_all(b"\x16\x03\x01 hello tls\r\n\r\n")
        .await
        .unwrap();
    let r = c.read().await;
    assert_eq!(r.status, 400);
    let mut rest = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), c.stream.read(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn bad_cseq_is_rejected() {
    let (port, _id, _stop, _events) = start(None).await;
    let mut c = connect(port).await;
    c.stream
        .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: -5\r\n\r\n")
        .await
        .unwrap();
    let r = c.read().await;
    assert_eq!(r.status, 400);
    assert_eq!(r.header("CSeq"), None);
}

/// Приёмник кадров для теста: запоминает, что пришло.
#[derive(Default)]
struct TestSink {
    log: std::sync::Mutex<Vec<String>>,
    units: std::sync::Mutex<Vec<rtsp::AccessUnit>>,
}

impl rtsp::VideoSink for TestSink {
    fn stream_started(&self, stream: u64, title: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("start {stream} {title}"));
    }
    fn access_unit(&self, _stream: u64, au: rtsp::AccessUnit) {
        self.units.lock().unwrap().push(au);
    }
    fn stream_ended(&self, stream: u64) {
        self.log.lock().unwrap().push(format!("end {stream}"));
    }
}

#[tokio::test]
async fn sink_gets_frames_and_pc_can_disconnect() {
    let sink = Arc::new(TestSink::default());
    let (kick_tx, kick_rx) = tokio::sync::watch::channel(0u64);
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            video_sink: Some(rtsp::SharedSink(sink.clone())),
            ..Default::default()
        },
        ServerConfig {
            disconnect: Some(kick_rx),
            ..Default::default()
        },
    )
    .await;
    let mut c = connect(port).await;
    let key = setup_unpaired(&mut c, [4; 72]).await;
    let video_port = setup_video(&mut c, 5).await;
    let mut v = TcpStream::connect(("127.0.0.1", video_port)).await.unwrap();
    send_frames(&mut v, &key, 5).await;

    // Все 24 кадра дошли, первый и кадр после поворота – с новым форматом.
    for _ in 0..100 {
        if sink.units.lock().unwrap().len() == 24 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let units = sink.units.lock().unwrap();
        assert_eq!(units.len(), 24);
        let formats: Vec<_> = units
            .iter()
            .filter_map(|u| u.new_format.map(|f| (f.width, f.height)))
            .collect();
        assert_eq!(formats, [(64, 48), (48, 64)]);
        assert!(units[0].keyframe);
    }
    let started = sink.log.lock().unwrap()[0].clone();
    assert!(
        started.starts_with("start ") && started.ends_with(" iPhone"),
        "{started}"
    );

    // Закрыли окно на ПК: телефон отключён, поток закончен.
    kick_tx.send_modify(|n| *n += 1);
    let mut rest = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), c.stream.read(&mut rest))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0, "RTSP-соединение должно закрыться");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log = sink.log.lock().unwrap().clone();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[1].starts_with("end "), "{log:?}");
}

#[derive(Default)]
struct AudioLog(std::sync::Mutex<Vec<String>>);

impl AudioLog {
    fn push(&self, s: String) {
        self.0.lock().unwrap().push(s);
    }
    fn get(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    async fn wait_for(&self, line: &str) {
        for _ in 0..250 {
            if self.get().iter().any(|l| l == line) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("нет «{line}» в {:?}", self.get());
    }
}

impl rtsp::AudioSink for AudioLog {
    fn stream_started(&self, _stream: u64, f: rtsp::AudioFormat) {
        self.push(format!("start {} {}", f.name(), f.frames_per_packet));
    }
    fn packet(&self, _stream: u64, p: rtsp::AudioPacket) {
        self.push(format!("packet {} {} {:?}", p.seq, p.rtp, p.data));
    }
    fn sync(&self, _stream: u64, rtp: u32, phone_ns: u64) {
        self.push(format!("sync {rtp} {phone_ns}"));
    }
    fn flush(&self, _stream: u64) {
        self.push("flush".into());
    }
    fn stream_ended(&self, _stream: u64) {
        self.push("end".into());
    }
    fn volume(&self, db: f32) {
        self.push(format!("volume {db}"));
    }
}

fn rtp(cipher: &stream::AudioCipher, seq: u16, ts: u32, plain: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, 0x60];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&[0; 4]);
    let mut body = plain.to_vec();
    cipher.encrypt(&mut body);
    p.extend_from_slice(&body);
    p
}

/// Звук как от iPhone: SETUP типа 96, пакеты трижды, пропуск, пересылка,
/// синхронизация, громкость, FLUSH и TEARDOWN только звука.
#[tokio::test]
async fn audio_reaches_sink() {
    let log = Arc::new(AudioLog::default());
    let (port, _id, _stop, mut events) = start_full(
        ReceiverConfig {
            audio_sink: Some(rtsp::SharedAudioSink(log.clone())),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let mut c = connect(port).await;
    let key = setup_unpaired(&mut c, [5; 72]).await;
    let cipher = stream::AudioCipher::new(&key, &[2; 16]);

    let phone_data = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let phone_control = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut st = plist::Dictionary::new();
    st.insert("type".into(), Value::Integer(96.into()));
    st.insert("ct".into(), Value::Integer(8.into()));
    st.insert("spf".into(), Value::Integer(480.into()));
    st.insert(
        "controlPort".into(),
        Value::Integer(u64::from(phone_control.local_addr().unwrap().port()).into()),
    );
    let mut d = plist::Dictionary::new();
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
    let r = c
        .send(
            "SETUP",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let s0 = v.as_dictionary().unwrap()["streams"].as_array().unwrap()[0]
        .as_dictionary()
        .unwrap()
        .clone();
    let data_port = s0["dataPort"].as_unsigned_integer().unwrap() as u16;
    let control_port = s0["controlPort"].as_unsigned_integer().unwrap() as u16;
    phone_data.connect(("127.0.0.1", data_port)).await.unwrap();
    phone_control
        .connect(("127.0.0.1", control_port))
        .await
        .unwrap();
    log.wait_for("start AAC-ELD 480").await;

    // Начало потока: пакеты без звука.
    let mut marker = rtp(&cipher, 1, 0, &[]);
    marker.extend_from_slice(&[0x00, 0x68, 0x34, 0x00]);
    phone_data.send(&marker).await.unwrap();
    // Кадры по 20 байт: первые 16 шифруются, хвост открыт.
    let frame = |n: u8| (0..20).map(|i| n.wrapping_mul(31) ^ i).collect::<Vec<u8>>();
    for seq in [2u16, 2, 3, 2, 3, 6] {
        phone_data
            .send(&rtp(&cipher, seq, u32::from(seq) * 480, &frame(seq as u8)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    expect_event(&mut events, |e| {
        matches!(e, MediaEvent::AudioConnected { .. })
    })
    .await;
    // 4 и 5 потеряны: приёмник просит их переслать.
    let mut req = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), phone_control.recv(&mut req))
        .await
        .expect("нет просьбы о пересылке")
        .unwrap();
    assert_eq!(&req[..n], &[0x80, 0xd5, 0, 0, 0, 4, 0, 2]);
    let mut resent = vec![0x80, 0xd6, 0, 4];
    resent.extend_from_slice(&rtp(&cipher, 4, 4 * 480, &frame(4)));
    phone_control.send(&resent).await.unwrap();
    // Синхронизация: метка 960 – 100,5 с после загрузки телефона.
    let mut sync = vec![0x90, 0xd4, 0, 4];
    sync.extend_from_slice(&960u32.to_be_bytes());
    let ntp = ((stream::clock::SECONDS_1900_TO_1970 + 100) << 32) | 0x8000_0000;
    sync.extend_from_slice(&ntp.to_be_bytes());
    sync.extend_from_slice(&(960u32 + 7497).to_be_bytes());
    phone_control.send(&sync).await.unwrap();
    log.wait_for("sync 960 100500000000").await;

    let r = c
        .send(
            "SET_PARAMETER",
            "rtsp://x/1",
            Some("text/parameters"),
            b"volume: -7.5\r\n",
        )
        .await;
    assert_eq!(r.status, 200);
    c.send("FLUSH", "rtsp://x/1", None, &[]).await;
    let mut d = plist::Dictionary::new();
    let mut st = plist::Dictionary::new();
    st.insert("type".into(), Value::Integer(96.into()));
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
    let r = c
        .send(
            "TEARDOWN",
            "rtsp://x/1",
            Some("application/x-apple-binary-plist"),
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    log.wait_for("end").await;

    let want: Vec<String> = [
        "start AAC-ELD 480".to_owned(),
        // Пакет «нет данных» – пустой: тишина на этом месте.
        "packet 1 0 []".into(),
        format!("packet 2 960 {:?}", frame(2)),
        format!("packet 3 1440 {:?}", frame(3)),
        format!("packet 6 2880 {:?}", frame(6)),
        format!("packet 4 1920 {:?}", frame(4)),
        "sync 960 100500000000".into(),
        "volume -7.5".into(),
        "flush".into(),
        "end".into(),
    ]
    .into();
    assert_eq!(log.get(), want);
}

/// pair-verify (оба шага) ключом `phone_ed`: статус и длина ответа шага 1,
/// статус шага 2 (`None` – шаг 2 не отправлялся).
async fn pair_verify(c: &mut Client, phone_ed: &SigningKey) -> (u16, usize, Option<u16>) {
    let phone_x = StaticSecret::from(rand::random::<[u8; 32]>());
    let phone_x_pub = PublicKey::from(&phone_x);
    let body = [
        &[1u8, 0, 0, 0][..],
        phone_x_pub.as_bytes(),
        phone_ed.verifying_key().as_bytes(),
    ]
    .concat();
    let r = c.send("POST", "/pair-verify", None, &body).await;
    if r.status != 200 || r.body.len() != 96 {
        return (r.status, r.body.len(), None);
    }
    let server_x = PublicKey::from(<[u8; 32]>::try_from(&r.body[..32]).unwrap());
    let shared = phone_x.diffie_hellman(&server_x).to_bytes();
    let mut cipher = pairing::verify_cipher(&shared);
    cipher.apply_keystream(&mut [0u8; 64]);
    let msg = [phone_x_pub.as_bytes().as_slice(), server_x.as_bytes()].concat();
    let mut sig = phone_ed.sign(&msg).to_bytes();
    cipher.apply_keystream(&mut sig);
    let r2 = c
        .send(
            "POST",
            "/pair-verify",
            None,
            &[&[0u8, 0, 0, 0][..], &sig].concat(),
        )
        .await;
    (r.status, r.body.len(), Some(r2.status))
}

/// Шаги 1–2 сопряжения по коду со стороны телефона. Возвращает ответ на шаг 2
/// и ключ сессии SRP.
async fn pin_steps(c: &mut Client, user: &str, pin: &str) -> (Resp, [u8; 40]) {
    use pairing::pin::{m1, session_key, x, BigUint, Group};
    let mut d = plist::Dictionary::new();
    d.insert("method".into(), "pin".into());
    d.insert("user".into(), user.into());
    let ctype = Some("application/x-apple-binary-plist");
    let r = c
        .send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let d = v.as_dictionary().unwrap();
    let big_b = BigUint::from_bytes_be(d.get("pk").unwrap().as_data().unwrap());
    let salt = d.get("salt").unwrap().as_data().unwrap().to_vec();
    assert_eq!(salt.len(), 16);

    let g = Group::rfc5054_2048();
    let a = BigUint::from_bytes_be(&[0x5a; 32]);
    let big_a = g.g().modpow(&a, g.n());
    let x = x(&salt, user.as_bytes(), pin.as_bytes());
    let u = g.u(&big_a, &big_b);
    let kv = (g.k() * g.g().modpow(&x, g.n())) % g.n();
    let s = ((&big_b + g.n() - kv) % g.n()).modpow(&(&a + &u * &x), g.n());
    let k = session_key(&s);
    let proof = m1(&g, user.as_bytes(), &salt, &big_a, &big_b, &k);
    let mut d = plist::Dictionary::new();
    d.insert("pk".into(), Value::Data(big_a.to_bytes_be()));
    d.insert("proof".into(), Value::Data(proof.to_vec()));
    let r = c
        .send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await;
    if r.status == 200 {
        let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
        let m2 = v
            .as_dictionary()
            .unwrap()
            .get("proof")
            .unwrap()
            .as_data()
            .unwrap();
        assert_eq!(m2, pairing::pin::m2(&big_a, &proof, &k), "M2 приёмника");
    }
    (r, k)
}

#[tokio::test]
async fn pin_pairing_end_to_end() {
    // Сколько раз код менялся сам (не по просьбе телефона).
    let rotations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let raised = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (r2, w2) = (rotations.clone(), raised.clone());
    let access = Arc::new(
        rtsp::Access::new(
            true,
            None,
            Box::new(move |p, raise| {
                let n = if raise { &w2 } else { &r2 };
                if p.is_some() {
                    n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }),
        )
        .with_lockout(Duration::from_millis(300)),
    );
    let rotated = || rotations.load(std::sync::atomic::Ordering::Relaxed);
    let (port, id, _stop, _events) = start_full(
        ReceiverConfig {
            access: access.clone(),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let phone_ed = SigningKey::from_bytes(&rand::random());
    let ctype = Some("application/x-apple-binary-plist");

    // Без кода: ни pair-setup, ни pair-verify, ни SETUP.
    let mut c = connect(port).await;
    let r = c
        .send(
            "POST",
            "/pair-setup",
            None,
            phone_ed.verifying_key().as_bytes(),
        )
        .await;
    assert_eq!(r.status, 470);
    assert_eq!(pair_verify(&mut c, &phone_ed).await, (200, 0, None));
    let r = c.send("SETUP", "rtsp://x/1", ctype, &[]).await;
    assert_eq!(r.status, 470);

    // Неверный код: отказ; код остаётся тем же, пока ошибок меньше трёх,
    // на третьей меняется на новый.
    let first = access.current_code().expect("код на экране");
    for attempt in 1..=3 {
        let mut c = connect(port).await;
        assert_eq!(
            c.send("POST", "/pair-pin-start", None, &[]).await.status,
            200
        );
        let pin = access.current_code().expect("код на экране");
        if attempt < 3 {
            assert_eq!(pin, first, "код не меняется после {attempt}-й ошибки");
        }
        let wrong = format!("{:04}", (pin.parse::<u32>().unwrap() + 1) % 10_000);
        let (r, _) = pin_steps(&mut c, "AA:BB:CC:DD:EE:FF", &wrong).await;
        assert_eq!(r.status, 470);
        assert_eq!(
            rotated(),
            usize::from(attempt == 3),
            "после {attempt} ошибок"
        );
    }
    // Окно вперёд – один раз, а не на каждую просьбу кода.
    assert_eq!(raised.load(std::sync::atomic::Ordering::Relaxed), 1);
    // После трёх неверных кодов попытки на паузе – даже с верным кодом.
    let mut c = connect(port).await;
    assert_eq!(pin_step1(&mut c, "AA:BB:CC:DD:EE:FF").await, 470);
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Верный код. Как iPhone: код запрошен в одном соединении, введён в другом.
    let mut c = connect(port).await;
    assert_eq!(
        c.send("POST", "/pair-pin-start", None, &[]).await.status,
        200
    );
    drop(c);
    let mut c = connect(port).await;
    let pin = access.current_code().expect("код на экране");
    let (r, k) = pin_steps(&mut c, "AA:BB:CC:DD:EE:FF", &pin).await;
    assert_eq!(r.status, 200);
    let (key, iv) = pairing::pin::exchange_cipher(&k);
    let (epk, tag) = pairing::pin::seal(&key, &iv, phone_ed.verifying_key().as_bytes());
    let mut d = plist::Dictionary::new();
    d.insert("epk".into(), Value::Data(epk.to_vec()));
    d.insert("authTag".into(), Value::Data(tag.to_vec()));
    let r = c
        .send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let d = v.as_dictionary().unwrap();
    let mut iv2 = iv;
    iv2[15] = iv2[15].wrapping_add(1);
    let ours = pairing::pin::open(
        &key,
        &iv2,
        d.get("epk").unwrap().as_data().unwrap().try_into().unwrap(),
        d.get("authTag")
            .unwrap()
            .as_data()
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .expect("ключ приёмника расшифровывается");
    assert_eq!(ours, id.verifying_key().to_bytes());
    assert_eq!(rotated(), 2, "после сопряжения код заменён");
    assert!(access.is_trusted(&phone_ed.verifying_key().to_bytes()));
    assert_eq!(pair_verify(&mut c, &phone_ed).await, (200, 96, Some(200)));

    // Чужой ключ после сопряжения по коду не проходит.
    let mut c = connect(port).await;
    c.send("POST", "/pair-pin-start", None, &[]).await;
    let pin = access.current_code().unwrap();
    let (r, k) = pin_steps(&mut c, "phone2", &pin).await;
    assert_eq!(r.status, 200);
    let (key, iv) = pairing::pin::exchange_cipher(&k);
    let (epk, tag) = pairing::pin::seal(&key, &iv, &[0x11; 32]);
    let mut d = plist::Dictionary::new();
    d.insert("epk".into(), Value::Data(epk.to_vec()));
    d.insert("authTag".into(), Value::Data(tag.to_vec()));
    c.send(
        "POST",
        "/pair-setup-pin",
        ctype,
        &bplist(Value::Dictionary(d)),
    )
    .await;
    let other = SigningKey::from_bytes(&rand::random());
    assert_eq!(pair_verify(&mut c, &other).await.0, 403);

    // Запомненный телефон в новом соединении – без кода.
    let mut c = connect(port).await;
    assert_eq!(pair_verify(&mut c, &phone_ed).await, (200, 96, Some(200)));
    // А с выключенным кодом – как раньше: без pair-setup отказ.
    access.set_required(false);
    assert_eq!(access.current_code(), None);
    let mut c = connect(port).await;
    assert_eq!(pair_verify(&mut c, &phone_ed).await.0, 400);
}

/// Телефон пропал посреди повтора (оборвался Wi-Fi): ни TEARDOWN, ни
/// закрытия соединения – только тишина. Повтор заканчивается сам.
#[tokio::test]
async fn silent_phone_is_dropped() {
    let sink = Arc::new(TestSink::default());
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            video_sink: Some(rtsp::SharedSink(sink.clone())),
            lost_after: Duration::from_millis(400),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let mut c = connect(port).await;
    // До SETUP видео короткий срок не действует.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let key = setup_unpaired(&mut c, [4; 72]).await;
    let video_port = setup_video(&mut c, 5).await;
    let mut v = TcpStream::connect(("127.0.0.1", video_port)).await.unwrap();
    send_frames(&mut v, &key, 5).await;
    // «Пульс» продлевает сессию.
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(c.send("POST", "/feedback", None, &[]).await.status, 200);
    }
    // Тишина: соединение закрывается, поток кончается.
    let mut rest = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), c.stream.read(&mut rest))
        .await
        .expect("соединение должно закрыться само")
        .unwrap_or(0);
    assert_eq!(n, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log = sink.log.lock().unwrap().clone();
    assert!(log.last().is_some_and(|l| l.starts_with("end ")), "{log:?}");
    drop(v);
}

/// С кодом: ключ доверенного телефона в `/pair-setup` не даёт права пройти
/// pair-verify чужим ключом. Открытый ключ телефона виден в сети при каждом
/// подключении, так что знать его может кто угодно.
#[tokio::test]
async fn trusted_key_in_pair_setup_does_not_open_verify_for_others() {
    let access = Arc::new(rtsp::Access::new(true, None, Box::new(|_, _| {})));
    let trusted = SigningKey::from_bytes(&rand::random());
    access.trust(trusted.verifying_key().to_bytes());
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            access: access.clone(),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;

    let mut c = connect(port).await;
    let r = c
        .send(
            "POST",
            "/pair-setup",
            None,
            trusted.verifying_key().as_bytes(),
        )
        .await;
    assert_eq!(r.status, 200, "pair-setup с ключом доверенного телефона");
    let attacker = SigningKey::from_bytes(&rand::random());
    let (status, len, _) = pair_verify(&mut c, &attacker).await;
    assert!(
        status != 200 || len != 96,
        "pair-verify чужим ключом после pair-setup доверенным: {status}, {len} байт"
    );

    // Сам доверенный телефон по-прежнему проходит.
    let mut c = connect(port).await;
    let r = c
        .send(
            "POST",
            "/pair-setup",
            None,
            trusted.verifying_key().as_bytes(),
        )
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(pair_verify(&mut c, &trusted).await, (200, 96, Some(200)));
}

/// Шаг 1 сопряжения по коду: статус ответа (200 – приёмник готов проверить код).
async fn pin_step1(c: &mut Client, user: &str) -> u16 {
    let mut d = plist::Dictionary::new();
    d.insert("method".into(), "pin".into());
    d.insert("user".into(), user.into());
    c.send(
        "POST",
        "/pair-setup-pin",
        Some("application/x-apple-binary-plist"),
        &bplist(Value::Dictionary(d)),
    )
    .await
    .status
}

/// Перебор кода: после серии неверных кодов попытки на паузе, сколько бы
/// новых соединений ни открывалось. Иначе четыре цифры перебираются за минуты:
/// шанс каждой попытки 1 из 10 000, смена кода его не уменьшает.
#[tokio::test]
async fn pin_guessing_is_throttled_across_connections() {
    let access = Arc::new(rtsp::Access::new(true, None, Box::new(|_, _| {})));
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            access: access.clone(),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let started = std::time::Instant::now();
    let mut checked = 0;
    for _ in 0..20 {
        let mut c = connect(port).await;
        c.send("POST", "/pair-pin-start", None, &[]).await;
        let pin = access.current_code().expect("код на экране");
        let wrong = format!("{:04}", (pin.parse::<u32>().unwrap() + 1) % 10_000);
        if pin_step1(&mut c, "attacker").await != 200 {
            continue;
        }
        drop(c);
        let mut c = connect(port).await;
        let (r, _) = pin_steps(&mut c, "attacker", &wrong).await;
        assert_eq!(r.status, 470);
        checked += 1;
    }
    let per_sec = 20.0 / started.elapsed().as_secs_f64();
    eprintln!("проверено кодов: {checked} из 20, {per_sec:.0} попыток/с");
    assert!(checked <= 3, "проверено {checked} неверных кодов подряд");
}

/// Параллельные попытки: шаг 1 и 2 в десяти соединениях сразу. Проверяется
/// не больше трёх кодов: код меняется один раз, а не после каждой тройки.
#[tokio::test]
async fn parallel_pin_guesses_are_limited() {
    let rotations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r2 = rotations.clone();
    let access = Arc::new(rtsp::Access::new(
        true,
        None,
        Box::new(move |p, raise| {
            if p.is_some() && !raise {
                r2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }),
    ));
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            access: access.clone(),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let pin = access.current_code().unwrap();
    let wrong = format!("{:04}", (pin.parse::<u32>().unwrap() + 1) % 10_000);
    let mut tasks = Vec::new();
    for i in 0..10 {
        let wrong = wrong.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = connect(port).await;
            pin_steps_status(&mut c, &format!("attacker{i}"), &wrong).await
        }));
    }
    for t in tasks {
        let status = t.await.unwrap();
        assert!(matches!(status, None | Some(470)), "{status:?}");
    }
    let rotated = rotations.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        rotated, 1,
        "код менялся {rotated} раз: проверено больше трёх кодов"
    );
}

/// Как [`pin_steps`], но без паники, если шаг 1 отклонён: `None` – шаг 1 не
/// прошёл, иначе статус шага 2 (470 – код проверен и неверен или отклонён).
async fn pin_steps_status(c: &mut Client, user: &str, pin: &str) -> Option<u16> {
    use pairing::pin::{m1, session_key, x, BigUint, Group};
    let mut d = plist::Dictionary::new();
    d.insert("method".into(), "pin".into());
    d.insert("user".into(), user.into());
    let ctype = Some("application/x-apple-binary-plist");
    let r = c
        .send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await;
    if r.status != 200 {
        return None;
    }
    let v = Value::from_reader(Cursor::new(&r.body)).unwrap();
    let d = v.as_dictionary().unwrap();
    let big_b = BigUint::from_bytes_be(d.get("pk").unwrap().as_data().unwrap());
    let salt = d.get("salt").unwrap().as_data().unwrap().to_vec();
    let g = Group::rfc5054_2048();
    let a = BigUint::from_bytes_be(&[0x5a; 32]);
    let big_a = g.g().modpow(&a, g.n());
    let x = x(&salt, user.as_bytes(), pin.as_bytes());
    let u = g.u(&big_a, &big_b);
    let kv = (g.k() * g.g().modpow(&x, g.n())) % g.n();
    let s = ((&big_b + g.n() - kv) % g.n()).modpow(&(&a + &u * &x), g.n());
    let k = session_key(&s);
    let proof = m1(&g, user.as_bytes(), &salt, &big_a, &big_b, &k);
    let mut d = plist::Dictionary::new();
    d.insert("pk".into(), Value::Data(big_a.to_bytes_be()));
    d.insert("proof".into(), Value::Data(proof.to_vec()));
    Some(
        c.send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await
        .status,
    )
}

/// Гонка двух телефонов с одним кодом: оба начали сопряжение, первый
/// закончил – код сменился, и второй с тем же кодом уже не проходит.
#[tokio::test]
async fn one_code_pairs_one_phone() {
    let access = Arc::new(rtsp::Access::new(true, None, Box::new(|_, _| {})));
    let (port, _id, _stop, _events) = start_full(
        ReceiverConfig {
            access: access.clone(),
            ..Default::default()
        },
        ServerConfig::default(),
    )
    .await;
    let pin = access.current_code().unwrap();
    let ctype = Some("application/x-apple-binary-plist");
    // Второй телефон получил разрешение на проверку того же кода.
    let mut second = connect(port).await;
    assert_eq!(pin_step1(&mut second, "phone-b").await, 200);

    let mut first = connect(port).await;
    let (r, k) = pin_steps(&mut first, "phone-a", &pin).await;
    assert_eq!(r.status, 200);
    let phone_a = SigningKey::from_bytes(&rand::random());
    let (key, iv) = pairing::pin::exchange_cipher(&k);
    let (epk, tag) = pairing::pin::seal(&key, &iv, phone_a.verifying_key().as_bytes());
    let mut d = plist::Dictionary::new();
    d.insert("epk".into(), Value::Data(epk.to_vec()));
    d.insert("authTag".into(), Value::Data(tag.to_vec()));
    let r = first
        .send(
            "POST",
            "/pair-setup-pin",
            ctype,
            &bplist(Value::Dictionary(d)),
        )
        .await;
    assert_eq!(r.status, 200);
    assert_ne!(access.current_code().unwrap(), pin, "код использован");

    // Второй с тем же кодом (новое соединение – шаг 1 уже с новым кодом).
    assert_eq!(
        pin_steps_status(&mut second, "phone-b", &pin).await,
        Some(470)
    );
    let mut third = connect(port).await;
    assert_eq!(
        pin_steps_status(&mut third, "phone-b", &pin).await,
        Some(470)
    );
    assert_eq!(access.trusted_count(), 1);
}
