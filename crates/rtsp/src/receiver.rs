//! Обработчики запросов AirPlay: то, чем приёмник отвечает iPhone.
//! Логика повторяет `raop_handlers.h` и `raop.c` UxPlay.

use std::io::Cursor;
use std::net::SocketAddr;

use discovery::txt::{PinMode, ServiceInfo, FEATURES_HI, FEATURES_LO, MODEL, SOURCE_VERSION};
use discovery::DeviceIdentity;
use fairplay::{FairPlay, FairPlayError};
use pairing::pin::PinServer;
use pairing::{PairSession, PairingError};
use plist::{Dictionary, Value};

use tokio::sync::broadcast;

use crate::access::{Access, Ticket};
use crate::audio::{self, AudioChannel, AudioFormat, SharedAudioSink};
use crate::media::{self, MediaEvent, UdpPort, VideoChannel};
use crate::message::{Request, Response};
use crate::server::{Reply, Service};

const BPLIST: &str = "application/x-apple-binary-plist";
const OCTET: &str = "application/octet-stream";
const DISPLAY_UUID: &str = "e0ff8a27-6738-3d56-8a16-cc53aacee925";
const AIRPLAY_PI: &str = "2e388006-13ba-4041-9a67-25dd4a43d536";

/// Во время повтора телефон шлёт `/feedback` каждые ~2 с.
pub const LOST_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    pub name: String,
    pub port: u16,
    pub pin: PinMode,
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    /// Куда писать видео в файлы `.h264`; `None` – не писать.
    pub video_dump_dir: Option<std::path::PathBuf>,
    /// Куда отдавать кадры (декодер и окно); `None` – никуда.
    pub video_sink: Option<media::SharedSink>,
    /// Куда отдавать звук; `None` – принимать, но не играть.
    pub audio_sink: Option<SharedAudioSink>,
    /// Через сколько тишины во время повтора телефон считается пропавшим.
    pub lost_after: std::time::Duration,
    /// Нужен ли код и какие телефоны уже сопряжены. `pin` выше – только
    /// начальное значение для объявления в сети.
    pub access: std::sync::Arc<Access>,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            name: "RepeatMyScreen".into(),
            port: discovery::txt::DEFAULT_PORT,
            pin: PinMode::None,
            width: 1920,
            height: 1080,
            max_fps: 60,
            video_dump_dir: None,
            video_sink: None,
            audio_sink: None,
            access: std::sync::Arc::new(Access::open()),
            lost_after: LOST_AFTER,
        }
    }
}

pub struct Receiver {
    identity: DeviceIdentity,
    config: ReceiverConfig,
    /// Имя для `/info`; меняется на лету, когда ПК переименовали.
    name: std::sync::Mutex<String>,
    events: broadcast::Sender<MediaEvent>,
}

/// Ключи, полученные в первом SETUP.
#[derive(Clone)]
pub struct StreamKeys {
    /// Ключ сессии: ключ FairPlay, захэшированный с общим секретом сопряжения.
    pub aes_key: [u8; 16],
    /// IV для AES-CBC звука.
    pub aes_iv: [u8; 16],
}

/// Состояние одного соединения с телефоном. При удалении закрываются и его потоки.
pub struct Session {
    peer: SocketAddr,
    pairing: PairSession,
    fairplay: FairPlay,
    keys: Option<StreamKeys>,
    timing: Option<UdpPort>,
    video: Option<VideoChannel>,
    audio: Option<AudioChannel>,
    /// Имя телефона из первого SETUP.
    phone_name: Option<String>,
    /// Сопряжение по коду в процессе и разрешение на проверку кода.
    pin_server: Option<(PinServer, Ticket)>,
}

