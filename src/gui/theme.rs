//! Оформление: цвета трёх видов окна (стекло, светлый, тёмный), шрифты, значки и общие элементы — кнопки, строки меню,
//! полоса хода, мягкий градиент окна.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Pos2, Response, Sense, Stroke, StrokeKind, pos2, vec2,
};

/// Вид окна.
#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    /// Тёмное матовое стекло: сквозь окно виден размытый рабочий стол.
    Glass,
    Light,
    Dark,
}

impl Look {
    /// Все виды и их имена в файле настроек.
    pub const ALL: [(Look, &'static str); 3] = [(Look::Glass, "glass"), (Look::Light, "light"), (Look::Dark, "dark")];

    pub fn title(self) -> &'static str {
        match self {
            Look::Glass => t!("Матовое стекло", "Frosted glass"),
            Look::Light => t!("Светлый фон", "Light background"),
            Look::Dark => t!("Тёмный фон", "Dark background"),
        }
    }
}

static LOOK: AtomicU8 = AtomicU8::new(Look::Glass as u8);
/// Под окном лежит размытый рабочий стол (иначе «стекло» рисуется непрозрачным).
static BLUR: AtomicBool = AtomicBool::new(false);

pub fn look() -> Look {
    Look::ALL.into_iter().map(|(l, _)| l).find(|l| *l as u8 == LOOK.load(Relaxed)).unwrap_or(Look::Glass)
}

/// Фон окна.
pub enum Back {
    /// Полоса с вкладками (слева, посередине, справа) и остальное окно (верхний и нижний ряд).
    Bands { title: [Color32; 3], body: [[Color32; 3]; 2] },
    /// Сплошное свечение на всё окно: цвета по сетке, между ними — плавные переходы.
    Glow([[Color32; 5]; 4]),
}

/// Цвета темы.
pub struct Palette {
    pub back: Back,
    pub tab_active: Color32,
    pub tab_idle: Color32,
    pub tab_hover: Color32,
    /// Карточка со списком файлов.
    pub card: Color32,
    pub line: Color32,
    pub text: Color32,
    pub weak: Color32,
    /// Основная (синяя) кнопка и выделение активного.
    pub primary: Color32,
    /// Основной цвет для текста: на тёмном он светлее, чем кнопка.
    pub accent: Color32,
    pub primary_hover: Color32,
    pub primary_down: Color32,
    pub primary_off: Color32,
    pub primary_off_text: Color32,
    pub button: Color32,
    pub button_hover: Color32,
    pub button_down: Color32,
    pub button_line: Color32,
    pub select: Color32,
    /// Выделение в неактивной панели.
    pub select_dim: Color32,
    pub hover: Color32,
    pub field: Color32,
    pub popup: Color32,
    pub track: Color32,
    pub shadow: Color32,
    pub blue: Color32,
    pub sky: Color32,
    pub violet: Color32,
    pub rose: Color32,
    pub green: Color32,
    pub orange: Color32,
    pub yellow: Color32,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Полупрозрачный цвет.
const fn tint(hex: u32, a: u32) -> Color32 {
    const fn part(v: u32, a: u32) -> u8 {
        ((v & 0xFF) * a / 255) as u8
    }
    Color32::from_rgba_premultiplied(part(hex >> 16, a), part(hex >> 8, a), part(hex, a), a as u8)
}

const fn white(a: u32) -> Color32 {
    tint(0xFFFFFF, a)
}

static GLASS: Palette = Palette {
    back: Back::Glow([
        [rgb(0x1D2733), rgb(0x1A283B), rgb(0x182844), rgb(0x1C2738), rgb(0x1D2832)],
        [rgb(0x1A2939), rgb(0x162B4F), rgb(0x152960), rgb(0x172851), rgb(0x1E2A36)],
        [rgb(0x13284A), rgb(0x152A5C), rgb(0x18286E), rgb(0x1F2766), rgb(0x21273D)],
        [rgb(0x172C52), rgb(0x172A63), rgb(0x1F2766), rgb(0x2A294E), rgb(0x292838)],
    ]),
    tab_active: white(30),
    tab_idle: white(10),
    tab_hover: white(20),
    card: white(13),
    line: white(24),
    text: rgb(0xF3F5FA),
    weak: rgb(0xB9C2D3),
    accent: rgb(0x8CCBFF),
    primary: rgb(0x246BE6),
    primary_hover: rgb(0x3379EE),
    primary_down: rgb(0x1B58C6),
    primary_off: tint(0x4C8DFF, 62),
    primary_off_text: rgb(0xA3BADD),
    button: white(22),
    button_hover: white(34),
    button_down: white(14),
    button_line: white(28),
    select: tint(0x4A98FF, 74),
    select_dim: white(26),
    hover: white(16),
    field: tint(0x000000, 70),
    popup: rgb(0x232B40),
    track: white(40),
    shadow: Color32::from_black_alpha(130),
    blue: rgb(0x5DB8E6),
    sky: rgb(0x6CC7F0),
    violet: rgb(0xA99AF5),
    rose: rgb(0xF07FA8),
    green: rgb(0x62C799),
    orange: rgb(0xF39A5B),
    yellow: rgb(0xEDC15A),
};

static LIGHT: Palette = Palette {
    back: Back::Bands {
        title: [rgb(0xDCEBFE), rgb(0xE9F1FD), rgb(0xE3F5FC)],
        body: [[rgb(0xFAFCFF), rgb(0xFBFCFE), rgb(0xFAFDFF)], [rgb(0xF4FCFE), rgb(0xF8FAFE), rgb(0xFAFBFC)]],
    },
    tab_active: rgb(0xFAFCFF),
    tab_idle: rgb(0xE8F1FD),
    tab_hover: rgb(0xF1F7FE),
    card: rgb(0xFCFDFF),
    line: rgb(0xE9E9EC),
    text: rgb(0x1C1B1F),
    weak: rgb(0x68676F),
    accent: rgb(0x1261D1),
    primary: rgb(0x1A6BE0),
    primary_hover: rgb(0x2F7CEB),
    primary_down: rgb(0x1257BE),
    primary_off: rgb(0xD3E3F9),
    primary_off_text: rgb(0x54749F),
    button: rgb(0xFFFFFF),
    button_hover: rgb(0xF7F5F8),
    button_down: rgb(0xEFECF1),
    button_line: rgb(0xE1E0E5),
    select: rgb(0xDBE9FD),
    select_dim: rgb(0xEEEDF1),
    hover: rgb(0xF2F1F5),
    field: rgb(0xFFFFFF),
    popup: rgb(0xFFFFFF),
    track: rgb(0xE9E7EC),
    shadow: Color32::from_black_alpha(36),
    blue: rgb(0x1E8FC6),
    sky: rgb(0x2AA3D9),
    violet: rgb(0x7C5CD6),
    rose: rgb(0xD9467C),
    green: rgb(0x2C9C69),
    orange: rgb(0xE2711D),
    yellow: rgb(0xD69A12),
};

static DARK: Palette = Palette {
    back: Back::Bands {
        title: [rgb(0x1D2C49), rgb(0x202738), rgb(0x1A2D3A)],
        body: [[rgb(0x1D2027), rgb(0x1D1F24), rgb(0x1B2025)], [rgb(0x1A2327), rgb(0x1C1F25), rgb(0x1E1F21)]],
    },
    tab_active: rgb(0x1D2027),
    tab_idle: rgb(0x212B3F),
    tab_hover: rgb(0x2A3650),
    card: rgb(0x23262D),
    line: rgb(0x353943),
    text: rgb(0xEDECF0),
    weak: rgb(0xA8AAB6),
    accent: rgb(0x7CBEFF),
    primary: rgb(0x246BE6),
    primary_hover: rgb(0x3379EE),
    primary_down: rgb(0x1B58C6),
    primary_off: rgb(0x26395A),
    primary_off_text: rgb(0x8FA8D0),
    button: rgb(0x30343E),
    button_hover: rgb(0x3A3F4A),
    button_down: rgb(0x292D36),
    button_line: rgb(0x434854),
    select: rgb(0x1F3D68),
    select_dim: rgb(0x343843),
    hover: rgb(0x2D313A),
    field: rgb(0x1A1C21),
    popup: rgb(0x282B34),
    track: rgb(0x3D424E),
    shadow: Color32::from_black_alpha(110),
    blue: rgb(0x5DB8E6),
    sky: rgb(0x6CC7F0),
    violet: rgb(0xA992F0),
    rose: rgb(0xF07FA8),
    green: rgb(0x62C799),
    orange: rgb(0xF39A5B),
    yellow: rgb(0xEDC15A),
};

/// Цвета текущего вида окна.
pub fn pal(_: &egui::Ui) -> &'static Palette {
    match look() {
        Look::Glass => &GLASS,
        Look::Light => &LIGHT,
        Look::Dark => &DARK,
    }
}

// --------------------------------------------------------------------------------- значки

/// Значки шрифта Segoe Fluent Icons (в Windows 10 — Segoe MDL2 Assets, коды те же).
pub mod ic {
    pub const CHEVRON_DOWN: &str = "\u{E70D}";
    pub const CHEVRON_RIGHT: &str = "\u{E76C}";
    pub const ADD: &str = "\u{E710}";
    pub const CLOSE: &str = "\u{E711}";
    pub const CHECK: &str = "\u{E73E}";
    pub const WIN_MIN: &str = "\u{E921}";
    pub const WIN_MAX: &str = "\u{E922}";
    pub const WIN_RESTORE: &str = "\u{E923}";
    pub const WIN_CLOSE: &str = "\u{E8BB}";
    pub const BACK: &str = "\u{E72B}";
    pub const FORWARD: &str = "\u{E72A}";
    pub const UP: &str = "\u{E74A}";
    pub const REFRESH: &str = "\u{E72C}";
    pub const LOCK: &str = "\u{E72E}";
    pub const DESKTOP: &str = "\u{E7F4}";
    pub const DOWNLOAD: &str = "\u{E896}";
    pub const DOCUMENT: &str = "\u{E8A5}";
    pub const PICTURE: &str = "\u{E8B9}";
    pub const VIDEO: &str = "\u{E714}";
    pub const MUSIC: &str = "\u{E8D6}";
    pub const COMPUTER: &str = "\u{E977}";
    pub const DRIVE: &str = "\u{EDA2}";
    pub const USB: &str = "\u{E88E}";
    pub const NETWORK: &str = "\u{E968}";
    pub const DISC: &str = "\u{E958}";
    pub const FOLDER: &str = "\u{E8B7}";
    pub const NEW_FOLDER: &str = "\u{E8F4}";
    pub const ARCHIVE: &str = "\u{F012}";
    pub const OPEN: &str = "\u{E8E5}";
    pub const OPEN_WITH: &str = "\u{E7AC}";
    pub const NEW_TAB: &str = "\u{E8A7}";
    pub const CUT: &str = "\u{E8C6}";
    pub const COPY: &str = "\u{E8C8}";
    pub const PASTE: &str = "\u{E77F}";
    pub const RENAME: &str = "\u{E8AC}";
    pub const DELETE: &str = "\u{E74D}";
    pub const PROPERTIES: &str = "\u{E946}";
    pub const LINK: &str = "\u{E71B}";
    pub const REVEAL: &str = "\u{E838}";
    pub const TO_PANE: &str = "\u{E8AB}";
    pub const EXTRACT: &str = "\u{E898}";
    pub const TWO_PANES: &str = "\u{E89A}";
    pub const HIDDEN: &str = "\u{E7B3}";
    pub const GLASS: &str = "\u{E727}";
    pub const SUN: &str = "\u{E706}";
    pub const MOON: &str = "\u{E708}";
    pub const UPDATE: &str = "\u{E895}";
    pub const JOURNAL: &str = "\u{E81C}";
    pub const WARNING: &str = "\u{E7BA}";
}

pub fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icons".into()))
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

pub fn icon(glyph: &str, size: f32) -> egui::RichText {
    egui::RichText::new(glyph).font(icon_font(size))
}

/// Нарисовать значок по центру точки.
pub fn paint_icon(p: &egui::Painter, center: Pos2, glyph: &str, size: f32, color: Color32) {
    p.text(center, Align2::CENTER_CENTER, glyph, icon_font(size), color);
}

/// Текст в одну строку, обрезанный многоточием по ширине. Возвращает занятую ширину.
pub fn paint_text(p: &egui::Painter, left_center: Pos2, max_w: f32, text: &str, font: FontId, color: Color32) -> f32 {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(0.0));
    let g = p.layout_job(job);
    let size = g.size();
    p.galley(left_center - vec2(0.0, size.y / 2.0), g, color);
    size.x
}

