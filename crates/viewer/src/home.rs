//! Главный экран: белая бабочка посередине, под ней имя, под которым ПК виден
//! в «Повторе экрана» (щелчок – переименовать), справа вверху – настройки.
//!
//! Рисуется через egui поверх чёрного фона. Пока идёт повтор, вместо экрана –
//! картинка с телефона.

use crate::i18n::{Lang, Language};
use egui::{pos2, Align2, Color32, CursorIcon, FontId, Rect, Sense, Stroke, TextureHandle, Vec2};

/// Настройки, которые меняются на главном экране и сохраняются программой.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub language: Language,
    pub system_lang: Lang,
    /// Имя ПК в «Повторе экрана».
    pub name: String,
    /// Окно поверх всех окон.
    pub on_top: bool,
    /// Повтор сразу на весь экран.
    pub fullscreen: bool,
    /// ✕ прячет окно в трей, а не закрывает программу.
    pub close_to_tray: bool,
    /// Запускать вместе с Windows.
    pub autostart: bool,
    /// Спрашивать код при подключении нового телефона.
    pub pin: bool,
    /// Поправка звука относительно картинки, мс: плюс – звук позже.
    pub audio_offset_ms: i64,
}

impl Settings {
    pub fn lang(&self) -> Lang {
        self.language.resolve(self.system_lang)
    }
}
impl Default for Settings {
    fn default() -> Self {
        let system = Lang::from_env();
        Self {
            language: Language::Auto,
            system_lang: system,
            name: system.texts().pc.into(),
            on_top: false,
            fullscreen: false,
            close_to_tray: false,
            autostart: false,
            pin: false,
            audio_offset_ms: 0,
        }
    }
}

/// Что есть в этой сборке: от этого зависят пункты настроек.
#[derive(Debug, Clone, Copy, Default)]
pub struct Features {
    pub tray: bool,
    pub autostart: bool,
    pub audio: bool,
}

/// Что попросил пользователь на главном экране.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Настройки изменились (уже применены к `Home::settings`).
    Changed,
    OpenLog,
    /// Забыть телефоны, сопряжённые по коду.
    ForgetPhones,
}

/// Предел поправки звука в настройках, мс.
pub const MAX_AUDIO_OFFSET_MS: i64 = 500;

const BUTTERFLY_SVG: &str = include_str!("../../../assets/butterfly.svg");
const GEAR_SVG: &str = include_str!("../../../assets/gear.svg");
const BUTTERFLY_SMALL_SVG: &str = include_str!("../../../assets/butterfly-small.svg");

/// Значок окна и панели задач: белая бабочка, нарисованная из SVG под `px`
/// пикселей (мелкая – упрощённая, как в `assets/repeatmyscreen.ico`).
pub fn window_icon(px: u32) -> winit::window::Icon {
    let svg = if px <= 32 {
        BUTTERFLY_SMALL_SVG
    } else {
        BUTTERFLY_SVG
    };
    let tree = resvg::usvg::Tree::from_str(svg, &Default::default())
        .expect("SVG из assets разбирается (проверено тестом)");
    let mut pixmap = resvg::tiny_skia::Pixmap::new(px, px).expect("размер не нулевой");
    let size = tree.size();
    let scale = px as f32 / size.width().max(size.height());
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // Окну нужен цвет без умножения на прозрачность.
    let rgba: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    winit::window::Icon::from_rgba(rgba, px, px).expect("размер буфера верный")
}

/// Цвет имени – как подписи в тёмных окнах: светло-серый с голубым.
const NAME_COLOR: Color32 = Color32::from_rgb(0xb4, 0xc3, 0xd2);
const GEAR_COLOR: Color32 = Color32::from_rgb(0x8a, 0x92, 0x9a);

struct Picture {
    tree: resvg::usvg::Tree,
    texture: Option<(TextureHandle, u32)>,
}