impl Session {
    pub fn pairing(&self) -> &PairSession {
        &self.pairing
    }
    pub fn fairplay(&self) -> &FairPlay {
        &self.fairplay
    }
    pub fn keys(&self) -> Option<&StreamKeys> {
        self.keys.as_ref()
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn uint(v: Option<&Value>) -> Option<u64> {
    v?.as_unsigned_integer()
}

impl Receiver {
    pub fn new(identity: DeviceIdentity, config: ReceiverConfig) -> Self {
        if config.pin != PinMode::None {
            config.access.set_required(true);
        }
        let airplay = ServiceInfo::airplay(&identity, &config.name, config.port, config.pin);
        Self {
            name: std::sync::Mutex::new(airplay.instance_name),
            identity,
            config,
            events: broadcast::channel(64).0,
        }
    }

    /// Имя ПК, которое видят телефоны.
    pub fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Переименовать ПК. Объявление в сети меняет вызывающий.
    pub fn set_name(&self, name: &str) {
        *self.name.lock().unwrap_or_else(|p| p.into_inner()) = name.to_owned();
    }

    /// Режим кода для объявления в сети.
    pub fn pin_mode(&self) -> PinMode {
        if self.config.access.required() {
            PinMode::OnscreenPin
        } else {
            PinMode::None
        }
    }

    /// Подписка на события медиа (подключение видео, проверка ключа, конец потока).
    pub fn subscribe(&self) -> broadcast::Receiver<MediaEvent> {
        self.events.subscribe()
    }

    fn info(&self, req: &Request) -> Response {
        let content_type = req.header("Content-Type");
        let cseq = req.header("CSeq");
        let mut d = Dictionary::new();

        // Первый GET /info присылает plist {"qualifier": ["txtAirPlay"]}.
        let mut want_airplay = false;
        let mut want_raop = false;
        if content_type.is_some_and(|c| c.contains(BPLIST)) {
            let q = Value::from_reader(Cursor::new(&req.body))
                .ok()
                .and_then(|v| {
                    v.as_dictionary()?
                        .get("qualifier")?
                        .as_array()?
                        .first()?
                        .as_string()
                        .map(str::to_owned)
                });
            want_airplay = q.as_deref() == Some("txtAirPlay");
            want_raop = q.as_deref() == Some("txtRAOP");
        }
        // Запрос после маяка Bluetooth LE: без CSeq, квалификатор в URL.
        if cseq.is_none() {
            want_airplay = req.uri.contains("txtAirPlay");
            want_raop = req.uri.contains("txtRAOP");
        }
        // TXT – как в объявлении сейчас: имя и режим кода меняются на лету.
        let (name, pin) = (self.name(), self.pin_mode());
        let port = self.config.port;
        let wire =
            |s: ServiceInfo| Value::Data(s.txt.to_wire().expect("TXT проверены тестами discovery"));
        if want_airplay {
            let s = ServiceInfo::airplay(&self.identity, &name, port, pin);
            d.insert("txtAirPlay".into(), wire(s));
        }
        if want_raop {
            let s = ServiceInfo::raop(&self.identity, &name, port, pin);
            d.insert("txtRAOP".into(), wire(s));
        }

        if content_type.is_none() {
            let mac = self.identity.device_id();
            let features = (u64::from(FEATURES_HI) << 32) | u64::from(FEATURES_LO);
            d.insert("deviceID".into(), mac.clone().into());
            d.insert("macAddress".into(), mac.into());
            d.insert(
                "pk".into(),
                Value::Data(self.identity.verifying_key().to_bytes().to_vec()),
            );
            d.insert("features".into(), Value::Integer(features.into()));
            d.insert("name".into(), self.name().into());
            d.insert("pi".into(), AIRPLAY_PI.into());
            d.insert("vv".into(), Value::Integer(2.into()));
            d.insert("statusFlags".into(), Value::Integer(68.into()));
            d.insert("keepAliveLowPower".into(), true.into());
            d.insert("sourceVersion".into(), SOURCE_VERSION.into());
            d.insert("keepAliveSendStatsAsBody".into(), true.into());
            d.insert("model".into(), MODEL.into());

            if cseq.is_some() {
                d.insert("initialVolume".into(), Value::Real(0.0));
                let latency = |ty: u64| {
                    let mut l = Dictionary::new();
                    l.insert("type".into(), Value::Integer(ty.into()));
                    l.insert("audioType".into(), "default".into());
                    l.insert("inputLatencyMicros".into(), Value::Integer(0.into()));
                    l.insert("outputLatencyMicros".into(), false.into());
                    Value::Dictionary(l)
                };
                d.insert(
                    "audioLatencies".into(),
                    Value::Array(vec![latency(100), latency(101)]),
                );
                let format = |ty: u64| {
                    let mut f = Dictionary::new();
                    f.insert("type".into(), Value::Integer(ty.into()));
                    f.insert(
                        "audioInputFormats".into(),
                        Value::Integer(0x3ff_fffc.into()),
                    );
                    f.insert(
                        "audioOutputFormats".into(),
                        Value::Integer(0x3ff_fffc.into()),
                    );
                    Value::Dictionary(f)
                };
                d.insert(
                    "audioFormats".into(),
                    Value::Array(vec![format(100), format(101)]),
                );

                let c = &self.config;
                let mut disp = Dictionary::new();
                disp.insert("uuid".into(), DISPLAY_UUID.into());
                disp.insert("widthPhysical".into(), Value::Integer(0.into()));
                disp.insert("heightPhysical".into(), Value::Integer(0.into()));
                disp.insert("width".into(), Value::Integer(c.width.into()));
                disp.insert("height".into(), Value::Integer(c.height.into()));
                disp.insert("widthPixels".into(), Value::Integer(c.width.into()));
                disp.insert("heightPixels".into(), Value::Integer(c.height.into()));
                disp.insert("rotation".into(), false.into());
                disp.insert(
                    "refreshRate".into(),
                    Value::Real(1.0 / f64::from(c.max_fps)),
                );
                disp.insert("maxFPS".into(), Value::Integer(c.max_fps.into()));
                disp.insert("overscanned".into(), false.into());
                disp.insert("features".into(), Value::Integer(14.into()));
                d.insert(
                    "displays".into(),
                    Value::Array(vec![Value::Dictionary(disp)]),
                );
            }
        }
        Response::ok().body(BPLIST, to_bplist(d))
    }
}

fn to_bplist(d: Dictionary) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d))
        .expect("запись plist в память не падает");
    out
}