// --------------------------------------------------------------------------------- настройка egui

/// Шрифты Windows: Segoe UI (обычный и полужирный) и значки. Если файла нет, вместо него — встроенный.
pub fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = Path::new(&std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join("Fonts");
    let mut load = |name: &str, files: &[&str]| -> bool {
        let Some(bytes) = files.iter().find_map(|f| std::fs::read(dir.join(f)).ok()) else { return false };
        // Segoe UI сидит в строке низко — приподнять, чтобы текст стоял вровень со значками.
        let y_offset_factor = if name.starts_with("segoe-") && name != "segoe-semibold" { 0.0 } else { -0.07 };
        let tweak = egui::FontTweak { y_offset_factor, ..Default::default() };
        fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes).tweak(tweak)));
        true
    };
    let segoe = load("segoe", &["segoeui.ttf"]);
    let bold = load("segoe-semibold", &["seguisb.ttf", "segoeuib.ttf"]);
    let extra: Vec<&str> = [("segoe-symbol", "seguisym.ttf"), ("segoe-emoji", "seguiemj.ttf")]
        .into_iter()
        .filter(|(n, f)| load(n, &[f]))
        .map(|(n, _)| n)
        .collect();
    let icons = load("segoe-icons", &["SegoeIcons.ttf", "segmdl2.ttf"]);

    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    if segoe {
        prop.insert(0, "segoe".into());
    }
    prop.extend(extra.into_iter().map(String::from));
    let base = prop.clone();
    let with_first = |first: Option<&str>| first.map(String::from).into_iter().chain(base.iter().cloned()).collect::<Vec<_>>();
    fonts.families.insert(FontFamily::Name("semibold".into()), with_first(bold.then_some("segoe-semibold")));
    fonts.families.insert(FontFamily::Name("icons".into()), with_first(icons.then_some("segoe-icons")));
    ctx.set_fonts(fonts);
}

