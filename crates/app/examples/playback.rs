//! Замеры с fakephone на одном ПК, без объявления в сети и пользовательских настроек.
//! Клавиша Enter в консоли завершает проверку. Аргумент --hidden пропускает главное окно.

use std::sync::Arc;

#[cfg(not(windows))]
#[path = "../src/ffmpeg_dec.rs"]
mod ffmpeg_dec;

struct Host(Box<dyn Fn()>);

impl viewer::window::Host for Host {
    fn quit(&self) {
        (self.0)();
    }
    fn disconnect(&self) {
        self.quit();
    }
    fn settings_changed(&self, _: &mut viewer::home::Settings) {}
    fn open_log(&self) {}
    fn forget_phones(&self) {}
}

fn main() -> Result<(), String> {
    tracing_subscriber::fmt().with_ansi(false).init();
    let events = viewer::window::event_loop()?;
    let slot = viewer::FrameSlot::default();
    let factory: viewer::DecoderFactory = Box::new(|sps| {
        #[cfg(windows)]
        let decoder =
            mirror_win::decoder::MfDecoder::create(sps, mirror_win::decoder::DecoderMode::Auto)?;
        #[cfg(not(windows))]
        let decoder = ffmpeg_dec::FfmpegDecoder::create(sps)?;
        Ok(Box::new(decoder))
    });
    let sink = viewer::VideoBridge::spawn(
        factory,
        slot.clone(),
        viewer::window::notifier(events.create_proxy()),
        None,
    );
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let receiver = rtsp::Receiver::new(
        discovery::DeviceIdentity::generate(),
        rtsp::ReceiverConfig {
            video_sink: Some(rtsp::SharedSink(sink)),
            port: addr.port(),
            ..Default::default()
        },
    );
    let (quit, done) = tokio::sync::oneshot::channel();
    let server = runtime.spawn(rtsp::serve(
        vec![listener],
        Arc::new(receiver),
        Default::default(),
        async {
            let _ = done.await;
        },
    ));
    let stop = || {
        let send = viewer::window::notifier(events.create_proxy());
        move || send(viewer::UiEvent::Shutdown)
    };
    let exit = stop();
    let host = Host(Box::new(stop()));
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_line(&mut String::new());
        exit();
    });
    eprintln!("listen {addr}");
    let options = viewer::ViewerOptions {
        start_hidden: std::env::args().any(|s| s == "--hidden"),
        ..Default::default()
    };
    let result = viewer::window::run(events, slot, options, host);
    let _ = quit.send(());
    runtime.block_on(server).map_err(|e| e.to_string())?;
    result
}