trait WithLog {
    fn with_log(self, e: impl std::fmt::Display) -> Self;
}

impl WithLog for Reply {
    fn with_log(self, e: impl std::fmt::Display) -> Self {
        tracing::error!("{e}");
        self
    }
}

/// Отказ в сопряжении по коду; телефон скажет, что код неверный.
fn auth_failure() -> Response {
    Response::new(470, "Client Authentication Failure")
}

fn plist_dict(body: &[u8]) -> Option<Dictionary> {
    Value::from_reader(Cursor::new(body))
        .ok()?
        .into_dictionary()
}

impl Receiver {
    /// Можно ли продолжать pair-verify. С кодом: шаг 1 без сопряжения в этом
    /// соединении пропускаем только для запомненного телефона.
    fn verify_allowed(&self, s: &mut Session, body: &[u8]) -> bool {
        let access = &self.config.access;
        if !access.required() || s.pairing.state() != pairing::State::Initial {
            return true;
        }
        let key = (body.first() == Some(&1) && body.len() == 68)
            .then(|| <[u8; 32]>::try_from(&body[36..68]).expect("длина проверена"));
        match key {
            Some(k) if access.is_trusted(&k) => {
                tracing::info!(peer = %s.peer, "pair-verify: телефон уже сопряжён по коду");
                s.pairing.allow_verify();
                true
            }
            _ => {
                tracing::info!(peer = %s.peer, "pair-verify: телефон не сопряжён – нужен код");
                false
            }
        }
    }

