//! Окно программы на winit. Открыто всё время: без телефона в нём главный
//! экран (бабочка, имя, настройки – см. [`crate::home`]), во время повтора –
//! картинка с телефона. Повтор кончился – снова главный экран.
//!
//! ✕ во время повтора отключает телефон, на главном экране – закрывает
//! программу (или прячет окно в трей, если так выбрано в настройках).
//!
//! Клавиши во время повтора (по физическому месту, работают в любой раскладке):
//! F11 или F – полный экран, Esc – выйти из него, T – поверх всех окон,
//! `[` и `]` – звук на 10 мс раньше или позже картинки.
//!
//! Окно отмечает в [`AvClock`], когда показан кадр с какой меткой телефона:
//! по этому проигрыватель звука подгоняет звук под картинку.

use std::sync::Arc;
use std::time::{Duration, Instant};

use stream::AvClock;

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId, WindowLevel};

use crate::bridge::UiEvent;
use crate::frame::FrameSlot;
use crate::home::{self, Action, Features, Home, Settings};
use crate::render::Renderer;

#[derive(Debug, Clone, Default)]
pub struct ViewerOptions {
    /// Настройки при запуске.
    pub settings: Settings,
    /// Что есть в этой сборке (трей, автозапуск, звук).
    pub features: Features,
    /// Предел длины имени в байтах UTF-8.
    pub max_name_bytes: usize,
    /// Не показывать окно при запуске: программа ждёт в трее.
    pub start_hidden: bool,
    /// Часы для синхронизации звука; `None` – звука нет.
    pub clock: Option<Arc<AvClock>>,
    /// Код для телефона, если включён вход по коду.
    pub pin_code: Option<String>,
}

/// Что окно просит у остальной программы. Вызывается в потоке окна.
pub trait Host {
    /// Пользователь закрыл повтор: отключить телефон.
    fn disconnect(&self);
    /// Закрыть программу. Окно закроется по [`UiEvent::Shutdown`].
    fn quit(&self);
    /// Настройки изменились: сохранить и применить вне окна (имя, автозапуск).
    /// Что не удалось применить, можно вернуть в `settings`.
    fn settings_changed(&self, settings: &mut Settings);
    fn open_log(&self);
    /// Забыть телефоны, сопряжённые по коду.
    fn forget_phones(&self);
}

/// От передачи кадра видеокарте до свечения экрана: в среднем полкадра до
/// обновления экрана при 60 Гц плюс обработка в мониторе.
const DISPLAY_LAG: Duration = Duration::from_millis(12);
/// Шаг клавиш `[` и `]`.
const OFFSET_STEP_MS: i64 = 10;
/// Размер окна с главным экраном, логические пиксели.
const HOME_SIZE: LogicalSize<f64> = LogicalSize::new(700.0, 470.0);
const TITLE: &str = "RepeatMyScreen";

/// Общие объекты wgpu.
struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// egui для главного экрана.
struct Ui {
    ctx: egui::Context,
    state: egui_winit::State,
    renderer: egui_wgpu::Renderer,
}

struct MainWindow {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    gpu: Gpu,
    renderer: Renderer,
    ui: Ui,
    /// Метка телефона у загруженного, но ещё не показанного кадра.
    unshown: Option<u64>,
    /// Живёт, пока живы окно и поверхность; освобождается последним.
    _instance: wgpu::Instance,
}

/// Идёт повтор.
struct Mirror {
    stream: u64,
    title: String,
}

pub struct ViewerApp {
    slot: FrameSlot,
    options: ViewerOptions,
    host: Box<dyn Host>,
    win: Option<MainWindow>,
    home: Home,
    mirror: Option<Mirror>,
    /// Когда egui просил перерисовать экран.
    repaint_at: Option<Instant>,
}

/// Создаёт цикл событий. Его надо создать в главном потоке до всего остального.
pub fn event_loop() -> Result<EventLoop<UiEvent>, String> {
    EventLoop::<UiEvent>::with_user_event()
        .build()
        .map_err(|e| e.to_string())
}

/// Будильник окна для других потоков.
pub fn notifier(proxy: EventLoopProxy<UiEvent>) -> impl Fn(UiEvent) + Send + Sync + 'static {
    let proxy = std::sync::Mutex::new(proxy);
    move |e| {
        let _ = proxy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send_event(e);
    }
}