impl Picture {
    fn new(svg: &str) -> Self {
        let tree = resvg::usvg::Tree::from_str(svg, &Default::default())
            .expect("SVG из assets разбирается (проверено тестом)");
        Self {
            tree,
            texture: None,
        }
    }

    /// Текстура ровно под `px` пикселей: так края чёткие при любом масштабе.
    fn texture(&mut self, ctx: &egui::Context, name: &str, px: u32) -> &TextureHandle {
        let px = px.clamp(8, 2048);
        if self.texture.as_ref().map(|t| t.1) != Some(px) {
            let image = rasterize(&self.tree, px);
            self.texture = Some((
                ctx.load_texture(name, image, egui::TextureOptions::LINEAR),
                px,
            ));
        }
        &self.texture.as_ref().expect("текстура создана").0
    }
}

/// Рисует SVG в квадрат `px`×`px`.
fn rasterize(tree: &resvg::usvg::Tree, px: u32) -> egui::ColorImage {
    use resvg::tiny_skia;
    let mut pixmap = tiny_skia::Pixmap::new(px, px).expect("размер не нулевой");
    let size = tree.size();
    let scale = px as f32 / size.width().max(size.height());
    resvg::render(
        tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // И tiny-skia, и egui хранят цвет, умноженный на прозрачность.
    egui::ColorImage::from_rgba_premultiplied([px as usize, px as usize], pixmap.data())
}

pub struct Home {
    pub settings: Settings,
    /// Имя телефона для строки состояния под именем ПК.
    pub connecting_to: Option<String>,
    /// Код, который телефон просит ввести.
    pub pin: Option<String>,
    features: Features,
    max_name_bytes: usize,
    /// Имя в поле ввода, пока его меняют; `Some(_, true)` – поле только открылось.
    editing: Option<(String, bool)>,
    settings_open: bool,
    /// Имя в поле настроек.
    name_draft: String,
    butterfly: Picture,
    gear: Picture,
}

impl Home {
    pub fn new(settings: Settings, features: Features, max_name_bytes: usize) -> Self {
        Self {
            name_draft: settings.name.clone(),
            settings,
            connecting_to: None,
            pin: None,
            features,
            max_name_bytes,
            editing: None,
            settings_open: false,
            butterfly: Picture::new(BUTTERFLY_SVG),
            gear: Picture::new(GEAR_SVG),
        }
    }

    /// Окно создано заново со своим egui: старые текстуры принадлежали прежнему
    /// и в новом указывают на чужие картинки (шестерёнка рисовалась бабочкой,
    /// бабочка пропадала). Нарисовать заново.
    pub fn forget_textures(&mut self) {
        self.butterfly.texture = None;
        self.gear.texture = None;
    }

    /// Окно прячется: закрыть настройки и поле имени без сохранения.
    pub fn dismiss(&mut self) {
        self.settings_open = false;
        self.editing = None;
        self.name_draft = self.settings.name.clone();
    }

    pub fn open_settings(&mut self) {
        self.name_draft = self.settings.name.clone();
        self.settings_open = true;
    }

    /// Настраивает шрифты и цвета egui под главный экран. Вызвать один раз.
    pub fn style(ctx: &egui::Context) {
        ctx.set_visuals(egui::Visuals::dark());
        ctx.all_styles_mut(|s| {
            use egui::TextStyle;
            for (style, size) in [
                (TextStyle::Body, 15.0),
                (TextStyle::Button, 15.0),
                (TextStyle::Small, 12.0),
                (TextStyle::Heading, 20.0),
            ] {
                if let Some(f) = s.text_styles.get_mut(&style) {
                    f.size = size;
                }
            }
            s.spacing.item_spacing = Vec2::new(10.0, 10.0);
            s.spacing.interact_size.y = 26.0;
            // Подписи – не текст для копирования: мышь их не выделяет
            // (поле имени остаётся обычным полем ввода).
            s.interaction.selectable_labels = false;
        });
    }

    /// Рисует экран; возвращает, что попросил пользователь.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Vec<Action> {
        let mut actions = Vec::new();
        let screen = ui.max_rect();
        let ctx = ui.ctx().clone();
        let ppp = ctx.pixels_per_point();
        let px = |points: f32| (points * ppp).round() as u32;
        let (w, h) = (screen.width(), screen.height());

        // Код для телефона виден всегда, пока вход по коду включён (кроме
        // времени, пока идёт подключение: там строка состояния).
        let code = self.pin.clone().filter(|_| self.connecting_to.is_none());

        // Бабочка: по центру, чуть выше середины; с кодом – выше и меньше,
        // чтобы под именем осталось место.
        let (side, centre_y, gap) = if code.is_some() {
            ((w * 0.42).min(h * 0.46), 0.36, 0.3)
        } else {
            ((w * 0.42).min(h * 0.52), 0.43, 0.35)
        };
        let side = side.max(16.0);
        let center = pos2(screen.center().x, screen.top() + h * centre_y);
        let rect = Rect::from_center_size(center, Vec2::splat(side));
        let tex = self.butterfly.texture(&ctx, "butterfly", px(side));
        egui::Image::from_texture(tex).paint_at(ui, rect);

        // Имя под бабочкой.
        let name_y = (rect.bottom() + gap * (screen.bottom() - rect.bottom()))
            .min(screen.bottom() - if code.is_some() { 90.0 } else { 40.0 });
        self.name_ui(ui, pos2(center.x, name_y), &mut actions);
        if let Some(code) = &code {
            // Код под именем: крупно, чтобы было видно издалека.
            let digits: String = code.chars().flat_map(|c| [c, ' ']).collect();
            ui.painter().text(
                pos2(center.x, name_y + 42.0),
                Align2::CENTER_CENTER,
                digits.trim_end(),
                FontId::monospace(30.0),
                Color32::WHITE,
            );
            ui.painter().text(
                pos2(center.x, name_y + 68.0),
                Align2::CENTER_CENTER,
                self.settings.lang().texts().code,
                FontId::proportional(13.0),
                Color32::from_gray(140),
            );
        }
        if let Some(phone) = &self.connecting_to {
            ui.painter().text(
                pos2(center.x, name_y + 28.0),
                Align2::CENTER_CENTER,
                self.settings.lang().connecting(phone),
                FontId::proportional(13.0),
                Color32::from_gray(140),
            );
        }

        // Шестерёнка справа вверху.
        let gear_side = 22.0;
        let gear = Rect::from_min_size(
            pos2(screen.right() - gear_side - 10.0, screen.top() + 10.0),
            Vec2::splat(gear_side),
        );
        let resp = ui
            .interact(gear.expand(4.0), egui::Id::unique("gear"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(self.settings.lang().texts().settings);
        let tint = if resp.hovered() {
            Color32::WHITE
        } else {
            GEAR_COLOR
        };
        let tex = self.gear.texture(&ctx, "gear", px(gear_side));
        egui::Image::from_texture(tex).tint(tint).paint_at(ui, gear);
        if resp.clicked() {
            self.open_settings();
        }

        if self.settings_open {
            self.settings_ui(&ctx, &mut actions);
        }
        actions
    }

    fn name_ui(&mut self, ui: &mut egui::Ui, at: egui::Pos2, actions: &mut Vec<Action>) {
        let font = FontId::proportional(20.0);
        if let Some((text, first)) = &mut self.editing {
            let rect = Rect::from_center_size(at, Vec2::new(280.0, 30.0));
            let edit = egui::TextEdit::singleline(text)
                .font(font)
                .align(Align2::CENTER_CENTER)
                .char_limit(self.max_name_bytes)
                .desired_width(rect.width());
            let resp = ui.put(rect, edit);
            let opened = std::mem::take(first);
            if opened {
                resp.request_focus();
            }
            let (enter, escape) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::Enter),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if escape {
                self.editing = None;
            } else if enter || (!opened && !resp.has_focus()) {
                // Enter или щелчок мимо поля – сохранить.
                let text = self.editing.take().map(|e| e.0).unwrap_or_default();
                if self.rename(&text) {
                    actions.push(Action::Changed);
                }
            }
            return;
        }

        let galley = ui
            .painter()
            .layout_no_wrap(self.settings.name.clone(), font, NAME_COLOR);
        let rect = Rect::from_center_size(at, galley.size());
        let resp = ui
            .interact(rect.expand(6.0), egui::Id::unique("name"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(self.settings.lang().texts().rename);
        let color = if resp.hovered() {
            Color32::WHITE
        } else {
            NAME_COLOR
        };
        // Встроенный шрифт egui тонкий: второй проход со сдвигом в полпикселя
        // делает надпись плотнее, как полужирную.
        let shift = Vec2::new(0.5 / ui.ctx().pixels_per_point().max(1.0), 0.0);
        ui.painter()
            .galley_with_override_text_color(rect.min, galley.clone(), color);
        ui.painter()
            .galley_with_override_text_color(rect.min + shift, galley, color);
        if resp.hovered() {
            let y = rect.bottom() + 1.0;
            ui.painter()
                .hline(rect.x_range(), y, Stroke::new(1.0, color));
        }
        if resp.clicked() {
            self.editing = Some((self.settings.name.clone(), true));
        }
    }

    /// Меняет имя; `false` – пустое или прежнее.
    fn rename(&mut self, text: &str) -> bool {
        match clean_name(text, self.max_name_bytes) {
            Some(name) if name != self.settings.name => {
                self.settings.name = name;
                self.name_draft = self.settings.name.clone();
                true
            }
            _ => false,
        }
    }

    fn settings_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let modal = egui::Modal::new(egui::Id::unique("settings")).show(ctx, |ui| {
            let size = ctx.content_rect().size();
            ui.set_width(380.0_f32.min(size.x - 36.0));
            ui.set_max_height(size.y - 32.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            egui::ScrollArea::vertical()
                .max_height(size.y - 32.0)
                .show(ui, |ui| self.settings_content(ui, actions));
        });
        // При изменении размера egui центрирует окно по габаритам прошлого кадра.
        if !ctx.content_rect().contains_rect(modal.response.rect) {
            ctx.request_repaint();
        }
        if modal.should_close() {
            self.settings_open = false;
        }
        if !self.settings_open {
            // Закрыли, не убрав фокус с поля имени: сохраняем, что ввели.
            let draft = self.name_draft.clone();
            if self.rename(&draft) {
                actions.push(Action::Changed);
            }
        }
    }
    fn settings_content(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let features = self.features;
        let t = self.settings.lang().texts();

        ui.horizontal(|ui| {
            ui.heading(t.settings);
            // Крестик в той же строке, что и заголовок: по центру по высоте,
            // правым краем вровень с разделителем под ним.
            let size = Vec2::new(18.0, 28.0);
            ui.add_space((ui.available_width() - size.x).max(0.0));
            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
            let color = if resp.hovered() {
                Color32::WHITE
            } else {
                Color32::from_gray(200)
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "×",
                egui::FontId::proportional(32.0),
                color,
            );
            if resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(t.close)
                .clicked()
            {
                self.settings_open = false;
            }
        });
        ui.separator();

        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(t.language);
            for (choice, label) in [
                (Language::Auto, t.system),
                (Language::Ru, "Русский"),
                (Language::En, "English"),
            ] {
                changed |= ui
                    .selectable_value(&mut self.settings.language, choice, label)
                    .changed();
            }
        });
        ui.label(t.name);
        let resp = ui.add(
            egui::TextEdit::singleline(&mut self.name_draft)
                .char_limit(self.max_name_bytes)
                .desired_width(f32::INFINITY),
        );
        if resp.lost_focus() {
            let draft = self.name_draft.clone();
            if self.rename(&draft) {
                actions.push(Action::Changed);
            } else {
                self.name_draft = self.settings.name.clone();
            }
        }
        ui.add_space(4.0);

        let s = &mut self.settings;
        changed |= ui
            .checkbox(&mut s.on_top, t.on_top)
            .on_hover_text(t.top_hint)
            .changed();
        changed |= ui
            .checkbox(&mut s.fullscreen, t.fullscreen)
            .on_hover_text(t.fullscreen_hint)
            .changed();
        if features.autostart {
            changed |= ui
                .checkbox(&mut s.autostart, t.autostart)
                .on_hover_text(t.autostart_hint)
                .changed();
        }
        if features.tray {
            changed |= ui.checkbox(&mut s.close_to_tray, t.close_to_tray).changed();
        }
        let pin = ui.checkbox(&mut s.pin, t.pin).on_hover_text(t.pin_hint);
        changed |= pin.changed();
        if s.pin
            && ui
                .add(egui::Button::new(t.forget).small())
                .on_hover_text(t.forget_hint)
                .clicked()
        {
            actions.push(Action::ForgetPhones);
        }
        if features.audio {
            ui.add_space(4.0);
            ui.label(t.audio);
            ui.spacing_mut().slider_width = (ui.available_width() - 88.0).min(270.0);
            let resp = ui
                .add(
                    egui::Slider::new(
                        &mut s.audio_offset_ms,
                        -MAX_AUDIO_OFFSET_MS..=MAX_AUDIO_OFFSET_MS,
                    )
                    .step_by(10.0)
                    .suffix(t.ms)
                    .custom_formatter(|v, _| format!("{v:+.0}")),
                )
                .on_hover_text(t.audio_hint);
            changed |= resp.changed();
        }
        if changed {
            actions.push(Action::Changed);
        }

        ui.add_space(6.0);
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button(t.log).clicked() {
                actions.push(Action::OpenLog);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(concat!("RepeatMyScreen ", env!("CARGO_PKG_VERSION")));
            });
        });
    }
}