    /// `POST /pair-setup-pin`: три шага SRP (см. [`pairing::pin`]).
    fn pair_setup_pin(&self, s: &mut Session, req: &Request) -> Reply {
        let access = &self.config.access;
        let fail = |s: &mut Session, why: String| {
            tracing::warn!(peer = %s.peer, "сопряжение по коду: {why}");
            s.pin_server = None;
            Reply::from(auth_failure())
        };
        let Some(d) = plist_dict(&req.body) else {
            return fail(s, "тело не plist".into());
        };
        let data = |k: &str| d.get(k).and_then(Value::as_data);
        if let (Some(method), Some(user)) = (
            d.get("method").and_then(Value::as_string),
            d.get("user").and_then(Value::as_string),
        ) {
            if method != "pin" {
                return fail(s, format!("способ «{method}» вместо «pin»"));
            }
            // iPhone просит код (/pair-pin-start) в одном соединении, а вводит
            // его часто уже в новом: код общий, тот, что сейчас на экране.
            let ticket = match access.ticket() {
                Ok(t) => t,
                Err(e) => return fail(s, e.to_string()),
            };
            tracing::info!(peer = %s.peer, user, "сопряжение по коду: шаг 1");
            let srv = PinServer::new(user, &ticket.code);
            let mut res = Dictionary::new();
            res.insert("pk".into(), Value::Data(srv.public_key()));
            res.insert("salt".into(), Value::Data(srv.salt().to_vec()));
            s.pin_server = Some((srv, ticket));
            return Response::ok().body(BPLIST, to_bplist(res)).into();
        }
        if let (Some(a), Some(proof)) = (data("pk"), data("proof")) {
            let Some((srv, ticket)) = s.pin_server.as_mut() else {
                return fail(s, "шаг 2 до шага 1".into());
            };
            // Попытка тратится до проверки: так параллельные соединения не
            // проверят больше кодов, чем положено.
            if let Err(e) = access.begin_attempt(ticket) {
                return fail(s, e.to_string());
            }
            return match srv.verify(a, proof) {
                Ok(m2) => {
                    tracing::info!(peer = %s.peer, "сопряжение по коду: код верный");
                    let mut res = Dictionary::new();
                    res.insert("proof".into(), Value::Data(m2.to_vec()));
                    Response::ok().body(BPLIST, to_bplist(res)).into()
                }
                Err(e) => {
                    access.code_rejected(ticket);
                    fail(s, e.to_string())
                }
            };
        }
        if let (Some(epk), Some(tag)) = (data("epk"), data("authTag")) {
            let Some((srv, _)) = s.pin_server.as_mut() else {
                return fail(s, "шаг 3 до шага 1".into());
            };
            let ours = self.identity.verifying_key().to_bytes();
            return match srv.exchange(epk, tag, &ours) {
                Ok(pairing::pin::Exchanged {
                    phone_key: theirs,
                    sealed,
                    tag: our_tag,
                }) => {
                    tracing::info!(peer = %s.peer, "сопряжение по коду: телефон сопряжён и запомнен");
                    s.pin_server = None;
                    access.code_used();
                    access.trust(theirs);
                    s.pairing.pin_paired(theirs);
                    let mut res = Dictionary::new();
                    res.insert("epk".into(), Value::Data(sealed.to_vec()));
                    res.insert("authTag".into(), Value::Data(our_tag.to_vec()));
                    Response::ok().body(BPLIST, to_bplist(res)).into()
                }
                Err(e) => fail(s, e.to_string()),
            };
        }
        fail(s, "непонятный шаг".into())
    }
}

fn pairing_error(stage: &str, e: PairingError) -> Reply {
    match e {
        // Телефон помнит прошлое подключение и пробует сразу pair-verify.
        // Отказываем – и он, как с UxPlay, проходит сопряжение заново.
        PairingError::OutOfOrder(_, pairing::State::Initial) => {
            tracing::info!("{stage}: телефон пропустил pair-setup – попросим пройти заново");
        }
        _ => tracing::warn!("{stage}: {e}"),
    }
    match e {
        // Чужая подпись – дальше не разговариваем.
        PairingError::BadSignature | PairingError::BadPeerKey => {
            Reply::closing(Response::new(403, "Forbidden"))
        }
        _ => Response::new(400, "Bad Request").into(),
    }
}