/// Стили egui: стекло и тёмный вид делят тёмную тему, поэтому при смене вида она настраивается заново.
fn setup_styles(ctx: &egui::Context) {
    let dark = if look() == Look::Glass { &GLASS } else { &DARK };
    for (theme, p) in [(egui::Theme::Light, &LIGHT), (egui::Theme::Dark, dark)] {
        ctx.style_mut_of(theme, |s| {
            let v = &mut s.visuals;
            let widget = |w: &mut egui::style::WidgetVisuals, fill, line, text| {
                w.weak_bg_fill = fill;
                w.bg_stroke = Stroke::new(1.0, line);
                w.fg_stroke = Stroke::new(1.0, text);
                w.corner_radius = CornerRadius::same(6);
                w.expansion = 0.0;
            };
            widget(&mut v.widgets.noninteractive, p.card, p.line, p.text);
            widget(&mut v.widgets.inactive, p.button, p.button_line, p.text);
            widget(&mut v.widgets.hovered, p.button_hover, p.button_line, p.text);
            widget(&mut v.widgets.active, p.button_down, p.button_line, p.text);
            widget(&mut v.widgets.open, p.button_hover, p.button_line, p.text);
            v.widgets.noninteractive.bg_fill = p.card;
            v.widgets.inactive.bg_fill = p.button;
            v.widgets.hovered.bg_fill = p.button_hover;
            v.widgets.active.bg_fill = p.button_down;
            v.widgets.open.bg_fill = p.button_hover;
            v.weak_text_color = Some(p.weak);
            v.selection.bg_fill = p.select;
            v.selection.stroke = Stroke::new(1.0, p.primary);
            v.text_cursor.stroke = Stroke::new(1.5, p.primary);
            v.hyperlink_color = p.accent;
            v.extreme_bg_color = p.field;
            v.text_edit_bg_color = Some(p.field);
            v.faint_bg_color = p.hover;
            v.panel_fill = match &p.back {
                Back::Bands { body, .. } => body[0][1],
                Back::Glow(grid) => grid[1][2],
            };
            v.window_fill = p.popup;
            v.window_stroke = Stroke::new(1.0, p.line);
            v.window_corner_radius = CornerRadius::same(10);
            v.menu_corner_radius = CornerRadius::same(8);
            let shadow = egui::Shadow { offset: [0, 6], blur: 20, spread: 0, color: p.shadow };
            v.window_shadow = shadow;
            v.popup_shadow = shadow;
            v.table.striped = false;
            v.table.header_stroke = Stroke::new(1.0, p.line);
            // Границы столбцов видны, только когда на них навели мышь (их можно тянуть).
            v.table.resize_stroke = Some(Stroke::new(1.0, Color32::TRANSPARENT));
            v.table.cell_margin = Margin::symmetric(8, 0);
            s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(11.0));
            s.spacing.button_padding = vec2(12.0, 6.0);
            s.spacing.interact_size.y = 28.0;
            s.spacing.menu_margin = Margin::same(5);
        });
    }
}

