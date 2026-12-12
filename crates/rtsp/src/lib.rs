//! RTSP/HTTP-сервер AirPlay на порту 7000 (этапы 2–3).

pub mod access;
pub mod audio;
pub mod capture;
pub mod media;
pub mod message;
pub mod receiver;
pub mod server;

pub use access::Access;
pub use audio::{AudioFormat, AudioPacket, AudioSink, SharedAudioSink};
pub use media::{AccessUnit, MediaEvent, SharedSink, VideoSink};
pub use message::{parse_request, ParseError, Request, Response};
pub use receiver::{Receiver, ReceiverConfig, Session, StreamKeys};
pub use server::{bind, serve, Reply, ServerConfig, Service};