/// Тело как текст для журнала: plist – в XML, текст – как есть, остальное – длиной.
pub fn describe_body(content_type: Option<&str>, body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    if content_type.is_some_and(|c| c.contains("plist")) {
        if let Ok(v) = Value::from_reader(Cursor::new(body)) {
            let mut xml = Vec::new();
            if v.to_writer_xml(&mut xml).is_ok() {
                let s = String::from_utf8_lossy(&xml);
                return s.chars().take(4000).collect();
            }
        }
    }
    if content_type.is_some_and(|c| c.starts_with("text/")) {
        return String::from_utf8_lossy(body).chars().take(1000).collect();
    }
    format!("<{} байт>", body.len())
}

impl Service for Receiver {
    type Session = Session;

    fn open(&self, peer: SocketAddr) -> Session {
        Session {
            peer,
            pairing: PairSession::new(self.identity.signing_key().clone()),
            fairplay: FairPlay::new(),
            keys: None,
            timing: None,
            video: None,
            audio: None,
            phone_name: None,
            pin_server: None,
        }
    }

    fn read_timeout(&self, s: &Session) -> Option<std::time::Duration> {
        (s.video.is_some() || s.audio.is_some()).then_some(self.config.lost_after)
    }

    fn handle(&self, s: &mut Session, req: &Request) -> Reply {
        // «Пульс» телефона приходит каждые 2 с – в обычный журнал его не пишем.
        if req.uri == "/feedback" {
            tracing::debug!(peer = %s.peer, "{} {}", req.method, req.uri);
        } else {
            tracing::info!(peer = %s.peer, "{} {}", req.method, req.uri);
        }
        tracing::debug!(headers = ?req.headers, body = %describe_body(req.header("Content-Type"), &req.body), "запрос");

        // CSeq попадает в ответ, поэтому принимаем только неотрицательное число.
        let cseq = match req.header("CSeq").map(str::parse::<u32>) {
            None => None,
            Some(Ok(n)) => Some(n),
            Some(Err(_)) => {
                tracing::warn!("некорректный CSeq, закрываю соединение");
                return Reply::closing(Response::new(400, "Bad Request"));
            }
        };

        let mut reply = self.dispatch(s, req);
        let r = &mut reply.response;
        if cseq.is_some() && req.method != "RECORD" {
            r.headers
                .push(("Audio-Jack-Status".into(), "connected; type=digital".into()));
        }
        r.headers
            .push(("Server".into(), format!("AirTunes/{SOURCE_VERSION}")));
        if let Some(n) = cseq {
            r.headers.push(("CSeq".into(), n.to_string()));
        }
        tracing::debug!(status = r.status, headers = ?r.headers,
            body = %describe_body(r.get_header("Content-Type"), &r.body), "ответ");
        reply
    }
}