/// Сменить вид окна. `alpha` — видеокарта умеет прозрачное окно.
pub fn set_look(ctx: &egui::Context, hwnd: isize, alpha: bool, look: Look) {
    LOOK.store(look as u8, Relaxed);
    BLUR.store(hwnd != 0 && alpha && super::chrome::blur_behind(hwnd, look == Look::Glass) && look == Look::Glass, Relaxed);
    setup_styles(ctx);
    let dark = look != Look::Light;
    ctx.set_theme(if dark { egui::Theme::Dark } else { egui::Theme::Light });
    // Рамку и системное меню окна рисует Windows — ей тоже нужна тема.
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(if dark { egui::SystemTheme::Dark } else { egui::SystemTheme::Light }));
}

/// Чем залить кадр до рисования: под стеклом пусто, там видно рабочий стол.
pub fn clear_color(visuals: &egui::Visuals) -> [f32; 4] {
    if BLUR.load(Relaxed) { [0.0; 4] } else { visuals.panel_fill.to_normalized_gamma_f32() }
}

pub fn load_look() -> Look {
    let saved = super::settings::get("theme");
    Look::ALL.into_iter().find(|(_, key)| saved == *key).map_or(Look::Glass, |(l, _)| l)
}

pub fn save_look(look: Look) {
    let key = Look::ALL.into_iter().find(|(l, _)| *l == look).map(|(_, key)| key);
    super::settings::set("theme", key.into());
}