/// Запускает окно до события [`UiEvent::Shutdown`].
pub fn run(
    event_loop: EventLoop<UiEvent>,
    slot: FrameSlot,
    options: ViewerOptions,
    host: impl Host + 'static,
) -> Result<(), String> {
    let mut home = Home::new(
        options.settings.clone(),
        options.features,
        options.max_name_bytes.max(1),
    );
    home.pin = options.pin_code.clone();
    let mut app = ViewerApp {
        slot,
        options,
        host: Box::new(host),
        win: None,
        home,
        mirror: None,
        repaint_at: None,
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())
}

fn level(on_top: bool) -> WindowLevel {
    if on_top {
        WindowLevel::AlwaysOnTop
    } else {
        WindowLevel::Normal
    }
}

impl ViewerApp {
    fn create(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        // Окно создаётся, когда его надо показать: в трее его нет вовсе.
        let attrs = Window::default_attributes()
            .with_title(TITLE)
            .with_inner_size(HOME_SIZE)
            .with_min_inner_size(LogicalSize::new(320.0, 240.0))
            .with_visible(true)
            .with_window_level(level(self.home.settings.on_top))
            .with_window_icon(Some(home::window_icon(32)));
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs.with_taskbar_icon(Some(home::window_icon(256)))
        };
        let window = Arc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        // На Windows – только DX12: так не подгружается Vulkan со слоями
        // оверлеев (Steam, Discord и т. п.), это десятки мегабайт. Не вышло –
        // пробуем все способы.
        let mut found = None;
        for backends in [wgpu::Backends::DX12, wgpu::Backends::all()] {
            if backends == wgpu::Backends::DX12 && !cfg!(windows) {
                continue;
            }
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = backends;
            let instance = wgpu::Instance::new(desc);
            let surface = instance
                .create_surface(window.clone())
                .map_err(|e| e.to_string())?;
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                }));
            match adapter {
                Ok(adapter) => {
                    found = Some((instance, surface, adapter));
                    break;
                }
                Err(e) => tracing::warn!(?backends, "окно: видеокарта не найдена: {e}"),
            }
        }
        let (instance, surface, adapter) = found.ok_or("видеокарта не найдена")?;
        let info = adapter.get_info();
        tracing::info!(backend = ?info.backend, "окно: видеокарта {}", info.name);
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| e.to_string())?;
        let caps = surface.get_capabilities(&adapter);
        // Цвет из YUV уже «гамма-кодирован», и egui рисует так же: формат без sRGB.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("окно не поддерживается видеокартой")?;
        // Mailbox – без ожидания обновления экрана и без разрывов; иначе Fifo.
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: Default::default(),
            width: size.width.max(1),
            height: size.height.max(1),
            desired_maximum_frame_latency: 1,
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &config);
        tracing::info!(?format, ?present_mode, "окно открыто");

        let ctx = egui::Context::default();
        Home::style(&ctx);
        self.home.forget_textures();
        let state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        let ui = Ui {
            ctx,
            state,
            renderer: egui_wgpu::Renderer::new(&device, format, Default::default()),
        };
        let renderer = Renderer::new(&device, &queue, format);
        self.win = Some(MainWindow {
            window,
            surface,
            config,
            gpu: Gpu { device, queue },
            renderer,
            ui,
            unshown: None,
            _instance: instance,
        });
        Ok(())
    }

    /// Показывает окно; если его не было (программа в трее), создаёт.
    fn show(&mut self, el: &ActiveEventLoop) {
        if self.win.is_none() {
            if let Err(e) = self.create(el) {
                tracing::error!("окно не открылось: {e}");
                return;
            }
        }
        if let Some(w) = &self.win {
            w.window.set_visible(true);
            w.window.set_minimized(false);
            w.window.focus_window();
            w.window.request_redraw();
        }
    }

    /// Показывается ли сейчас картинка с телефона.
    fn showing_video(&self) -> bool {
        self.mirror.is_some()
            && self
                .win
                .as_ref()
                .is_some_and(|w| w.renderer.video_size().is_some())
    }

    fn start_mirror(&mut self, el: &ActiveEventLoop, stream: u64, title: String) {
        self.home.connecting_to = Some(title.clone());
        self.mirror = Some(Mirror {
            stream,
            title: title.clone(),
        });
        self.show(el);
        if let Some(w) = self.win.as_mut() {
            w.renderer.clear();
            w.unshown = None;
            w.window
                .set_title(&window_title(&title, &self.home.settings));
            if self.home.settings.fullscreen {
                w.window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            }
            tracing::info!(
                "окно: F11 или F – полный экран, Esc – выйти из него, T – поверх всех окон, [ и ] – сдвиг звука"
            );
        }
    }

    /// Повтор кончился: снова главный экран.
    fn end_mirror(&mut self) {
        if self.mirror.take().is_none() {
            return;
        }
        self.home.connecting_to = None;
        if let Some(c) = &self.options.clock {
            c.video_stopped();
        }
        if let Some(w) = self.win.as_mut() {
            w.renderer.clear();
            w.unshown = None;
            w.window.set_title(TITLE);
            w.window.set_fullscreen(None);
            w.window.set_maximized(false);
            let _ = w.window.request_inner_size(HOME_SIZE);
            w.window.request_redraw();
        }
        tracing::info!("окно: повтор закончился – главный экран");
    }

    fn frame_ready(&mut self) {
        let Some(mirror) = self.mirror.as_ref() else {
            return;
        };
        let Some(frame) = self.slot.take_for(mirror.stream) else {
            return;
        };
        let Some(w) = self.win.as_mut() else {
            return;
        };
        if w.window.is_minimized() == Some(true) {
            // Свёрнуто: кадр не виден – не грузим его в видеокарту и не
            // меряем по нему задержку картинки (звук бы подстроился под ерунду).
            w.unshown = None;
            return;
        }
        let new_size = w.renderer.video_size() != Some((frame.width, frame.height));
        if let Err(e) = w.renderer.upload(&frame) {
            tracing::warn!("окно: кадр не загружен – {e}");
            return;
        }
        if new_size {
            tracing::info!("окно: картинка {}×{}", frame.width, frame.height);
            fit_window(&w.window, (frame.width, frame.height));
        }
        #[cfg(feature = "frame-timing")]
        if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            // Окно забрало кадр из слота и загрузило в видеокарту.
            eprintln!("stage upload {} {}", frame.ntp_timestamp, t.as_nanos());
        }
        w.unshown = (frame.ntp_timestamp != 0).then_some(frame.ntp_timestamp);
        w.window.request_redraw();
    }

    fn redraw(&mut self) {
        let video = self.showing_video();
        let Some(w) = self.win.as_mut() else {
            return;
        };
        let texture = match w.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                w.surface.configure(&w.gpu.device, &w.config);
                w.window.request_redraw();
                return;
            }
            other => {
                tracing::debug!("окно: кадр пропущен – {other:?}");
                return;
            }
        };
        let view = texture.texture.create_view(&Default::default());
        let mut enc = w.gpu.device.create_command_encoder(&Default::default());
        let size = (w.config.width, w.config.height);
        let mut actions = Vec::new();
        let mut extra = Vec::new();
        if video {
            w.renderer.draw(&mut enc, &view, size);
        } else {
            let ui = &mut w.ui;
            let input = ui.state.take_egui_input(&w.window);
            let home = &mut self.home;
            let out = ui.ctx.run_ui(input, |ui| actions = home.ui(ui));
            ui.state
                .handle_platform_output(&w.window, out.platform_output);
            let jobs = ui.ctx.tessellate(out.shapes, out.pixels_per_point);
            let screen = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [size.0, size.1],
                pixels_per_point: out.pixels_per_point,
            };
            for (id, deltas) in &out.textures_delta.set {
                for delta in deltas {
                    ui.renderer
                        .update_texture(&w.gpu.device, &w.gpu.queue, *id, delta);
                }
            }
            extra =
                ui.renderer
                    .update_buffers(&w.gpu.device, &w.gpu.queue, &mut enc, &jobs, &screen);
            {
                let mut pass = enc
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("home"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    })
                    .forget_lifetime();
                ui.renderer.render(&mut pass, &jobs, &screen);
            }
            let mut deltas = out.textures_delta;
            for id in &deltas.free {
                ui.renderer.free_texture(id);
            }
            deltas.clear(); // всё применено
            let delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(Duration::MAX, |v| v.repaint_delay);
            if delay.is_zero() {
                w.window.request_redraw();
            } else if let Some(at) = Instant::now().checked_add(delay) {
                self.repaint_at = Some(self.repaint_at.map_or(at, |t| t.min(at)));
            }
        }
        w.gpu.queue.submit(extra.into_iter().chain([enc.finish()]));
        w.window.pre_present_notify();
        w.gpu.queue.present(texture);
        #[cfg(feature = "frame-timing")]
        if let Some(ts) = w.unshown.filter(|_| video) {
            // Оба процесса на одном ПК. Это возврат из present, до развёртки монитора.
            if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                eprintln!("present {ts} {}", t.as_nanos());
            }
        }
        if let (true, Some(ts), Some(clock)) = (video, w.unshown.take(), &self.options.clock) {
            clock.video_shown(
                stream::clock::video_ts_to_ns(ts),
                Instant::now() + DISPLAY_LAG,
            );
        }
        for a in actions {
            match a {
                Action::Changed => self.settings_changed(),
                Action::OpenLog => self.host.open_log(),
                Action::ForgetPhones => self.host.forget_phones(),
            }
        }
    }

    /// Применяет настройки к окну и звуку, отдаёт программе сохранить.
    fn settings_changed(&mut self) {
        let s = &mut self.home.settings;
        if let Some(c) = &self.options.clock {
            let delta = s.audio_offset_ms - c.user_offset_ms();
            if delta != 0 {
                s.audio_offset_ms = c.adjust_user_offset_ms(delta);
            }
        }
        self.host.settings_changed(s);
        if let Some(w) = &self.win {
            w.window.set_window_level(level(s.on_top));
            if let Some(m) = &self.mirror {
                w.window.set_title(&window_title(&m.title, s));
            }
            w.window.request_redraw();
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        let Some(w) = self.win.as_mut() else {
            return;
        };
        if size.width == 0 || size.height == 0 {
            w.unshown = None;
            return; // свёрнуто
        }
        w.config.width = size.width;
        w.config.height = size.height;
        w.surface.configure(&w.gpu.device, &w.config);
        w.window.request_redraw();
    }

    fn key(&mut self, code: KeyCode) {
        let Some(w) = self.win.as_ref() else {
            return;
        };
        match code {
            KeyCode::F11 | KeyCode::KeyF => {
                let full = w.window.fullscreen().is_some();
                w.window
                    .set_fullscreen((!full).then_some(Fullscreen::Borderless(None)));
            }
            KeyCode::Escape => w.window.set_fullscreen(None),
            KeyCode::KeyT => {
                self.home.settings.on_top = !self.home.settings.on_top;
                tracing::info!(on_top = self.home.settings.on_top, "окно: поверх всех окон");
                self.settings_changed();
            }
            KeyCode::BracketLeft | KeyCode::BracketRight => {
                if let Some(c) = &self.options.clock {
                    let step = if code == KeyCode::BracketLeft {
                        -OFFSET_STEP_MS
                    } else {
                        OFFSET_STEP_MS
                    };
                    let ms = c.adjust_user_offset_ms(step);
                    tracing::info!(
                        "звук: поправка {ms:+} мс ({})",
                        match ms.signum() {
                            1 => "звук позже картинки",
                            -1 => "звук раньше картинки",
                            _ => "без поправки",
                        }
                    );
                    self.home.settings.audio_offset_ms = ms;
                    self.settings_changed();
                }
            }
            _ => {}
        }
    }

    fn close_requested(&mut self) {
        if self.mirror.is_some() {
            tracing::info!("окно повтора закрыто пользователем – отключаю телефон");
            self.end_mirror();
            self.host.disconnect();
            return;
        }
        if self.home.settings.close_to_tray && self.options.features.tray {
            // Окно и видеокарта не нужны, пока программа в трее: освобождаем
            // память, при показе окно создаётся заново.
            self.home.dismiss();
            self.repaint_at = None;
            self.win = None;
            tracing::info!("окно спрятано в трей (память освобождена)");
        } else {
            if let Some(w) = &self.win {
                w.window.set_visible(false);
            }
            tracing::info!("окно закрыто – выхожу");
            self.host.quit();
        }
    }
}