impl Receiver {
    fn setup(&self, s: &mut Session, req: &Request) -> Reply {
        if self.config.access.required() && s.pairing.state() != pairing::State::Verified {
            tracing::warn!(peer = %s.peer, "SETUP без сопряжения по коду – отказ");
            return Reply::closing(auth_failure());
        }
        let bad = |why: String| {
            tracing::warn!("SETUP: {why}");
            Reply::from(Response::new(400, "Bad Request"))
        };
        let Ok(root) = Value::from_reader(Cursor::new(&req.body)) else {
            return bad("тело не plist".into());
        };
        let Some(d) = root.as_dictionary() else {
            return bad("plist не словарь".into());
        };
        let mut res = Dictionary::new();
        let mut notes = Vec::new();
        let peer_ip = s.peer.ip();

        // Первый SETUP: ключи и синхронизация времени.
        if let (Some(ekey), Some(eiv)) = (
            d.get("ekey").and_then(Value::as_data),
            d.get("eiv").and_then(Value::as_data),
        ) {
            let name = d.get("name").and_then(Value::as_string).unwrap_or("?");
            let model = d.get("model").and_then(Value::as_string).unwrap_or("?");
            tracing::info!(peer = %s.peer, "подключается «{name}» ({model})");
            s.phone_name = d.get("name").and_then(Value::as_string).map(str::to_owned);

            let (Ok(ekey), Ok(eiv)) = (<&[u8; 72]>::try_from(ekey), <[u8; 16]>::try_from(eiv))
            else {
                return bad(format!(
                    "длины ekey/eiv {}/{} вместо 72/16",
                    ekey.len(),
                    eiv.len()
                ));
            };
            let fp_key = match s.fairplay.decrypt_key(ekey) {
                Ok(k) => k,
                Err(e) => return bad(e.to_string()),
            };
            let secret = s.pairing.shared_secret();
            if secret.is_none() {
                tracing::warn!("SETUP без сопряжения: ключ используется без хэша");
            }
            let aes_key = stream::session_key(&fp_key, secret);
            tracing::debug!(fairplay_key = %hex(&fp_key), aes_key = %hex(&aes_key), eiv = %hex(&eiv), "ключи сессии");
            notes.push(format!(
                "keys fairplay_key={} aes_key={} eiv={} ecdh_secret={}",
                hex(&fp_key),
                hex(&aes_key),
                hex(&eiv),
                secret.map(|x| hex(x)).unwrap_or_default()
            ));
            s.keys = Some(StreamKeys {
                aes_key,
                aes_iv: eiv,
            });

            match d.get("timingProtocol").and_then(Value::as_string) {
                None | Some("NTP") => {}
                Some(other) => {
                    tracing::warn!(
                        "телефон просит синхронизацию «{other}», поддерживается только NTP"
                    )
                }
            }
            let remote_timing = uint(d.get("timingPort")).unwrap_or(0);
            let timing = match UdpPort::bind_like(peer_ip) {
                Ok(t) => t,
                Err(e) => {
                    return Reply::closing(Response::new(500, "Internal Server Error")).with_log(e)
                }
            };
            tracing::debug!(
                remote_timing,
                local_timing = timing.port(),
                "порты синхронизации"
            );
            res.insert(
                "timingPort".into(),
                Value::Integer(u64::from(timing.port()).into()),
            );
            res.insert("eventPort".into(), Value::Integer(0.into()));
            s.timing = Some(timing);
        }

        // Потоки: 110 – видео повтора экрана, 96 – звук.
        if let Some(streams) = d.get("streams").and_then(Value::as_array) {
            let mut out = Vec::new();
            for st in streams {
                let st = st.as_dictionary();
                match uint(st.and_then(|x| x.get("type"))) {
                    Some(110) => {
                        let Some(keys) = s.keys.clone() else {
                            tracing::warn!("SETUP видео до SETUP с ключами");
                            return Reply::closing(Response::new(400, "Bad Request"));
                        };
                        let id = st
                            .and_then(|x| x.get("streamConnectionID"))
                            .and_then(|v| match v {
                                Value::Integer(i) => i
                                    .as_signed()
                                    .map(i128::from)
                                    .or_else(|| i.as_unsigned().map(i128::from)),
                                _ => None,
                            })
                            .and_then(stream::stream_connection_id);
                        let Some(id) = id else {
                            return bad("нет streamConnectionID".into());
                        };
                        notes.push(format!("video streamConnectionID={id}"));
                        let video = match media::start_video(
                            peer_ip,
                            keys.aes_key,
                            id,
                            self.events.clone(),
                            media::VideoOptions {
                                dump_dir: self.config.video_dump_dir.clone(),
                                sink: self.config.video_sink.clone(),
                                title: s.phone_name.clone().unwrap_or_else(|| "iPhone".into()),
                            },
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                return Reply::closing(Response::new(500, "Internal Server Error"))
                                    .with_log(e)
                            }
                        };
                        tracing::info!(port = video.port(), "видео: жду поток");
                        let mut r = Dictionary::new();
                        r.insert(
                            "dataPort".into(),
                            Value::Integer(u64::from(video.port()).into()),
                        );
                        r.insert("type".into(), Value::Integer(110.into()));
                        out.push(Value::Dictionary(r));
                        s.video = Some(video);
                    }
                    Some(96) => {
                        let Some(keys) = s.keys.clone() else {
                            tracing::warn!("SETUP звука до SETUP с ключами");
                            return Reply::closing(Response::new(400, "Bad Request"));
                        };
                        let format = AudioFormat {
                            codec: uint(st.and_then(|x| x.get("ct"))).unwrap_or(0),
                            frames_per_packet: uint(st.and_then(|x| x.get("spf")))
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(0),
                        };
                        let remote_control = uint(st.and_then(|x| x.get("controlPort")))
                            .and_then(|v| u16::try_from(v).ok())
                            .unwrap_or(0);
                        // Старый поток закрываем до нового: приёмник играет один.
                        s.audio = None;
                        let supported = format.codec == AudioFormat::AAC_ELD;
                        if !supported {
                            tracing::warn!(
                                ct = format.codec,
                                "звук: формат {} не поддерживается, звука не будет",
                                format.name()
                            );
                        }
                        let started = UdpPort::bind_like(peer_ip)
                            .and_then(|d| Ok((d, UdpPort::bind_like(peer_ip)?)))
                            .and_then(|(data, control)| {
                                audio::start_audio(
                                    peer_ip,
                                    data,
                                    control,
                                    keys.aes_key,
                                    keys.aes_iv,
                                    self.events.clone(),
                                    audio::AudioOptions {
                                        format,
                                        remote_control_port: remote_control,
                                        sink: self.config.audio_sink.clone().filter(|_| supported),
                                    },
                                )
                            });
                        let channel = match started {
                            Ok(c) => c,
                            Err(e) => {
                                return Reply::closing(Response::new(500, "Internal Server Error"))
                                    .with_log(e)
                            }
                        };
                        tracing::info!(
                            codec = format.name(),
                            spf = format.frames_per_packet,
                            data = channel.data_port(),
                            control = channel.control_port(),
                            "звук: жду поток"
                        );
                        let mut r = Dictionary::new();
                        r.insert(
                            "dataPort".into(),
                            Value::Integer(u64::from(channel.data_port()).into()),
                        );
                        r.insert(
                            "controlPort".into(),
                            Value::Integer(u64::from(channel.control_port()).into()),
                        );
                        r.insert("type".into(), Value::Integer(96.into()));
                        out.push(Value::Dictionary(r));
                        s.audio = Some(channel);
                    }
                    other => {
                        tracing::warn!(?other, "SETUP: неизвестный тип потока");
                        return Reply::closing(Response::new(400, "Bad Request"));
                    }
                }
            }
            res.insert("streams".into(), Value::Array(out));
        }

