//! Разбор запросов RTSP/HTTP и сборка ответов.
//!
//! Данные приходят от любого устройства в сети, поэтому все размеры
//! ограничены до разбора, а ошибки возвращаются, а не роняют программу.

/// Предел для строки запроса и заголовков вместе.
pub const MAX_HEAD: usize = 8 * 1024;
/// Предел тела. Самые большие тела повтора экрана – plist в SETUP, несколько КБ.
pub const MAX_BODY: usize = 1024 * 1024;
pub const MAX_HEADERS: usize = 32;
pub const MAX_NAME_LEN: usize = 64;
pub const MAX_VALUE_LEN: usize = 1024;
const MAX_METHOD_LEN: usize = 32;
const MAX_URI_LEN: usize = 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("заголовки длиннее {MAX_HEAD} байт")]
    HeadTooLarge,
    #[error("слишком много заголовков или они слишком длинные")]
    HeadersTooLarge,
    #[error("тело {0} байт больше предела {MAX_BODY}")]
    BodyTooLarge(usize),
    #[error("некорректная строка запроса")]
    BadRequestLine,
    #[error("неподдерживаемый протокол «{0}»")]
    BadProtocol(String),
    #[error("некорректный заголовок")]
    BadHeader,
    #[error("некорректный Content-Length")]
    BadContentLength,
}

