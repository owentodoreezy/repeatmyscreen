//! Видеопоток повтора экрана: ключи (этап 3), пакеты, расшифровка и H.264 (этап 4).

pub mod clock;
pub mod h264;
pub mod keys;
pub mod packet;
pub mod sim;

pub use clock::AvClock;
pub use h264::{avcc_to_annexb, CodecConfig, ColorInfo, FrameSummary, H264Error, SpsInfo};
pub use keys::{session_key, stream_connection_id, video_key_iv, AudioCipher, VideoDecryptor};
pub use packet::{read_packet, PacketError, PacketHeader, PacketKind, HEADER_LEN};
