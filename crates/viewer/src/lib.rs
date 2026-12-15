//! Окно повтора экрана: декодированные кадры NV12 показываются через wgpu.

pub mod frame;
pub mod render;

pub use frame::{ColorParams, Frame, FrameSlot};
pub use render::Renderer;
pub mod bridge;

pub use bridge::{Decoder, DecoderFactory, UiEvent, VideoBridge};
pub mod home;
pub mod i18n;
pub mod window;

pub use window::ViewerOptions;

pub use rtsp::AccessUnit;