fn window_title(phone: &str, settings: &Settings) -> String {
    // Коротко: портретное окно узкое, длинный заголовок обрежется.
    let pin = if settings.on_top {
        settings.lang().texts().pinned
    } else {
        ""
    };
    format!("{phone}{pin} – {TITLE}")
}

/// Подгоняет окно под картинку: вписать в 85% экрана, сохранив пропорции.
fn fit_window(window: &Window, video: (u32, u32)) {
    if window.fullscreen().is_some() || window.is_maximized() {
        return;
    }
    let Some(monitor) = window.current_monitor() else {
        return;
    };
    let screen = monitor.size();
    let (w, h) = fit_size(video, (screen.width, screen.height));
    let _ = window.request_inner_size(PhysicalSize::new(w, h));
}

/// Размер окна для видео на экране: 85% экрана по меньшей стороне, пропорции видео.
pub fn fit_size(video: (u32, u32), screen: (u32, u32)) -> (u32, u32) {
    let (vw, vh) = (video.0 as f64, video.1 as f64);
    let (sw, sh) = (screen.0 as f64 * 0.85, screen.1 as f64 * 0.85);
    let scale = (sw / vw).min(sh / vh);
    (
        ((vw * scale).round() as u32).max(160),
        ((vh * scale).round() as u32).max(160),
    )
}