// --------------------------------------------------------------------------------- элементы

/// Сколько своего цвета у стекла: остальное — размытый рабочий стол под окном.
const GLASS_ALPHA: f32 = 0.76;

/// Фон стекла: синее свечение посередине, к краям — серо-синий.
fn glow(ui: &egui::Ui, grid: &[[Color32; 5]; 4]) {
    const NX: usize = 24;
    const NY: usize = 18;
    let r = ui.max_rect();
    let alpha = if BLUR.load(Relaxed) { GLASS_ALPHA } else { 1.0 };
    // Место в сетке и доля следующей клетки; сглажена, чтобы не было видно изломов.
    let cell = |k: usize, n: usize, cells: usize| {
        let v = k as f32 / n as f32 * cells as f32;
        let i = (v as usize).min(cells - 1);
        let t = v - i as f32;
        (i, t * t * (3.0 - 2.0 * t))
    };
    let mut mesh = egui::Mesh::default();
    for j in 0..=NY {
        let (row, ty) = cell(j, NY, 3);
        for i in 0..=NX {
            let (col, tx) = cell(i, NX, 4);
            let line = |y: usize| grid[y][col].lerp_to_gamma(grid[y][col + 1], tx);
            let at = pos2(r.left() + r.width() * i as f32 / NX as f32, r.top() + r.height() * j as f32 / NY as f32);
            mesh.colored_vertex(at, line(row).lerp_to_gamma(line(row + 1), ty).gamma_multiply(alpha));
        }
    }
    let w = NX as u32 + 1;
    for j in 0..NY as u32 {
        for i in 0..NX as u32 {
            let a = j * w + i;
            mesh.add_triangle(a, a + 1, a + w);
            mesh.add_triangle(a + 1, a + w + 1, a + w);
        }
    }
    ui.painter().add(mesh);
}