/// Имя без управляющих символов и лишних пробелов, не длиннее `max_bytes`
/// байт UTF-8. `None` – пустое.
pub fn clean_name(text: &str, max_bytes: usize) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut name = String::new();
    for c in words.join(" ").chars().filter(|c| !c.is_control()) {
        if name.len() + c.len_utf8() > max_bytes {
            break;
        }
        name.push(c);
    }
    let name = name.trim_end().to_owned();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Мой   ПК \n", 50).as_deref(), Some("Мой ПК"));
        assert_eq!(clean_name("   ", 50), None);
        assert_eq!(clean_name("a\u{7}b", 50).as_deref(), Some("ab"));
        // Кириллица – по два байта: обрезается по целым буквам.
        assert_eq!(clean_name("Кухня", 5).as_deref(), Some("Ку"));
        assert_eq!(clean_name("ab cd", 3).as_deref(), Some("ab"));
    }

    #[test]
    fn pictures_render() {
        for svg in [BUTTERFLY_SVG, GEAR_SVG] {
            let p = Picture::new(svg);
            let img = rasterize(&p.tree, 64);
            assert_eq!(img.resolution(), [64, 64]);
            // Что-то нарисовано, но не всё.
            let opaque = img.pixels().iter().filter(|c| c.a() > 128).count();
            assert!(opaque > 200 && opaque < 64 * 64, "{opaque}");
        }
    }

    /// Прогоняет экран через egui без окна: ничего не падает, имя меняется.
    #[test]
    fn home_runs_headless() {
        let ctx = egui::Context::default();
        Home::style(&ctx);
        let mut home = Home::new(Settings::default(), Features::default(), 50);
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(700.0, 470.0))),
            ..Default::default()
        };
        ctx.run_ui(input(), |ui| {
            home.ui(ui);
        })
        .drop_without_applying_deltas();
        home.open_settings();
        ctx.run_ui(input(), |ui| {
            home.ui(ui);
        })
        .drop_without_applying_deltas();
        assert!(home.rename("  Кухня "));
        assert_eq!(home.settings.name, "Кухня");
        assert!(!home.rename("Кухня"));
        assert!(!home.rename(" "));
    }
}