impl ApplicationHandler<UiEvent> for ViewerApp {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.win.is_some() || self.options.start_hidden {
            return;
        }
        if let Err(e) = self.create(el) {
            tracing::error!("окно не открылось: {e}");
            self.host.quit();
        }
    }

    fn new_events(&mut self, _el: &ActiveEventLoop, cause: StartCause) {
        let due = self.repaint_at.is_some_and(|t| t <= Instant::now());
        if matches!(cause, StartCause::ResumeTimeReached { .. }) && due {
            self.repaint_at = None;
            if let Some(w) = &self.win {
                w.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        el.set_control_flow(match self.repaint_at {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::StreamStarted { stream, title } => self.start_mirror(el, stream, title),
            UiEvent::FrameReady => self.frame_ready(),
            UiEvent::StreamEnded { stream } => {
                if self.mirror.as_ref().is_some_and(|m| m.stream == stream) {
                    self.end_mirror();
                }
                // Кадр, оставшийся от закончившегося потока, не нужен.
                let _ = self.slot.take_for(stream);
            }
            UiEvent::ShowWindow => self.show(el),
            UiEvent::Pin { code, raise } => {
                self.home.pin = code;
                if raise {
                    // Код надо видеть: окно вперёд.
                    self.show(el);
                } else if let Some(w) = &self.win {
                    w.window.request_redraw();
                }
            }
            UiEvent::ShowSettings => {
                if self.mirror.is_none() {
                    self.home.open_settings();
                }
                self.show(el);
            }
            UiEvent::Shutdown => {
                self.end_mirror();
                self.win = None;
                el.exit();
            }
        }
    }

    fn window_event(&mut self, _el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self.win.as_ref().map(|w| w.window.id()) != Some(id) {
            return;
        }
        let video = self.showing_video();
        // RedrawRequested egui тоже считает поводом перерисоваться – если
        // послушаться, окно рисуется без остановки и грузит процессор.
        let redraw = matches!(event, WindowEvent::RedrawRequested);
        if let (false, false, Some(w)) = (video, redraw, self.win.as_mut()) {
            let r = w.ui.state.on_window_event(&w.window, &event);
            if r.repaint {
                w.window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => self.close_requested(),
            WindowEvent::Resized(size) => self.resize(size),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::KeyboardInput { event, .. }
                if video && event.state == ElementState::Pressed && !event.repeat =>
            {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.key(code);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_follows_language_and_window_level() {
        use crate::i18n::Language;
        let mut settings = Settings {
            language: Language::Ru,
            on_top: true,
            ..Default::default()
        };
        assert_eq!(
            window_title("iPhone", &settings),
            "iPhone (поверх окон) – RepeatMyScreen"
        );
        settings.language = Language::En;
        assert_eq!(
            window_title("iPhone", &settings),
            "iPhone (always on top) – RepeatMyScreen"
        );
        settings.on_top = false;
        assert_eq!(window_title("iPhone", &settings), "iPhone – RepeatMyScreen");
    }

    #[test]
    fn window_fits_screen() {
        // Вертикальная картинка iPhone на экране 1920×1080.
        assert_eq!(fit_size((500, 1080), (1920, 1080)), (425, 918));
        // Горизонтальная.
        assert_eq!(fit_size((1920, 888), (1920, 1080)), (1632, 755));
        assert_eq!(fit_size((10, 10), (100, 100)), (160, 160));
    }
}