/// Фон окна: свечение стекла или голубая полоса вкладок и поле с мягкими переливами.
pub fn backdrop(ui: &egui::Ui, title_h: f32) {
    let (title, body) = match &pal(ui).back {
        Back::Glow(grid) => return glow(ui, grid),
        Back::Bands { title, body } => (title, body),
    };
    let r = ui.max_rect();
    let split = r.top() + title_h;
    let mut mesh = egui::Mesh::default();
    let mut band = |top: f32, bottom: f32, a: &[Color32; 3], b: &[Color32; 3]| {
        let base = mesh.vertices.len() as u32;
        for (y, row) in [(top, a), (bottom, b)] {
            for (i, c) in row.iter().enumerate() {
                mesh.colored_vertex(pos2(r.left() + r.width() * i as f32 / 2.0, y), *c);
            }
        }
        for i in 0..2 {
            mesh.add_triangle(base + i, base + i + 1, base + i + 3);
            mesh.add_triangle(base + i + 1, base + i + 4, base + i + 3);
        }
    };
    band(r.top(), split, title, title);
    band(split, r.bottom(), &body[0], &body[1]);
    ui.painter().add(mesh);
}

/// Окно поверх программы.
pub fn modal(ctx: &egui::Context, id: &'static str) -> egui::Modal {
    let style = ctx.global_style();
    egui::Modal::new(egui::Id::unique(id))
        .frame(egui::Frame::window(&style).inner_margin(Margin::same(20)))
        .backdrop_color(Color32::from_black_alpha(if style.visuals.dark_mode { 110 } else { 60 }))
}

/// Цвет сообщения (`GOOD`, `RED`, `AMBER`), который читается на фоне текущей темы.
pub fn tone(ui: &egui::Ui, color: Color32) -> Color32 {
    match color {
        super::GOOD => pal(ui).accent,
        _ if !ui.visuals().dark_mode => color,
        super::RED => rgb(0xFF7F8A),
        super::AMBER => rgb(0xE8B04A),
        _ => color,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Btn {
    /// Главное действие — синяя.
    Primary,
    /// Обычная белая.
    Plain,
    /// Белая с красным текстом: удаление, остановка.
    Danger,
    /// Белая, но сейчас включена (переключатель).
    On,
}

pub fn button(ui: &mut egui::Ui, kind: Btn, enabled: bool, text: &str) -> Response {
    button_sized(ui, kind, enabled, text, vec2(84.0, 32.0))
}

pub fn button_sized(ui: &mut egui::Ui, kind: Btn, enabled: bool, text: &str, min: egui::Vec2) -> Response {
    let p = pal(ui);
    let enabled = enabled && ui.is_enabled();
    let color = match kind {
        Btn::Primary if enabled => Color32::WHITE,
        Btn::Primary => p.primary_off_text,
        _ if !enabled => p.weak.gamma_multiply(0.7),
        Btn::Danger => tone(ui, super::RED),
        Btn::On => p.accent,
        Btn::Plain => p.text,
    };
    let g = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), color);
    let size = vec2((g.size().x + 28.0).max(min.x), min.y);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, enabled, text));
    let (hot, down) = (enabled && resp.hovered(), enabled && resp.is_pointer_button_down_on());
    let (fill, line) = match kind {
        Btn::Primary if !enabled => (p.primary_off, p.primary_off),
        Btn::Primary if down => (p.primary_down, p.primary_down),
        Btn::Primary if hot => (p.primary_hover, p.primary_hover),
        Btn::Primary => (p.primary, p.primary),
        Btn::On if !hot => (p.select, p.select),
        _ if down => (p.button_down, p.button_line),
        _ if hot => (p.button_hover, p.button_line),
        _ => (p.button, p.button_line),
    };
    ui.painter().rect(rect, 6.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);
    if resp.has_focus() {
        ui.painter().rect_stroke(rect.expand(2.0), 8.0, Stroke::new(1.5, p.primary), StrokeKind::Outside);
    }
    ui.painter().galley(rect.center() - g.size() / 2.0, g, color);
    resp
}