impl ParseError {
    /// Код ответа, который отправляем перед закрытием соединения.
    pub fn status(&self) -> (u16, &'static str) {
        match self {
            Self::HeadTooLarge | Self::HeadersTooLarge => (431, "Request Header Fields Too Large"),
            Self::BodyTooLarge(_) => (413, "Payload Too Large"),
            _ => (400, "Bad Request"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub protocol: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// Значение заголовка без учёта регистра имени.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Путь без строки запроса (`/info?txtAirPlay` → `/info`).
    pub fn path(&self) -> &str {
        self.uri.split('?').next().unwrap_or("")
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!#$%&'*+^`|~".contains(&b))
}

/// Пытается разобрать один запрос из начала `buf`.
/// `Ok(None)` – данных пока не хватает; `Ok(Some((запрос, сколько байт занял)))`.
pub fn parse_request(buf: &[u8]) -> Result<Option<(Request, usize)>, ParseError> {
    let window = &buf[..buf.len().min(MAX_HEAD + 4)];
    let Some(head_end) = find_head_end(window) else {
        return if buf.len() > MAX_HEAD {
            Err(ParseError::HeadTooLarge)
        } else {
            Ok(None)
        };
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| ParseError::BadHeader)?;
    let mut lines = head.split("\r\n");

    let line = lines.next().ok_or(ParseError::BadRequestLine)?;
    let mut parts = line.split(' ');
    let (Some(method), Some(uri), Some(protocol), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ParseError::BadRequestLine);
    };
    if method.len() > MAX_METHOD_LEN
        || !method.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        || method.is_empty()
        || uri.is_empty()
        || uri.len() > MAX_URI_LEN
        || !uri.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(ParseError::BadRequestLine);
    }
    if !matches!(protocol, "RTSP/1.0" | "HTTP/1.1" | "HTTP/1.0") {
        return Err(ParseError::BadProtocol(protocol.chars().take(16).collect()));
    }

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if headers.len() == MAX_HEADERS {
            return Err(ParseError::HeadersTooLarge);
        }
        let (name, value) = line.split_once(':').ok_or(ParseError::BadHeader)?;
        let value = value.trim();
        if name.len() > MAX_NAME_LEN || value.len() > MAX_VALUE_LEN {
            return Err(ParseError::HeadersTooLarge);
        }
        if !is_token(name) || value.chars().any(|c| c.is_control() && c != '\t') {
            return Err(ParseError::BadHeader);
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            let n: usize = value.parse().map_err(|_| ParseError::BadContentLength)?;
            if content_length.is_some_and(|old| old != n) {
                return Err(ParseError::BadContentLength);
            }
            if n > MAX_BODY {
                return Err(ParseError::BodyTooLarge(n));
            }
            content_length = Some(n);
        }
        headers.push((name.to_owned(), value.to_owned()));
    }

    let body_start = head_end + 4;
    let body_len = content_length.unwrap_or(0);
    if buf.len() < body_start + body_len {
        return Ok(None);
    }
    let body = buf[body_start..body_start + body_len].to_vec();
    let req = Request {
        method: method.to_owned(),
        uri: uri.to_owned(),
        protocol: protocol.to_owned(),
        headers,
        body,
    };
    Ok(Some((req, body_start + body_len)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn ok() -> Self {
        Self::new(200, "OK")
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers
            .push(("Content-Type".to_owned(), content_type.to_owned()));
        self.body = body;
        self
    }

    pub fn get_header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Сериализация как в UxPlay: `Content-Length` пишется, если есть тело
    /// или указан `Content-Type`.
    pub fn to_bytes(&self, protocol: &str) -> Vec<u8> {
        let mut out = format!("{protocol} {} {}\r\n", self.status, self.reason).into_bytes();
        for (k, v) in &self.headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !self.body.is_empty() || self.get_header("Content-Type").is_some() {
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_with_body_and_leftover() {
        let raw = b"POST /pair-setup RTSP/1.0\r\nCSeq: 3\r\ncontent-length: 4\r\nX-Apple-HKP: 3\r\n\r\nabcdGET";
        let (req, used) = parse_request(raw).unwrap().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/pair-setup");
        assert_eq!(req.header("cseq"), Some("3"));
        assert_eq!(req.body, b"abcd");
        assert_eq!(&raw[used..], b"GET");
    }

    #[test]
    fn waits_for_more_data() {
        assert_eq!(
            parse_request(b"GET /info RTSP/1.0\r\nCSeq: 1\r\n"),
            Ok(None)
        );
        assert_eq!(
            parse_request(b"POST /x RTSP/1.0\r\nContent-Length: 10\r\n\r\nabc"),
            Ok(None)
        );
    }

    #[test]
    fn query_string_is_not_part_of_path() {
        let (req, _) = parse_request(b"GET /info?txtAirPlay&txtRAOP RTSP/1.0\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(req.path(), "/info");
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(
            parse_request(b"GET /info\r\n\r\n"),
            Err(ParseError::BadRequestLine)
        );
        assert_eq!(
            parse_request(b"get /info RTSP/1.0\r\n\r\n"),
            Err(ParseError::BadRequestLine)
        );
        assert!(matches!(
            parse_request(b"GET /info SIP/2.0\r\n\r\n"),
            Err(ParseError::BadProtocol(_))
        ));
        assert_eq!(
            parse_request(b"GET / RTSP/1.0\r\nNoColon\r\n\r\n"),
            Err(ParseError::BadHeader)
        );
        assert_eq!(
            parse_request(b"GET / RTSP/1.0\r\nContent-Length: -1\r\n\r\n"),
            Err(ParseError::BadContentLength)
        );
        assert_eq!(
            parse_request(b"GET / RTSP/1.0\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"),
            Err(ParseError::BadContentLength)
        );
        assert_eq!(
            parse_request(b"GET / RTSP/1.0\r\nContent-Length: 99999999\r\n\r\n"),
            Err(ParseError::BodyTooLarge(99_999_999))
        );
    }

    #[test]
    fn enforces_header_limits() {
        assert_eq!(
            parse_request(&vec![b'A'; MAX_HEAD + 1]),
            Err(ParseError::HeadTooLarge)
        );
        let mut many = b"GET / RTSP/1.0\r\n".to_vec();
        for i in 0..=MAX_HEADERS {
            many.extend_from_slice(format!("X-{i}: 1\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        assert_eq!(parse_request(&many), Err(ParseError::HeadersTooLarge));
        let long = format!(
            "GET / RTSP/1.0\r\nX: {}\r\n\r\n",
            "v".repeat(MAX_VALUE_LEN + 1)
        );
        assert_eq!(
            parse_request(long.as_bytes()),
            Err(ParseError::HeadersTooLarge)
        );
    }

    #[test]
    fn serializes_like_uxplay() {
        let r = Response::ok()
            .header("CSeq", "2")
            .body("application/octet-stream", vec![1, 2]);
        assert_eq!(
            r.to_bytes("RTSP/1.0"),
            b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/octet-stream\r\nContent-Length: 2\r\n\r\n\x01\x02"
        );
        assert_eq!(
            Response::ok().to_bytes("RTSP/1.0"),
            b"RTSP/1.0 200 OK\r\n\r\n"
        );
        let empty_typed = Response::ok().body("application/octet-stream", vec![]);
        assert!(String::from_utf8(empty_typed.to_bytes("RTSP/1.0"))
            .unwrap()
            .contains("Content-Length: 0\r\n"));
    }

    #[test]
    fn random_input_never_panics() {
        use rand::{Rng, RngCore};
        let mut rng = rand::thread_rng();
        let seeds: [&[u8]; 3] = [
            b"POST /pair-verify RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 4\r\n\r\nabcd",
            b"GET /info RTSP/1.0\r\n\r\n",
            b"SETUP rtsp://x/1 RTSP/1.0\r\nContent-Length: 0\r\n\r\n",
        ];
        for _ in 0..20_000 {
            let mut buf = seeds[rng.gen_range(0..seeds.len())].to_vec();
            for _ in 0..rng.gen_range(1..6) {
                let i = rng.gen_range(0..buf.len());
                match rng.gen_range(0..3) {
                    0 => buf[i] = rng.gen(),
                    1 => {
                        buf.remove(i);
                    }
                    _ => {
                        let mut extra = vec![0u8; rng.gen_range(1..8)];
                        rng.fill_bytes(&mut extra);
                        buf.splice(i..i, extra);
                    }
                }
                if buf.is_empty() {
                    break;
                }
            }
            if let Ok(Some((_, used))) = parse_request(&buf) {
                assert!(used <= buf.len());
            }
        }
    }
}
