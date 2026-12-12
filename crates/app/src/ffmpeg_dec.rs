//! Декодер для разработки вне Windows: внешний `ffmpeg` (Annex B → NV12).
//! Нужен только чтобы проверять окно на Linux/macOS; в Windows – Media Foundation.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;

use stream::SpsInfo;
use viewer::{AccessUnit, Decoder, Frame};

pub struct FfmpegDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: mpsc::Receiver<Frame>,
}

impl FfmpegDecoder {
    pub fn create(sps: &SpsInfo) -> Result<Self, String> {
        let (w, h) = (sps.width, sps.height);
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-flags", "low_delay"])
            .args(["-probesize", "32", "-analyzeduration", "0", "-f", "h264"])
            .args(["-i", "-", "-f", "rawvideo", "-pix_fmt", "nv12", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg не запустился: {e}"))?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().ok_or("нет stdout ffmpeg")?;
        let (tx, frames) = mpsc::channel();
        let y_len = (w * h) as usize;
        let size = y_len + 2 * (w.div_ceil(2) * h.div_ceil(2)) as usize;
        std::thread::spawn(move || loop {
            let mut data = vec![0u8; size];
            if stdout.read_exact(&mut data).is_err() {
                return;
            }
            let frame = Frame {
                width: w,
                height: h,
                stride: w,
                uv_offset: y_len,
                data,
                color: Default::default(),
                ntp_timestamp: 0,
            };
            if tx.send(frame).is_err() {
                return;
            }
        });
        Ok(Self {
            child,
            stdin,
            frames,
        })
    }
}

impl Decoder for FfmpegDecoder {
    fn decode(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String> {
        let stdin = self.stdin.as_mut().ok_or("ffmpeg закрыт")?;
        stdin
            .write_all(&au.data)
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("ffmpeg: {e}"))?;
        Ok(self.frames.try_iter().collect())
    }

    fn describe(&self) -> String {
        "ffmpeg (для разработки)".into()
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