/// Плоская кнопка-значок (назад, вперёд, закрыть…).
pub fn icon_button(ui: &mut egui::Ui, enabled: bool, glyph: &str, size: f32, side: egui::Vec2, name: &str) -> Response {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(side, if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, enabled, name));
    if enabled && (resp.hovered() || resp.has_focus()) {
        let fill = if resp.is_pointer_button_down_on() { p.track } else { p.hover };
        ui.painter().rect_filled(rect, 6.0, fill);
    }
    paint_icon(ui.painter(), rect.center(), glyph, size, if enabled { p.text } else { p.weak.gamma_multiply(0.45) });
    resp
}

/// Строка меню: значок (или галочка), текст и клавиши справа.
pub fn menu_item(ui: &mut egui::Ui, enabled: bool, glyph: &str, text: &str, keys: &str) -> bool {
    let p = pal(ui);
    let color = if enabled { p.text } else { p.weak.gamma_multiply(0.7) };
    let font = FontId::proportional(13.0);
    let g = ui.painter().layout_no_wrap(text.to_string(), font.clone(), color);
    let k = ui.painter().layout_no_wrap(keys.to_string(), FontId::proportional(12.0), p.weak);
    let natural = 34.0 + g.size().x + if keys.is_empty() { 14.0 } else { 40.0 + k.size().x };
    let w = if ui.is_sizing_pass() { natural } else { natural.max(ui.available_width()) };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::MenuItem, enabled, text));
    if enabled && (resp.hovered() || resp.has_focus()) {
        ui.painter().rect_filled(rect, 5.0, p.hover);
    }
    paint_icon(ui.painter(), pos2(rect.left() + 17.0, rect.center().y), glyph, 14.0, if enabled { p.weak } else { color });
    let y = |h: f32| rect.center().y - h / 2.0;
    ui.painter().galley(pos2(rect.left() + 34.0, y(g.size().y)), g, color);
    ui.painter().galley(pos2(rect.right() - 12.0 - k.size().x, y(k.size().y)), k, p.weak);
    resp.clicked()
}

pub fn menu_line(ui: &mut egui::Ui) {
    let w = if ui.is_sizing_pass() { 40.0 } else { ui.available_width() };
    let (rect, _) = ui.allocate_exact_size(vec2(w, 7.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, pal(ui).line));
}

/// Полоса хода с подписью внутри.
pub fn progress(ui: &mut egui::Ui, frac: f32, text: &str, size: egui::Vec2) {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::ProgressIndicator, true, text));
    let radius = (size.y / 2.0).min(6.0);
    ui.painter().rect_filled(rect, radius, p.track);
    let mut done = rect;
    done.set_width(rect.width() * frac.clamp(0.0, 1.0));
    // Заливку режет прямоугольник отсечения: скругление остаётся ровным при любом проценте.
    ui.painter().with_clip_rect(done).rect_filled(rect, radius, p.primary);
    if text.is_empty() {
        return;
    }
    // Подпись видна и на заливке, и на пустой части: каждая половина — своим цветом.
    let mut rest = rect;
    rest.set_left(done.right());
    for (clip, color) in [(done, Color32::WHITE), (rest, p.text)] {
        ui.painter().with_clip_rect(clip).text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(12.0), color);
    }
}