        let mut reply = Reply::from(Response::ok().body(BPLIST, to_bplist(res)));
        reply.notes = notes;
        reply
    }

    fn teardown(&self, s: &mut Session, req: &Request) -> Reply {
        let types: Vec<u64> = Value::from_reader(Cursor::new(&req.body))
            .ok()
            .and_then(|v| v.as_dictionary()?.get("streams")?.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|st| uint(st.as_dictionary()?.get("type")))
            .collect();
        tracing::info!(?types, "TEARDOWN");
        if types.contains(&96) {
            s.audio = None;
        }
        if types.contains(&110) {
            s.video = None;
        }
        if types.is_empty() {
            s.audio = None;
            s.video = None;
            s.timing = None;
        }
        Response::ok().header("Connection", "close").into()
    }

    fn dispatch(&self, s: &mut Session, req: &Request) -> Reply {
        match (req.method.as_str(), req.path()) {
            ("GET", "/info") => self.info(req).into(),
            ("OPTIONS", _) => Response::ok()
                .header(
                    "Public",
                    "SETUP, RECORD, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER",
                )
                .into(),
            ("POST", "/pair-pin-start") => {
                tracing::info!(peer = %s.peer, "телефон просит код – он на экране ПК");
                self.config.access.code_for_phone();
                s.pin_server = None;
                Response::ok().into()
            }
            ("POST", "/pair-setup-pin") => self.pair_setup_pin(s, req),
            ("POST", "/pair-setup")
                if self.config.access.required()
                    && !<[u8; 32]>::try_from(req.body.as_slice())
                        .is_ok_and(|k| self.config.access.is_trusted(&k)) =>
            {
                tracing::warn!(peer = %s.peer, "pair-setup без кода от несопряжённого телефона – отказ");
                auth_failure().into()
            }
            ("POST", "/pair-verify") if !self.verify_allowed(s, &req.body) => {
                // Как UxPlay: пустой ответ, телефон пойдёт за кодом.
                Response::ok().into()
            }
            ("POST", "/pair-setup") => match s.pairing.pair_setup(&req.body) {
                Ok(pk) => {
                    // С кодом сюда доходит только ключ запомненного телефона.
                    // Он и обязан прийти в pair-verify: иначе ключ, увиденный в
                    // сети, открыл бы вход любому ключу.
                    if self.config.access.required() {
                        if let Ok(k) = <[u8; 32]>::try_from(req.body.as_slice()) {
                            s.pairing.expect_peer(k);
                        }
                    }
                    Response::ok().body(OCTET, pk.to_vec()).into()
                }
                Err(e) => pairing_error("pair-setup", e),
            },
            ("POST", "/pair-verify") => match s.pairing.pair_verify(&req.body) {
                Ok(body) if body.is_empty() => {
                    tracing::info!(peer = %s.peer, "pair-verify: подпись телефона проверена");
                    Response::ok().body(OCTET, body).into()
                }
                Ok(body) => Response::ok().body(OCTET, body).into(),
                Err(e) => pairing_error("pair-verify", e),
            },
            ("POST", "/fp-setup") => match s.fairplay.fp_setup(&req.body) {
                Ok(body) => {
                    if s.fairplay.key_message().is_some() {
                        tracing::info!(peer = %s.peer, "fp-setup: обмен FairPlay завершён");
                    }
                    Response::ok().body(OCTET, body).into()
                }
                Err(e @ FairPlayError::UnsupportedVersion(_)) => {
                    tracing::warn!("fp-setup: {e}");
                    Response::new(501, "Not Implemented").into()
                }
                Err(e) => {
                    tracing::warn!("fp-setup: {e}");
                    Response::new(400, "Bad Request").into()
                }
            },
            ("POST", "/feedback") | ("POST", "/audioMode") => Response::ok().into(),
            ("SETUP", _) => self.setup(s, req),
            ("GET_PARAMETER", _) => match req.header("Content-Type") {
                None => Response::new(451, "Parameter not understood").into(),
                Some(ct)
                    if ct == "text/parameters"
                        && req.body.windows(8).any(|w| w == b"volume\r\n") =>
                {
                    Response::ok()
                        .body(
                            "text/parameters",
                            format!("volume: {:9.6}\r\n", 0.0).into_bytes(),
                        )
                        .into()
                }
                Some(_) => Response::ok().into(),
            },
            ("SET_PARAMETER", _) => match req.header("Content-Type") {
                None => Response::new(451, "Parameter not understood").into(),
                Some(_) => {
                    if let Some(v) = std::str::from_utf8(&req.body)
                        .ok()
                        .and_then(|b| b.strip_prefix("volume: "))
                    {
                        match v.trim().parse::<f32>() {
                            Ok(db) => {
                                tracing::info!("громкость: {db} дБ");
                                if let Some(sink) = &self.config.audio_sink {
                                    sink.0.volume(db);
                                }
                            }
                            Err(_) => tracing::warn!("громкость не разобрана: {}", v.trim()),
                        }
                    }
                    Response::ok().into()
                }
            },
            ("TEARDOWN", _) => self.teardown(s, req),
            ("FLUSH", _) => {
                tracing::debug!(rtp_info = ?req.header("RTP-Info"), "FLUSH");
                if let Some(a) = &s.audio {
                    a.flush();
                }
                Response::ok().into()
            }
            ("RECORD", _) => Response::ok().into(),
            ("GET" | "POST" | "PUT", path) => {
                tracing::info!("необработанный запрос {} {path}", req.method);
                Response::ok().into()
            }
            _ => Response::new(501, "Not Implemented").into(),
        }
    }
}
