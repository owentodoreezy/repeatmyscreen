//! Пакеты TCP-потока видео: 128 байт заголовка + данные.
//!
//! Заголовок (по `raop_rtp_mirror.c` UxPlay):
//! - `[0..4]` размер данных, u32 LE;
//! - `[4]` тип: 0 – кадр (зашифрован), 1 – SPS/PPS (не зашифрован),
//!   2 – «пульс» старого протокола, 5 – отчёт о потоке;
//! - `[5]` 0x10 у ключевого кадра (IDR);
//! - `[6..8]` «опция»; `[8..16]` время NTP телефона, u64 LE.
//!
//! У пакета SPS/PPS в заголовке ещё и размеры экрана – числа f32 LE:
//! `[16..24]` исходный экран, `[56..64]` размер видео. Опция `0x56` (или `0x5e`)
//! в `[6]` значит, что телефон приостанавливает поток (экран заблокирован).

use tokio::io::{AsyncRead, AsyncReadExt};

pub const HEADER_LEN: usize = 128;
/// Предел как в UxPlay: больше – значит поток испорчен.
pub const MAX_PAYLOAD: usize = 32 * 1024 * 1024;
/// Сколько выделять заранее: обычный кадр iPhone – десятки килобайт, ключевой – до ~1 МБ.
const PREALLOC: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    Frame { keyframe: bool },
    CodecConfig,
    Heartbeat,
    Report,
    Other(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketHeader {
    pub payload_size: usize,
    pub kind: PacketKind,
    pub option: u16,
    pub ntp_timestamp: u64,
    pub raw: [u8; HEADER_LEN],
}

#[derive(Debug, thiserror::Error)]
pub enum PacketError {
    #[error("размер данных {0} больше предела {MAX_PAYLOAD}")]
    TooLarge(usize),
    #[error("поток оборвался посреди пакета")]
    Truncated,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl PacketHeader {
    pub fn parse(raw: [u8; HEADER_LEN]) -> Result<Self, PacketError> {
        let size = u32::from_le_bytes(raw[0..4].try_into().expect("4 байта")) as usize;
        if size > MAX_PAYLOAD {
            return Err(PacketError::TooLarge(size));
        }
        let kind = match raw[4] {
            0 => PacketKind::Frame {
                keyframe: raw[5] & 0x10 != 0,
            },
            1 => PacketKind::CodecConfig,
            2 => PacketKind::Heartbeat,
            5 => PacketKind::Report,
            t => PacketKind::Other(t),
        };
        Ok(Self {
            payload_size: size,
            kind,
            option: u16::from_le_bytes([raw[6], raw[7]]),
            ntp_timestamp: u64::from_le_bytes(raw[8..16].try_into().expect("8 байт")),
            raw,
        })
    }

    /// Размер видео из заголовка пакета SPS/PPS (ширина, высота).
    pub fn video_size(&self) -> Option<(u32, u32)> {
        if self.kind != PacketKind::CodecConfig {
            return None;
        }
        let f = |at: usize| {
            let v = f32::from_le_bytes(self.raw[at..at + 4].try_into().expect("4 байта"));
            (v.is_finite() && (1.0..=65535.0).contains(&v)).then_some(v as u32)
        };
        Some((f(56)?, f(60)?))
    }

    /// Телефон сообщает, что приостанавливает поток (блокировка экрана).
    pub fn stream_paused(&self) -> bool {
        self.kind == PacketKind::CodecConfig && matches!(self.raw[6], 0x56 | 0x5e)
    }

    /// Зашифрованы только кадры.
    pub fn is_encrypted(&self) -> bool {
        matches!(self.kind, PacketKind::Frame { .. })
    }
}

/// Читает следующий пакет. `Ok(None)` – телефон закрыл поток между пакетами.
pub async fn read_packet<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<Option<(PacketHeader, Vec<u8>)>, PacketError> {
    let mut raw = [0u8; HEADER_LEN];
    let mut got = 0;
    while got < HEADER_LEN {
        let n = r.read(&mut raw[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(PacketError::Truncated)
            };
        }
        got += n;
    }
    let header = PacketHeader::parse(raw)?;
    // Память – по мере прихода данных, а не сразу по размеру из заголовка:
    // иначе 16 байт заголовка занимали бы до 32 МиБ.
    let mut payload = Vec::with_capacity(header.payload_size.min(PREALLOC));
    (&mut *r)
        .take(header.payload_size as u64)
        .read_to_end(&mut payload)
        .await?;
    if payload.len() < header.payload_size {
        return Err(PacketError::Truncated);
    }
    Ok(Some((header, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(size: u32, ty: u8, sub: u8) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[..4].copy_from_slice(&size.to_le_bytes());
        h[4] = ty;
        h[5] = sub;
        h[6..8].copy_from_slice(&0x0116u16.to_le_bytes());
        h[8..16].copy_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        h
    }

    #[test]
    fn parses_header() {
        let h = PacketHeader::parse(header(1000, 0, 0x10)).unwrap();
        assert_eq!(h.payload_size, 1000);
        assert_eq!(h.kind, PacketKind::Frame { keyframe: true });
        assert!(h.is_encrypted());
        assert_eq!(h.option, 0x0116);
        assert_eq!(h.ntp_timestamp, 0x0102_0304_0506_0708);
        assert_eq!(
            PacketHeader::parse(header(0, 1, 0)).unwrap().kind,
            PacketKind::CodecConfig
        );
        assert_eq!(
            PacketHeader::parse(header(0, 5, 0)).unwrap().kind,
            PacketKind::Report
        );
        assert!(!PacketHeader::parse(header(0, 1, 0)).unwrap().is_encrypted());
        assert_eq!(
            PacketHeader::parse(header(0, 1, 0)).unwrap().video_size(),
            None
        );
        assert!(matches!(
            PacketHeader::parse(header(u32::MAX, 0, 0)),
            Err(PacketError::TooLarge(_))
        ));
    }

    #[test]
    fn codec_packet_geometry() {
        let mut raw = header(0, 1, 0);
        raw[56..60].copy_from_slice(&1170f32.to_le_bytes());
        raw[60..64].copy_from_slice(&2532f32.to_le_bytes());
        let h = PacketHeader::parse(raw).unwrap();
        assert_eq!(h.video_size(), Some((1170, 2532)));
        assert!(!h.stream_paused());
        raw[6] = 0x56;
        assert!(PacketHeader::parse(raw).unwrap().stream_paused());
        raw[60..64].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(PacketHeader::parse(raw).unwrap().video_size(), None);
        // У кадров размеров нет.
        let mut raw = header(0, 0, 0);
        raw[56..60].copy_from_slice(&1170f32.to_le_bytes());
        assert_eq!(PacketHeader::parse(raw).unwrap().video_size(), None);
    }

    #[tokio::test]
    async fn reads_stream_of_packets() {
        let mut data = Vec::new();
        data.extend_from_slice(&header(3, 1, 0));
        data.extend_from_slice(b"abc");
        data.extend_from_slice(&header(0, 2, 0));
        let mut r = &data[..];
        let (h, p) = read_packet(&mut r).await.unwrap().unwrap();
        assert_eq!(
            (h.kind, p.as_slice()),
            (PacketKind::CodecConfig, &b"abc"[..])
        );
        let (h, p) = read_packet(&mut r).await.unwrap().unwrap();
        assert_eq!((h.kind, p.len()), (PacketKind::Heartbeat, 0));
        assert!(read_packet(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error() {
        let mut data = header(10, 0, 0).to_vec();
        data.extend_from_slice(b"short");
        assert!(matches!(
            read_packet(&mut &data[..]).await,
            Err(PacketError::Truncated)
        ));
        assert!(matches!(
            read_packet(&mut &data[..50]).await,
            Err(PacketError::Truncated)
        ));
        // Заголовок обещает предельный размер, данных – 5 байт.
        let mut data = header(MAX_PAYLOAD as u32, 0, 0).to_vec();
        data.extend_from_slice(b"short");
        assert!(matches!(
            read_packet(&mut &data[..]).await,
            Err(PacketError::Truncated)
        ));
    }
}
