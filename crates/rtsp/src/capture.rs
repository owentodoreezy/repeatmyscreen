//! Запись RTSP-сессии в файл для отладки и тестов без телефона.
//!
//! Формат `.amcap`: заголовок `AMCAP1\n`, затем записи
//! `[направление: u8 (0 – от телефона, 1 – от нас, 2 – заметка)] [мкс от начала: u64 LE]
//! [длина: u32 LE] [байты]`. В файле всё, что прислал телефон, а на этапе 3
//! добавятся ключи сессии, поэтому `captures/` не коммитится и запись
//! включается только флагом `--capture`.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const MAGIC: &[u8; 7] = b"AMCAP1\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    FromPeer = 0,
    ToPeer = 1,
    /// Служебная заметка приёмника (ключи сессии, порты) – текст UTF-8.
    Note = 2,
}

pub struct CaptureWriter {
    out: BufWriter<File>,
    start: Instant,
    path: PathBuf,
}

impl CaptureWriter {
    pub fn create(dir: &Path, peer: SocketAddr) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let peer = peer.to_string().replace([':', '[', ']', '%'], "_");
        let path = dir.join(format!("{secs}-{peer}.amcap"));
        let mut out = BufWriter::new(File::create(&path)?);
        out.write_all(MAGIC)?;
        Ok(Self {
            out,
            start: Instant::now(),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&mut self, dir: Direction, data: &[u8]) -> io::Result<()> {
        let micros = self.start.elapsed().as_micros() as u64;
        self.out.write_all(&[dir as u8])?;
        self.out.write_all(&micros.to_le_bytes())?;
        self.out.write_all(&(data.len() as u32).to_le_bytes())?;
        self.out.write_all(data)?;
        self.out.flush()
    }
}

/// Одна запись из файла сессии.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub direction: Direction,
    pub micros: u64,
    pub data: Vec<u8>,
}

/// Читает файл сессии целиком (для тестов и `tools/replay`).
pub fn read_capture(mut r: impl Read) -> io::Result<Vec<Record>> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut magic = [0u8; 7];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("не файл .amcap"));
    }
    let mut out = Vec::new();
    loop {
        let mut head = [0u8; 13];
        match r.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(out),
            Err(e) => return Err(e),
        }
        let direction = match head[0] {
            0 => Direction::FromPeer,
            1 => Direction::ToPeer,
            2 => Direction::Note,
            _ => return Err(bad("неизвестное направление")),
        };
        let micros = u64::from_le_bytes(head[1..9].try_into().expect("8 байт"));
        let len = u32::from_le_bytes(head[9..13].try_into().expect("4 байта")) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(bad("запись слишком длинная"));
        }
        let mut data = vec![0u8; len];
        r.read_exact(&mut data)?;
        out.push(Record {
            direction,
            micros,
            data,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut w =
            CaptureWriter::create(dir.path(), "[fe80::1%5]:49152".parse().unwrap()).unwrap();
        w.record(Direction::FromPeer, b"GET /info RTSP/1.0\r\n\r\n")
            .unwrap();
        w.record(Direction::ToPeer, b"RTSP/1.0 200 OK\r\n\r\n")
            .unwrap();
        let path = w.path().to_owned();
        drop(w);
        let recs = read_capture(File::open(path).unwrap()).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].direction, Direction::FromPeer);
        assert_eq!(recs[1].data, b"RTSP/1.0 200 OK\r\n\r\n");
        assert!(recs[0].micros <= recs[1].micros);
    }
}
