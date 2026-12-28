//! Файловый менеджер EasyZip: одна или две панели (как в 7-Zip), папки и архивы открываются
//! одинаково, файлы — программами Windows, архив целиком распаковывается «на месте».

mod band;
mod chrome;
mod dnd;
mod drives;
mod extract;
mod http;
mod landing;
mod model;
mod pack;
mod settings;
mod shell;
mod tabs;
mod temps;
mod theme;
mod tree;
mod update;
mod view;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use easyzip::{Ctx, EzError, Job, Selection, Settings, analyze, error_kind, journal, space};
use eframe::egui::{self, Color32, Sense};

use extract::ExtractDialog;
use landing::{Landing, Place};
use model::{ArchiveTree, Kind, Location, Row, SortBy, is_archive_name, read_folder, sort_rows};
use tabs::{Tab, all_panes};

/// Всё хорошо: места хватает, готово. Рисуется основным цветом темы.
pub const GOOD: Color32 = Color32::from_rgb(18, 97, 209);
// На тёмном фоне эти два светлее — см. `theme::tone`.
pub const RED: Color32 = Color32::from_rgb(216, 44, 60);
pub const AMBER: Color32 = Color32::from_rgb(168, 108, 0);
const ROW_HEIGHT: f32 = 28.0;

/// Строка «подпись: значение» с подписью фиксированной ширины.
pub fn info_row(ui: &mut egui::Ui, key: &str, value: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(118.0, 22.0), Sense::hover());
        let font = egui::TextStyle::Body.resolve(ui.style());
        let color = ui.visuals().weak_text_color();
        ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, key, font, color);
        value(ui);
    });
}

/// Сколько прошло — по часам: 0:42, 12:34, 1:02:03.
pub fn fmt_clock(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Сколько осталось — без лишней точности: это прогноз, а не часы.
pub fn fmt_left(secs: u64) -> String {
    let to = |step: u64| secs.div_ceil(step) * step;
    match secs {
        0..10 => tf!("{} с", "{} s", secs.max(1)),
        10..60 => match to(5) {
            60 => t!("1 мин", "1 min").into(),
            s => tf!("{s} с", "{s} s"),
        },
        60..600 => match to(10) {
            s if s % 60 == 0 => tf!("{} мин", "{} min", s / 60),
            s => tf!("{} мин {} с", "{} min {} s", s / 60, s % 60),
        },
        600..3600 => match to(60) {
            3600 => t!("1 ч", "1 h").into(),
            s => tf!("{} мин", "{} min", s / 60),
        },
        _ => match to(300) {
            s if s % 3600 == 0 => tf!("{} ч", "{} h", s / 3600),
            s => tf!("{} ч {} мин", "{} h {} min", s / 3600, s % 3600 / 60),
        },
    }
}

fn fmt_time(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t).format(t!("%d.%m.%Y %H:%M", "%Y-%m-%d %H:%M")).to_string()
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Имя папки; у диска, у которого имени нет, — путь.
fn folder_name(p: &Path) -> String {
    Some(file_name(p)).filter(|n| !n.is_empty()).unwrap_or_else(|| p.display().to_string())
}

// --------------------------------------------------------------------------------- значки

#[derive(Default)]
struct IconCache {
    textures: HashMap<String, Option<egui::TextureHandle>>,
    types: HashMap<String, String>,
}

impl IconCache {
    fn icon(&mut self, ctx: &egui::Context, row: &Row) -> Option<egui::TextureHandle> {
        let ext = row.ext().unwrap_or_default();
        let (key, path, is_dir, real) = match row.kind {
            Kind::Drive => (format!("drive:{}", row.path.display()), row.path.display().to_string(), true, true),
            Kind::Folder | Kind::ArcFolder => ("folder".into(), "folder".into(), true, false),
            Kind::File if matches!(ext.as_str(), "exe" | "lnk" | "ico" | "url" | "msi" | "cur") => {
                (format!("path:{}", row.path.display()), row.path.display().to_string(), false, true)
            }
            _ => (format!("ext:{ext}"), format!("file.{ext}"), false, false),
        };
        if let Some(t) = self.textures.get(&key) {
            return t.clone();
        }
        let tex = shell::icon(&path, is_dir, real).map(|i| {
            let img = egui::ColorImage::from_rgba_unmultiplied([i.width, i.height], &i.rgba);
            ctx.load_texture(key.clone(), img, egui::TextureOptions::LINEAR)
        });
        self.textures.insert(key, tex.clone());
        tex
    }

    fn type_name(&mut self, row: &Row) -> String {
        if let Some((_, _, kind)) = row.drive {
            return kind.to_string();
        }
        let ext = row.ext();
        let key = if row.kind.is_dir() { "\u{0}dir".to_string() } else { ext.clone().unwrap_or_default() };
        if let Some(t) = self.types.get(&key) {
            return t.clone();
        }
        let mut t = shell::type_name(if row.kind.is_dir() { None } else { Some(ext.as_deref().unwrap_or("")) });
        if t.is_empty() {
            t = match (&ext, row.kind.is_dir()) {
                (_, true) => t!("Папка с файлами", "File folder").into(),
                (Some(e), _) => tf!("Файл «{}»", "{} file", e.to_uppercase()),
                (None, _) => t!("Файл", "File").into(),
            };
        }
        self.types.insert(key, t.clone());
        t
    }
}

// --------------------------------------------------------------------------------- задачи

/// Что сделать после извлечения из архива.
enum Then {
    /// Открыть файл программой Windows.
    Open,
    /// Открыть извлечённый архив внутри EasyZip.
    Browse,
    /// Сообщить, куда извлечено.
    Report(PathBuf),
}

enum TaskResult {
    Folder {
        generation: u64,
        rows: std::io::Result<Vec<Row>>,
    },
    ArchiveOpened {
        file: PathBuf,
        inner: String,
        password: Option<String>,
        result: anyhow::Result<Box<dyn Job>>,
    },
    Extracted {
        job: Box<dyn Job>,
        sel: Selection,
        dest: PathBuf,
        then: Then,
        result: anyhow::Result<Vec<PathBuf>>,
    },
    /// Пароль, введённый после «броска», проверен.
    Checked {
        job: Box<dyn Job>,
        sel: Selection,
        place: Place,
        password: String,
        result: Result<(), String>,
    },
    FileOp {
        what: String,
        result: Result<(), String>,
        select: Option<String>,
    },
    Added(Box<pack::Added>),
}

struct Task {
    /// Вкладка и панель, к которым относится результат.
    tab: u64,
    pane: usize,
    title: String,
    ctx: Ctx,
    rx: Receiver<TaskResult>,
    started: Instant,
    cancellable: bool,
    /// Только открывает архив: если вкладку закроют, результат не нужен.
    opening: bool,
}

/// Какие из выбранных файлов уже есть в папке `dest` (пути относительно неё).
fn already_there(job: &dyn Job, sel: &Selection, dest: &Path) -> Vec<String> {
    // Папок гораздо меньше, чем файлов: в тех, которых на диске нет, файлы можно не искать.
    let mut dirs: HashMap<PathBuf, bool> = HashMap::new();
    let there = |rel: &str, dirs: &mut HashMap<PathBuf, bool>| {
        let mut p = dest.to_path_buf();
        p.extend(easyzip::util::safe_parts(rel));
        let Some(dir) = p.parent() else { return false };
        *dirs.entry(dir.to_path_buf()).or_insert_with_key(|d| d.is_dir()) && p.exists()
    };
    let files = job.stream_plan(sel).into_iter().filter(|i| !i.is_dir);
    files.filter(|i| there(&i.rel, &mut dirs)).map(|i| i.rel).collect()
}

/// Окно Windows «Куда извлечь».
fn pick_folder(near: Option<&Path>) -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if std::env::var_os("EASYZIP_TEST_NO_LAUNCH").is_some() {
        eprintln!("pick folder near {near:?}");
        return std::env::var_os("EASYZIP_TEST_PICK").map(PathBuf::from);
    }
    let dialog = rfd::FileDialog::new().set_title(t!("Куда извлечь", "Extract to"));
    match near {
        Some(dir) => dialog.set_directory(dir),
        None => dialog,
    }
    .pick_folder()
}

/// Что повторить после ввода пароля.
enum Retry {
    Open {
        file: PathBuf,
        inner: String,
    },
    Extract {
        sel: Selection,
        dest: PathBuf,
        then: Then,
    },
    /// Файлы под паролем перетащили в другую программу: распаковать туда, куда бросили.
    Drop {
        sel: Selection,
        place: Place,
    },
    Add(pack::AddRequest),
}

struct PasswordPrompt {
    tab: u64,
    pane: usize,
    title: String,
    wrong: bool,
    /// Пояснение под заголовком (что будет после ввода) и подробности к нему.
    note: Option<(String, String)>,
    text: String,
    retry: Retry,
}

struct ArchiveSession {
    file: PathBuf,
    tree: ArchiveTree,
    job: Option<Box<dyn Job>>,
    password: Option<String>,
    format: String,
}

// --------------------------------------------------------------------------------- панель

/// Одна панель: своё место, история, список, выделение и открытый архив.
pub struct Pane {
    loc: Location,
    back: Vec<Location>,
    forward: Vec<Location>,
    rows: Vec<Row>,
    generation: u64,
    loading: bool,
    error: Option<String>,
    address: String,
    address_focus: bool,
    sort: (SortBy, bool),
    selected: BTreeSet<usize>,
    anchor: Option<usize>,
    cursor: Option<usize>,
    scroll_to: Option<usize>,
    pending_select: Vec<String>,
    rename: Option<(usize, String, bool)>,
    rename_after_load: Option<String>,
    session: Option<ArchiveSession>,
    type_ahead: (String, Instant),
    /// Где панель нарисована (для «броска» файлов между панелями).
    rect: egui::Rect,
}

impl Pane {
    fn new() -> Self {
        Pane {
            loc: Location::Computer,
            back: Vec::new(),
            forward: Vec::new(),
            rows: Vec::new(),
            generation: 0,
            loading: false,
            error: None,
            address: String::new(),
            address_focus: false,
            sort: (SortBy::Name, true),
            selected: BTreeSet::new(),
            anchor: None,
            cursor: None,
            scroll_to: None,
            pending_select: Vec::new(),
            rename: None,
            rename_after_load: None,
            session: None,
            type_ahead: (String::new(), Instant::now()),
            rect: egui::Rect::NOTHING,
        }
    }

    fn selection(&self) -> Vec<&Row> {
        self.selected.iter().filter_map(|&i| self.rows.get(i)).collect()
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.selection().iter().filter(|r| matches!(r.kind, Kind::File | Kind::Folder)).map(|r| r.path.clone()).collect()
    }

    /// Выделенное внутри архива (или всё содержимое папки, если ничего не выделено).
    fn archive_selection(&self) -> Option<Selection> {
        let Location::Archive { inner, .. } = &self.loc else { return None };
        let rows = self.selection();
        let paths: Vec<String> = if rows.is_empty() {
            self.rows.iter().map(|r| r.inner.clone()).collect()
        } else {
            rows.iter().map(|r| r.inner.clone()).collect()
        };
        Some(Selection { paths, base: inner.clone(), ..Default::default() })
    }

    fn folder(&self) -> Option<PathBuf> {
        match &self.loc {
            Location::Folder(p) => Some(p.clone()),
            _ => None,
        }
    }

    fn click(&mut self, i: usize, mods: egui::Modifiers) {
        if mods.shift {
            let a = self.anchor.unwrap_or(i);
            if !mods.command {
                self.selected.clear();
            }
            self.selected.extend(a.min(i)..=a.max(i));
        } else if mods.command {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
            self.anchor = Some(i);
        } else {
            self.selected.clear();
            self.selected.insert(i);
            self.anchor = Some(i);
        }
        self.cursor = Some(i);
    }

    fn resort(&mut self, icons: &mut IconCache) {
        let names: Vec<String> = self.selection().iter().map(|r| r.name.clone()).collect();
        let (by, asc) = self.sort;
        sort_rows(&mut self.rows, by, asc, &mut |r: &Row| icons.type_name(r));
        let want: Vec<String> = if self.pending_select.is_empty() { names } else { std::mem::take(&mut self.pending_select) };
        self.selected = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| want.iter().any(|w| w.eq_ignore_ascii_case(&r.name)))
            .map(|(i, _)| i)
            .collect();
        self.cursor = self.selected.iter().next().copied();
        self.anchor = self.cursor;
        self.scroll_to = self.cursor;
        if let Some(name) = self.rename_after_load.take() {
            if let Some(i) = self.rows.iter().position(|r| r.name == name) {
                self.rename = Some((i, name, true));
            }
        }
    }
}

// --------------------------------------------------------------------------------- приложение

pub struct App {
    /// Панели вкладки, которая на экране; у остальных вкладок они лежат в `tabs`.
    panes: [Pane; 2],
    active: usize,
    dual: bool,
    tabs: Vec<Tab>,
    tab: usize,
    next_tab: u64,
    tree: tree::Tree,
    /// Стандартный заголовок окна убран — кнопки окна рисуем сами.
    own_frame: bool,
    #[cfg(debug_assertions)]
    test_menu: bool,
    show_hidden: bool,
    icons: IconCache,
    tasks: Vec<Task>,
    dialog: Option<ExtractDialog>,
    password: Option<PasswordPrompt>,
    /// Подтверждение удаления: (панель, что удалить, навсегда ли — мимо корзины).
    confirm_delete: Option<(usize, Vec<PathBuf>, bool)>,
    /// Окно «Добавить в архив».
    pack: Option<pack::PackDialog>,
    /// Что делать с файлами, которые в архиве уже есть (вопросы по очереди).
    exists: Vec<pack::ExistsPrompt>,
    /// До какого времени держать окно впереди: после «броска» вперёд выходит получатель.
    front_until: Option<Instant>,
    /// Выделение полем, пока его тянут.
    band: Option<band::Band>,
    /// Архивы, в которые сейчас добавляются файлы.
    adding: Vec<PathBuf>,
    toast: Option<(Color32, String, Instant, Option<PathBuf>)>,
    quick: Vec<(&'static str, PathBuf)>,
    drives: Vec<shell::Drive>,
    drive_watch: drives::Watch,
    free_cache: (Instant, String, u64),
    /// Временные папки: каждая удаляется, как только перестаёт быть нужна.
    temps: temps::Temps,
    close_requested: bool,
    title: String,
    hwnd: isize,
    /// Видеокарта умеет прозрачное окно — под стеклом виден рабочий стол.
    alpha: bool,
    /// Начать перетаскивание из этой панели после отрисовки кадра.
    drag_request: Option<usize>,
    /// Свой приёмник «бросков» и общие с ним сведения о панелях.
    drop_shared: Arc<Mutex<dnd::DropShared>>,
    drop_target: Option<windows::Win32::System::Ole::IDropTarget>,
    drop_registered: bool,
    updater: update::Updater,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> Self {
        theme::setup_fonts(&cc.egui_ctx);
        let hwnd = match raw_window_handle::HasWindowHandle::window_handle(cc).map(|h| h.as_raw()) {
            Ok(raw_window_handle::RawWindowHandle::Win32(w)) => w.hwnd.get(),
            _ => 0,
        };
        easyzip::util::set_window_icon(hwnd);
        let own_frame = hwnd != 0 && chrome::install(hwnd, &cc.egui_ctx);
        let alpha = cc.wgpu_render_state.as_ref().is_some_and(|s| s.adapter.get_info().backend == eframe::wgpu::Backend::Dx12);
        theme::set_look(&cc.egui_ctx, hwnd, alpha && own_frame, theme::load_look());
        let drives = shell::drives();
        let mut app = App {
            panes: [Pane::new(), Pane::new()],
            active: 0,
            dual: false,
            tabs: vec![Tab { id: 0, parked: None }],
            tab: 0,
            next_tab: 0,
            tree: tree::Tree::new(),
            own_frame,
            #[cfg(debug_assertions)]
            test_menu: false,
            show_hidden: false,
            icons: IconCache::default(),
            tasks: Vec::new(),
            dialog: None,
            password: None,
            confirm_delete: None,
            pack: None,
            exists: Vec::new(),
            front_until: None,
            band: None,
            adding: Vec::new(),
            toast: None,
            quick: shell::known_folders(),
            drive_watch: drives::Watch::start(drives.clone(), &cc.egui_ctx),
            drives,
            free_cache: (Instant::now() - Duration::from_secs(60), String::new(), 0),
            temps: temps::Temps::new(),
            close_requested: false,
            title: String::new(),
            hwnd,
            alpha: alpha && own_frame,
            drag_request: None,
            drop_shared: Arc::default(),
            drop_target: None,
            drop_registered: false,
            updater: update::Updater::new(&cc.egui_ctx),
        };
        let ctx = cc.egui_ctx.clone();
        app.in_pane(1, |app| app.navigate(Location::Computer, false, &ctx));
        if start.as_deref() == Some(Path::new(update::AFTER_UPDATE)) {
            app.after_update(&ctx);
        } else {
            app.open_path(start, &ctx);
        }
        app
    }

    fn p(&self) -> &Pane {
        &self.panes[self.active]
    }

    fn pm(&mut self) -> &mut Pane {
        &mut self.panes[self.active]
    }

    /// Выполнить действие в указанной панели (как будто она активна).
    fn in_pane<R>(&mut self, pane: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.active;
        self.active = pane;
        let r = f(self);
        self.active = prev;
        r
    }

    fn toast(&mut self, color: Color32, text: impl Into<String>, link: Option<PathBuf>) {
        let text = text.into();
        let level = match color {
            RED => journal::Level::Error,
            AMBER => journal::Level::Warn,
            _ => journal::Level::Info,
        };
        journal::write(level, &text);
        self.toast = Some((color, text, Instant::now(), link));
    }

    /// Открыть путь (из командной строки или брошенный из Проводника) в активной панели.
    fn open_path(&mut self, path: Option<PathBuf>, ctx: &egui::Context) {
        match path {
            Some(p) if p.is_dir() => self.navigate(Location::Folder(p), true, ctx),
            Some(p) if p.is_file() => {
                if let Some(parent) = p.parent() {
                    self.navigate(Location::Folder(parent.to_path_buf()), true, ctx);
                    self.pm().pending_select = vec![file_name(&p)];
                }
                if is_archive_name(&p.to_string_lossy()) {
                    self.open_archive(p, String::new(), None, ctx);
                }
            }
            _ => self.navigate(Location::Computer, false, ctx),
        }
    }

    // ----------------------------------------------------------------------------- навигация

    fn navigate(&mut self, loc: Location, push: bool, ctx: &egui::Context) {
        let p = self.pm();
        if push && loc != p.loc {
            let cur = p.loc.clone();
            p.back.push(cur);
            p.forward.clear();
        }
        p.loc = loc;
        p.address = p.loc.address();
        p.selected.clear();
        p.anchor = None;
        p.cursor = None;
        p.rename = None;
        p.error = None;
        self.load(ctx);
    }

    fn load(&mut self, ctx: &egui::Context) {
        let pane = self.active;
        self.pm().generation += 1;
        match self.p().loc.clone() {
            Location::Computer => {
                self.reload_drives();
                let rows = self.drives.iter().map(drives::drive_row).collect();
                let p = self.pm();
                p.rows = rows;
                p.loading = false;
            }
            Location::Folder(dir) => {
                self.pm().loading = true;
                let (tx, rx) = channel();
                let (generation, hidden, repaint) = (self.p().generation, self.show_hidden, ctx.clone());
                std::thread::spawn(move || {
                    let rows = read_folder(&dir, hidden);
                    let _ = tx.send(TaskResult::Folder { generation, rows });
                    repaint.request_repaint();
                });
                self.tasks.push(Task {
                    tab: self.tab_id(),
                    pane,
                    title: String::new(),
                    ctx: Ctx::new(),
                    rx,
                    started: Instant::now(),
                    cancellable: false,
                    opening: false,
                });
            }
            Location::Archive { file, inner } => {
                if !self.p().session.as_ref().is_some_and(|s| s.file == file) {
                    self.pm().rows.clear();
                    self.open_archive(file, inner, None, ctx);
                    return;
                }
                let rows = self.p().session.as_ref().and_then(|s| s.tree.dirs.get(&inner).cloned());
                let p = &mut self.panes[pane];
                match rows {
                    Some(rows) => {
                        p.rows = rows;
                        p.resort(&mut self.icons);
                    }
                    None => {
                        p.rows.clear();
                        p.error = Some(tf!("В архиве нет папки «{inner}»", "There is no folder “{inner}” in the archive"));
                    }
                }
                p.loading = false;
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.tree.reload(self.show_hidden, ctx);
        let keep: Vec<String> = self.p().selection().iter().map(|r| r.name.clone()).collect();
        self.pm().pending_select = keep;
        if let Location::Archive { file, inner } = self.p().loc.clone() {
            // Архив перечитываем заново: он мог измениться.
            let pw = self.p().session.as_ref().and_then(|s| s.password.clone());
            self.pm().session = None;
            self.open_archive(file, inner, pw, ctx);
        } else {
            self.load(ctx);
        }
    }

    /// Обновить видимые панели, где открыта папка (после файловых операций).
    fn refresh_folders(&mut self, select: Option<String>, ctx: &egui::Context) {
        self.tree.reload(self.show_hidden, ctx);
        for i in 0..2 {
            if !self.dual && i != self.active {
                continue;
            }
            if matches!(self.panes[i].loc, Location::Folder(_)) {
                self.in_pane(i, |app| {
                    let mut want: Vec<String> = app.p().selection().iter().map(|r| r.name.clone()).collect();
                    want.extend(select.clone());
                    app.pm().pending_select = want;
                    app.load(ctx);
                });
            }
        }
    }

    fn sort_by(&mut self, by: SortBy) {
        let p = &mut self.panes[self.active];
        p.sort = if p.sort.0 == by { (by, !p.sort.1) } else { (by, true) };
        p.resort(&mut self.icons);
    }

    fn go_up(&mut self, ctx: &egui::Context) {
        // Вложенный архив лежит во временной папке — «вверх» ведёт туда, где он во внешнем архиве.
        if let Location::Archive { file, inner } = &self.p().loc {
            if inner.is_empty() {
                if let Some(origin) = self.temps.origin_of(file) {
                    let name = file_name(file);
                    self.navigate(origin, true, ctx);
                    self.pm().pending_select = vec![name];
                    return;
                }
            }
        }
        if let Some((parent, name)) = self.p().loc.parent() {
            self.navigate(parent, true, ctx);
            if !name.is_empty() {
                self.pm().pending_select = vec![name];
            }
        }
    }

    fn go_back(&mut self, ctx: &egui::Context) {
        if let Some(loc) = self.pm().back.pop() {
            let cur = self.p().loc.clone();
            self.pm().forward.push(cur);
            self.navigate(loc, false, ctx);
        }
    }

    fn go_forward(&mut self, ctx: &egui::Context) {
        if let Some(loc) = self.pm().forward.pop() {
            let cur = self.p().loc.clone();
            self.pm().back.push(cur);
            self.navigate(loc, false, ctx);
        }
    }

    /// Переход по введённому адресу.
    fn go_address(&mut self, ctx: &egui::Context) {
        let text = self.p().address.trim().trim_matches('"').to_string();
        if text.is_empty() || text.eq_ignore_ascii_case(t!("этот компьютер", "this pc")) {
            self.navigate(Location::Computer, true, ctx);
            return;
        }
        let mut p = PathBuf::from(&text);
        if text.len() == 2 && text.ends_with(':') {
            p = PathBuf::from(format!("{text}\\"));
        }
        if p.is_dir() {
            self.navigate(Location::Folder(p), true, ctx);
        } else if p.is_file() && is_archive_name(&text) {
            self.open_archive(p, String::new(), None, ctx);
        } else if p.is_file() {
            if let Some(parent) = p.parent() {
                self.navigate(Location::Folder(parent.to_path_buf()), true, ctx);
                self.pm().pending_select = vec![file_name(&p)];
            }
        } else {
            self.toast(RED, tf!("Не найдено: {text}", "Not found: {text}"), None);
            let a = self.p().loc.address();
            self.pm().address = a;
        }
    }

    // ----------------------------------------------------------------------------- архивы

    fn open_archive(&mut self, file: PathBuf, inner: String, password: Option<String>, ctx: &egui::Context) {
        journal::info(tf!(
            "Открываю архив {}{}",
            "Opening archive {}{}",
            file.display(),
            if password.is_some() { t!(" (с паролем)", " (with a password)") } else { "" }
        ));
        let task_ctx = Ctx::new();
        let (tx, rx) = channel();
        let (c, f, repaint, pw, inn) = (task_ctx.clone(), file.clone(), ctx.clone(), password.clone(), inner.clone());
        std::thread::spawn(move || {
            let settings = Settings { dest: None, password: pw.clone(), encoding: None };
            let result = analyze(&f, &settings, &c);
            let _ = tx.send(TaskResult::ArchiveOpened { file: f, inner: inn, password: pw, result });
            repaint.request_repaint();
        });
        let title = tf!("Открываю «{}»", "Opening “{}”", file_name(&file));
        self.tasks.push(Task {
            tab: self.tab_id(),
            pane: self.active,
            title,
            ctx: task_ctx,
            rx,
            started: Instant::now(),
            cancellable: true,
            opening: true,
        });
    }

    /// Извлечь в папку пользователя. Если такие файлы там уже есть — сначала спросить, что с ними делать.
    fn extract_to(&mut self, sel: Selection, dest: PathBuf, ctx: &egui::Context) {
        // Занятый архив (`job` нет) сообщит о себе в `extract`.
        let names = self.p().session.as_ref().and_then(|s| s.job.as_ref()).map(|j| already_there(j.as_ref(), &sel, &dest));
        match names {
            Some(names) if !names.is_empty() => {
                let (tab, pane) = (self.tab_id(), self.active);
                self.exists.push(pack::ExistsPrompt { tab, pane, names, what: pack::Clash::Extract { sel, dest } });
            }
            _ => self.extract(sel, dest.clone(), Then::Report(dest), ctx),
        }
    }

    fn extract(&mut self, sel: Selection, dest: PathBuf, then: Then, ctx: &egui::Context) {
        let pane = self.active;
        let Some(session) = self.pm().session.as_mut() else { return };
        let Some(mut job) = session.job.take() else {
            self.toast(
                AMBER,
                t!(
                    "Архив занят — дождитесь окончания текущей операции",
                    "The archive is busy: wait until the current operation finishes"
                ),
                None,
            );
            return;
        };
        // Проводник о нехватке места предупреждает сразу — не узнавать же о ней через час работы.
        let need: u64 = job.stream_plan(&sel).iter().map(|i| i.size).sum();
        let free = easyzip::space::free_space(&dest);
        if matches!(then, Then::Report(_)) && free > 0 && need > free {
            session.job = Some(job);
            let text = tf!(
                "Не хватает места: нужно {}, свободно {}",
                "Not enough space: {} needed, {} free",
                easyzip::human(need),
                easyzip::human(free)
            );
            journal::info(format!("{text} ({})", dest.display()));
            return self.toast(RED, text, None);
        }
        let password = session.password.clone();
        journal::info(tf!(
            "Извлекаю из {}: {} → {}",
            "Extracting from {}: {} → {}",
            session.file.display(),
            if sel.paths.is_empty() { t!("всё", "everything").to_string() } else { sel.paths.join(", ") },
            dest.display()
        ));
        let task_ctx = Ctx::new();
        let (tx, rx) = channel();
        let (c, repaint, d, s) = (task_ctx.clone(), ctx.clone(), dest.clone(), sel.clone());
        std::thread::spawn(move || {
            let result = job.extract_selected(&s, &d, password.as_deref(), &c);
            let _ = tx.send(TaskResult::Extracted { job, sel: s, dest: d, then, result });
            repaint.request_repaint();
        });
        let what = if sel.paths.len() == 1 {
            format!("«{}»", sel.paths[0].rsplit('/').next().unwrap_or(""))
        } else {
            easyzip::util::plural(sel.paths.len() as u64, t!("элемент", "item"), t!("элемента", "items"), t!("элементов", "items"))
        };
        self.tasks.push(Task {
            tab: self.tab_id(),
            pane,
            title: tf!("Извлекаю {what}", "Extracting {what}"),
            ctx: task_ctx,
            rx,
            started: Instant::now(),
            cancellable: true,
            opening: false,
        });
    }

    /// Удалить временные папки, которые больше не нужны (вызывается каждый кадр, работает раз
    /// в несколько секунд).
    fn sweep_temps(&mut self, ctx: &egui::Context) {
        if self.temps.idle() {
            return;
        }
        ctx.request_repaint_after(Duration::from_secs(3));
        // Пока что-то извлекается или открывается — подождать: временный архив может быть занят.
        if !self.temps.due() || !self.tasks.is_empty() || self.dialog.is_some() {
            return;
        }
        // Вложенный архив нужен, пока его показывает панель или ждёт ввода пароля.
        let mut showing: Vec<PathBuf> = all_panes(&mut self.panes, &mut self.tabs)
            .filter_map(|p| match &p.loc {
                Location::Archive { file, .. } => Some(file.clone()),
                _ => None,
            })
            .collect();
        if let Some(PasswordPrompt { retry: Retry::Open { file, .. }, .. }) = &self.password {
            showing.push(file.clone());
        }
        // Архив внутри вложенного архива: внешний временный архив нужен, чтобы вернуться «вверх».
        let mut k = 0;
        while k < showing.len() {
            if let Some(Location::Archive { file, .. }) = self.temps.origin_of(&showing[k]) {
                if !showing.contains(&file) {
                    showing.push(file);
                }
            }
            k += 1;
        }
        // Панель ушла из временного архива — закрыть его, чтобы файл можно было удалить.
        for p in all_panes(&mut self.panes, &mut self.tabs) {
            let stale = p.session.as_ref().is_some_and(|s| s.job.is_some() && !showing.contains(&s.file));
            if stale && p.session.as_ref().is_some_and(|s| self.temps.contains(&s.file)) {
                p.session = None;
            }
        }
        let removed = self.temps.sweep(|path| showing.iter().any(|s| s.starts_with(path)));
        // Из истории «назад/вперёд» — убрать удалённое.
        for dir in removed {
            let gone = |l: &Location| match l {
                Location::Archive { file, .. } => file.starts_with(&dir),
                Location::Folder(p) => p.starts_with(&dir),
                Location::Computer => false,
            };
            for p in all_panes(&mut self.panes, &mut self.tabs) {
                p.back.retain(|l| !gone(l));
                p.forward.retain(|l| !gone(l));
            }
        }
    }

    /// Отменить ввод пароля; временная папка для извлечения больше не нужна.
    fn cancel_password(&mut self, ctx: &egui::Context) {
        let Some(p) = self.password.take() else { return };
        match p.retry {
            Retry::Extract { dest, .. } => self.temps.release(&dest),
            Retry::Add(_) => {}
            Retry::Drop { .. } => {
                journal::info(t!("Пароль не введён — перетаскивание отменено", "No password entered, the drag was cancelled"))
            }
            Retry::Open { file, .. } => {
                // Вкладка ждала именно этот архив — показать папку, где он лежит, а не вечную загрузку.
                let near = file.parent().filter(|_| !self.temps.contains(&file)).map(Path::to_path_buf);
                self.in_tab(p.tab, |app| {
                    app.in_pane(p.pane, |app| {
                        let waiting = matches!(&app.p().loc, Location::Archive { file: f, .. } if *f == file);
                        if waiting && app.p().session.is_none() {
                            app.navigate(near.map_or(Location::Computer, Location::Folder), false, ctx);
                        }
                    })
                });
            }
        }
    }

    fn file_op(
        &mut self,
        title: String,
        select: Option<String>,
        ctx: &egui::Context,
        op: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        let what = title.clone();
        std::thread::spawn(move || {
            let result = op();
            let _ = tx.send(TaskResult::FileOp { what, result, select });
            repaint.request_repaint();
        });
        self.tasks.push(Task {
            tab: self.tab_id(),
            pane: self.active,
            title,
            ctx: Ctx::new(),
            rx,
            started: Instant::now(),
            cancellable: false,
            opening: false,
        });
    }

    fn poll_tasks(&mut self, ctx: &egui::Context) {
        let mut done = Vec::new();
        self.tasks.retain(|t| match t.rx.try_recv() {
            Ok(r) => {
                done.push((t.tab, t.pane, r));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
        for (tab, pane, r) in done {
            let asking = self.password.is_some() || !self.exists.is_empty();
            let files_changed = matches!(r, TaskResult::FileOp { .. } | TaskResult::Extracted { .. } | TaskResult::Added(_));
            // Если вкладку уже закрыли, результат (открытый архив или список папки) не нужен.
            self.in_tab(tab, |app| app.in_pane(pane, |app| app.on_task(r, ctx)));
            if tab != self.tab_id() {
                if !asking && (self.password.is_some() || !self.exists.is_empty()) {
                    self.show_tab_id(tab, ctx);
                } else if files_changed {
                    self.refresh_folders(None, ctx);
                }
            }
        }
    }

    fn on_task(&mut self, r: TaskResult, ctx: &egui::Context) {
        match r {
            TaskResult::Folder { generation, rows } => {
                if generation != self.p().generation {
                    return;
                }
                let p = &mut self.panes[self.active];
                p.loading = false;
                match rows {
                    Ok(rows) => {
                        p.rows = rows;
                        p.resort(&mut self.icons);
                    }
                    Err(e) => {
                        p.rows.clear();
                        p.error = Some(tf!("Не удалось открыть папку: {e}", "Could not open the folder: {e}"));
                    }
                }
            }
            TaskResult::ArchiveOpened { file, inner, password, result } => match result {
                Ok(job) => {
                    let entries = job.entries();
                    let tree = ArchiveTree::build(&file, &entries);
                    let format = job.analysis().format.clone();
                    let encrypted = entries.iter().filter(|e| e.encrypted).count();
                    journal::info(tf!(
                        "Архив открыт: {} — {format}, {}, {}, {}{}",
                        "Archive opened: {} — {format}, {}, {}, {}{}",
                        file.display(),
                        easyzip::util::plural(tree.files as u64, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files")),
                        easyzip::util::plural(
                            tree.folders as u64,
                            t!("папка", "folder"),
                            t!("папки", "folders"),
                            t!("папок", "folders")
                        ),
                        easyzip::human(entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum()),
                        if encrypted > 0 {
                            tf!(", зашифровано файлов: {encrypted}", ", encrypted files: {encrypted}")
                        } else {
                            String::new()
                        }
                    ));
                    self.pm().session = Some(ArchiveSession { file: file.clone(), tree, job: Some(job), password, format });
                    let loc = Location::Archive { file, inner };
                    if self.p().loc == loc {
                        self.load(ctx);
                    } else {
                        self.navigate(loc, true, ctx);
                    }
                }
                Err(e) => {
                    let name = file_name(&file);
                    match error_kind(&e) {
                        Some(EzError::NeedPassword) | Some(EzError::WrongPassword) => {
                            journal::info(tf!("Архив {} — {e:#}", "Archive {} — {e:#}", file.display()));
                            self.password = Some(PasswordPrompt {
                                tab: self.tab_id(),
                                pane: self.active,
                                title: tf!("Пароль для «{name}»", "Password for “{name}”"),
                                wrong: matches!(error_kind(&e), Some(EzError::WrongPassword)) || password.is_some(),
                                note: None,
                                text: String::new(),
                                retry: Retry::Open { file, inner },
                            });
                        }
                        Some(EzError::Cancelled) => {}
                        _ => {
                            if matches!(self.p().loc, Location::Archive { .. }) {
                                if let Some((parent, _)) = (Location::Archive { file: file.clone(), inner: String::new() }).parent() {
                                    self.navigate(parent, false, ctx);
                                }
                            }
                            self.toast(RED, tf!("Не удалось открыть «{name}»: {e:#}", "Could not open “{name}”: {e:#}"), None);
                        }
                    }
                }
            },
            TaskResult::Extracted { job, sel, dest, then, result } => {
                if let Some(s) = self.pm().session.as_mut() {
                    s.job = Some(job);
                }
                // Временная папка нужна дальше, только если файл открыт или открыт вложенный архив;
                // при ошибке (кроме запроса пароля) она удаляется сразу.
                let keep_temp = match (&result, &then) {
                    (Ok(files), Then::Open | Then::Browse) => !files.is_empty(),
                    (Err(e), _) => matches!(error_kind(e), Some(EzError::NeedPassword) | Some(EzError::WrongPassword)),
                    _ => false,
                };
                if !keep_temp {
                    self.temps.release(&dest);
                }
                if let Ok(files) = &result {
                    let size: u64 = files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum();
                    journal::info(tf!(
                        "Извлечено {} ({}) в {}",
                        "Extracted {} ({}) to {}",
                        easyzip::util::plural(files.len() as u64, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files")),
                        easyzip::human(size),
                        dest.display()
                    ));
                }
                match result {
                    Ok(files) => match then {
                        Then::Open => {
                            if let Some(f) = files.first() {
                                match self.launch(f) {
                                    Ok(process) => self.temps.set(&dest, temps::Hold::Opened(process)),
                                    Err(e) => {
                                        self.temps.release(&dest);
                                        self.toast(RED, e, None);
                                    }
                                }
                            }
                        }
                        Then::Browse => {
                            if let Some(f) = files.first() {
                                self.temps.set(&dest, temps::Hold::Archive(f.clone()));
                                self.open_archive(f.clone(), String::new(), None, ctx);
                            }
                        }
                        Then::Report(dir) => {
                            let mut text = tf!(
                                "Извлечено {} в {}",
                                "Extracted {} to {}",
                                easyzip::util::plural(
                                    files.len() as u64,
                                    t!("файл", "file"),
                                    t!("файла", "files"),
                                    t!("файлов", "files")
                                ),
                                dir.display()
                            );
                            if !sel.skip.is_empty() {
                                text += &tf!(", пропущено: {}", ", skipped: {}", sel.skip.len());
                            }
                            self.toast(GOOD, text, Some(dir));
                            self.refresh_folders(None, ctx);
                        }
                    },
                    Err(e) => match error_kind(&e) {
                        Some(EzError::NeedPassword) | Some(EzError::WrongPassword) => {
                            journal::info(tf!("Извлечение: {e:#}", "Extraction: {e:#}"));
                            let wrong = matches!(error_kind(&e), Some(EzError::WrongPassword));
                            self.password = Some(PasswordPrompt {
                                tab: self.tab_id(),
                                pane: self.active,
                                title: t!("Пароль для извлечения", "Password for extraction").into(),
                                wrong,
                                note: None,
                                text: String::new(),
                                retry: Retry::Extract { sel, dest, then },
                            });
                        }
                        Some(EzError::Cancelled) => self.toast(AMBER, t!("Извлечение остановлено", "Extraction stopped"), None),
                        _ => self.toast(RED, tf!("Ошибка извлечения: {e:#}", "Extraction error: {e:#}"), None),
                    },
                }
            }
            TaskResult::Checked { job, sel, place, password, result } => {
                if let Some(s) = self.pm().session.as_mut() {
                    s.job = Some(job);
                    if result.is_ok() {
                        s.password = Some(password);
                    }
                }
                match result {
                    Ok(()) => self.finish_drop(sel, place, ctx),
                    Err(e) => self.ask_drop_password(sel, place, Some(e)),
                }
            }
            TaskResult::FileOp { what, result, select } => {
                match result {
                    Ok(_) => journal::info(tf!("{what}: готово", "{what}: done")),
                    Err(e) => self.toast(RED, format!("{what}: {e}"), None),
                }
                self.refresh_folders(select, ctx);
            }
            TaskResult::Added(done) => self.on_added(*done, ctx),
        }
    }

    // ----------------------------------------------------------------------------- действия

    fn open_row(&mut self, i: usize, ctx: &egui::Context) {
        let Some(row) = self.p().rows.get(i).cloned() else { return };
        match row.kind {
            Kind::Drive | Kind::Folder => self.navigate(Location::Folder(row.path.clone()), true, ctx),
            Kind::File if row.is_archive() => self.open_archive(row.path.clone(), String::new(), None, ctx),
            Kind::File => {
                if let Err(e) = shell::open(&row.path) {
                    self.toast(RED, e, None);
                }
            }
            Kind::ArcFolder => self.navigate(Location::Archive { file: row.path.clone(), inner: row.inner.clone() }, true, ctx),
            Kind::ArcFile => {
                let dest = self.temps.reserve(true);
                if row.is_archive() {
                    let here = self.p().loc.clone();
                    self.temps.set_origin(&dest, here);
                }
                let base = row.inner.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
                let sel = Selection { paths: vec![row.inner.clone()], base, ..Default::default() };
                let then = if row.is_archive() { Then::Browse } else { Then::Open };
                self.extract(sel, dest, then, ctx);
            }
        }
    }

    fn extract_selected_to(&mut self, ask: bool, ctx: &egui::Context) {
        let Some(sel) = self.p().archive_selection() else { return };
        let Location::Archive { file, .. } = &self.p().loc else { return };
        let near = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let dest = if ask {
            match pick_folder(Some(&near)) {
                Some(d) => d,
                None => return,
            }
        } else {
            near
        };
        self.extract_to(sel, dest, ctx);
    }

    /// Копировать (или переместить) выделенное в папку соседней панели, как F5/F6 в 7-Zip.
    /// Из архива — извлечь туда.
    fn transfer(&mut self, mv: bool, ctx: &egui::Context) {
        if !self.dual {
            return;
        }
        let other = 1 - self.active;
        if let (Location::Folder(_), Location::Archive { .. }) = (&self.p().loc, &self.panes[other].loc) {
            if mv {
                let text = t!(
                    "В архив файлы только добавляются (F5), исходные остаются на месте",
                    "Files are only added to an archive (F5), the originals stay where they are"
                );
                return self.toast(AMBER, text, None);
            }
            let paths = self.p().selected_paths();
            return self.in_pane(other, |app| app.add_here(paths, ctx));
        }
        let Some(dest) = self.panes[other].folder() else {
            self.toast(
                AMBER,
                t!(
                    "Откройте во второй панели папку — туда будет копирование",
                    "Open a folder in the other pane: files will be copied there"
                ),
                None,
            );
            return;
        };
        match self.p().loc.clone() {
            Location::Folder(src) => {
                let paths = self.p().selected_paths();
                if paths.is_empty() {
                    return;
                }
                if src == dest {
                    self.toast(AMBER, t!("Обе панели показывают одну и ту же папку", "Both panes show the same folder"), None);
                    return;
                }
                let title = tf!(
                    "{} в {}",
                    "{} to {}",
                    if mv { t!("Перемещение", "Moving") } else { t!("Копирование", "Copying") },
                    dest.display()
                );
                self.file_op(title, None, ctx, move || shell::copy_or_move(&paths, &dest, mv));
            }
            Location::Archive { .. } => {
                if mv {
                    self.toast(
                        AMBER,
                        t!("Из архива файлы можно только извлечь (F5)", "Files can only be extracted from an archive (F5)"),
                        None,
                    );
                    return;
                }
                if let Some(sel) = self.p().archive_selection() {
                    self.extract_to(sel, dest, ctx);
                }
            }
            Location::Computer => {}
        }
    }

    /// Окно «Распаковать архив» — для открытого архива или выделенного файла-архива.
    fn open_extract_dialog(&mut self, ctx: &egui::Context) {
        let file = match &self.p().loc {
            Location::Archive { file, .. } => Some(file.clone()),
            _ => self.p().selection().first().filter(|r| r.kind == Kind::File && r.is_archive()).map(|r| r.path.clone()),
        };
        let Some(file) = file else {
            self.toast(AMBER, t!("Выделите архив", "Select an archive"), None);
            return;
        };
        if self.adding.contains(&file) {
            self.toast(AMBER, t!("В этот архив сейчас добавляются файлы", "Files are being added to this archive right now"), None);
            return;
        }
        let (job, pw) = match self.pm().session.as_mut() {
            Some(s) if s.file == file => (s.job.take(), s.password.clone()),
            _ => (None, None),
        };
        // В других вкладках этот архив закрываем: распаковка может его изменить или удалить.
        for s in self.tabs.iter_mut().filter_map(|t| t.parked.as_mut()) {
            for p in s.panes.iter_mut().filter(|p| p.session.as_ref().is_some_and(|s| s.file == file && s.job.is_some())) {
                p.session = None;
            }
        }
        self.dialog = Some(ExtractDialog::new(file, job, pw, ctx));
    }

    fn start_rename(&mut self) {
        if !matches!(self.p().loc, Location::Folder(_)) {
            return;
        }
        let p = self.pm();
        if let Some(&i) = p.selected.iter().next() {
            if let Some(r) = p.rows.get(i) {
                p.rename = Some((i, r.name.clone(), true));
            }
        }
    }

    fn commit_rename(&mut self, ctx: &egui::Context) {
        let Some((i, name, _)) = self.pm().rename.take() else { return };
        let Some(row) = self.p().rows.get(i).cloned() else { return };
        let name = name.trim().to_string();
        if name.is_empty() || name == row.name {
            return;
        }
        if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            self.toast(RED, t!("Имя не может содержать \\ / : * ? \" < > |", "A name cannot contain \\ / : * ? \" < > |"), None);
            return;
        }
        let to = row.path.with_file_name(&name);
        match std::fs::rename(&row.path, &to) {
            Ok(()) => {
                self.pm().pending_select = vec![name];
                self.load(ctx);
                self.refresh_other(ctx);
                self.tree.reload(self.show_hidden, ctx);
            }
            Err(e) => self.toast(RED, tf!("Не удалось переименовать: {e}", "Could not rename: {e}"), None),
        }
    }

    /// Обновить вторую панель, если она показывает папку.
    fn refresh_other(&mut self, ctx: &egui::Context) {
        if self.dual {
            let other = 1 - self.active;
            if matches!(self.panes[other].loc, Location::Folder(_)) {
                self.in_pane(other, |app| app.load(ctx));
            }
        }
    }

    fn new_folder(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.p().folder() else { return };
        let mut name = t!("Новая папка", "New folder").to_string();
        let mut n = 2;
        while dir.join(&name).exists() {
            name = tf!("Новая папка ({n})", "New folder ({n})");
            n += 1;
        }
        match std::fs::create_dir(dir.join(&name)) {
            Ok(()) => {
                self.pm().pending_select = vec![name.clone()];
                self.pm().rename_after_load = Some(name);
                self.load(ctx);
                self.tree.reload(self.show_hidden, ctx);
            }
            Err(e) => self.toast(RED, tf!("Не удалось создать папку: {e}", "Could not create the folder: {e}"), None),
        }
    }

    fn copy(&mut self, cut: bool) {
        let paths = self.p().selected_paths();
        if paths.is_empty() {
            return;
        }
        match shell::clipboard_set(&paths, cut) {
            Ok(()) => {
                let text = tf!(
                    "{} {} в буфер обмена",
                    "{} {} to the clipboard",
                    if cut { t!("Вырезано", "Cut") } else { t!("Скопировано", "Copied") },
                    easyzip::util::plural(
                        paths.len() as u64,
                        t!("элемент", "item"),
                        t!("элемента", "items"),
                        t!("элементов", "items")
                    )
                );
                self.toast(GOOD, text, None)
            }
            Err(e) => self.toast(RED, e, None),
        }
    }

    fn paste_into(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let Some((files, cut)) = shell::clipboard_get() else { return };
        let select = files.first().map(|f| file_name(f));
        let title = if cut { t!("Перемещение", "Moving") } else { t!("Копирование", "Copying") }.to_string();
        self.file_op(title, select, ctx, move || shell::copy_or_move(&files, &dir, cut));
    }

    fn delete(&mut self, ctx: &egui::Context) {
        if let Some((pane, paths, permanent)) = self.confirm_delete.take() {
            if permanent {
                self.in_pane(pane, |app| {
                    app.file_op(t!("Удаление навсегда", "Deleting permanently").into(), None, ctx, move || {
                        shell::delete_permanently(&paths)
                    })
                });
            } else {
                self.in_pane(pane, |app| {
                    app.file_op(t!("Удаление в корзину", "Moving to the Recycle Bin").into(), None, ctx, move || {
                        shell::recycle(&paths)
                    })
                });
            }
        }
    }

    fn free_space(&mut self) -> Option<(String, u64)> {
        let path = match &self.p().loc {
            Location::Computer => return None,
            Location::Folder(p) => p.clone(),
            Location::Archive { file, .. } => file.clone(),
        };
        let root = space::volume_root(&path).unwrap_or_default();
        // Те же цифры, что в боковом меню; сетевые папки и подключённые в папку тома — отдельно.
        if let Some(free) = self.watched_free(&root.to_uppercase()) {
            return Some((root.to_uppercase().trim_end_matches('\\').to_string(), free));
        }
        if self.free_cache.0.elapsed() > Duration::from_secs(2) || self.free_cache.1 != root {
            self.free_cache = (Instant::now(), root.clone(), space::free_space(&path));
        }
        Some((root.to_uppercase().trim_end_matches('\\').to_string(), self.free_cache.2))
    }

    // ----------------------------------------------------------------------------- перетаскивание

    /// Перетащить выделенное из панели (вызывается между кадрами; Windows ведёт перетаскивание
    /// сама до «броска»). В Проводник — файлы с диска или виртуальные файлы из архива,
    /// в соседнюю панель — перемещение (с Ctrl — копирование) или извлечение из архива.
    fn start_drag(&mut self, pane: usize, ctx: &egui::Context) {
        if self.hwnd == 0 {
            return;
        }
        self.active = pane;
        self.sync_drop_shared(ctx);
        let (mut locked, mut own) = (None, None);
        let result = match self.p().loc.clone() {
            Location::Folder(_) => {
                let paths = self.p().selected_paths();
                if paths.is_empty() {
                    return;
                }
                self.drop_shared.lock().unwrap().internal = Some((pane, false));
                let r = dnd::drag_files(self.hwnd, &paths);
                self.drop_shared.lock().unwrap().internal = None;
                // Проводник мог переместить файлы — обновляем.
                self.refresh_folders(None, ctx);
                r.map(|_| ())
            }
            Location::Archive { .. } => {
                let Some(sel) = self.p().archive_selection() else { return };
                let pw = self.drag_password();
                let Some(session) = self.pm().session.as_mut() else { return };
                let Some(job) = session.job.take() else { return };
                journal::info(tf!(
                    "Перетаскивание из {}: {}{}",
                    "Dragging from {}: {}{}",
                    session.file.display(),
                    if sel.paths.is_empty() { t!("всё", "everything").to_string() } else { sel.paths.join(", ") },
                    if pw.known.is_some() {
                        t!(" (пароль введён)", " (password entered)")
                    } else if pw.needed {
                        t!(" (зашифровано — пароль спрошу после «броска»)", " (encrypted: the password will be asked after the drop)")
                    } else {
                        ""
                    }
                ));
                // Папка понадобится, только если файлы попросит программа без поддержки потока.
                let dest = self.temps.reserve(false);
                self.drop_shared.lock().unwrap().internal = Some((pane, true));
                let (state, r) = dnd::drag_from_archive(self.hwnd, job, sel.clone(), dest.clone(), pw);
                self.drop_shared.lock().unwrap().internal = None;
                let (job, error, used, streamed, left_out, landing, folder) = {
                    let mut st = state.lock().unwrap();
                    let left_out = st.left_out();
                    (st.finish(), st.error.take(), st.temp_used(), st.streamed, left_out, st.landing.take(), st.folder.take())
                };
                journal::info(tf!(
                    "Перетаскивание закончено: {}, передано {}{}",
                    "Drag finished: {}, transferred {}{}",
                    match &r {
                        _ if landing.is_some() => t!("нужен пароль", "a password is needed").to_string(),
                        _ if folder.is_some() => t!("распакует EasyZip", "EasyZip will unpack").to_string(),
                        Ok(0) => t!("отменено или не принято", "cancelled or not accepted").to_string(),
                        Ok(1) => t!("скопировано", "copied").to_string(),
                        Ok(2) => t!("перемещено", "moved").to_string(),
                        Ok(n) => tf!("результат {n}", "result {n}"),
                        Err(e) => tf!("ошибка: {e}", "error: {e}"),
                    },
                    easyzip::human(streamed),
                    if used { t!(", через временную папку", ", via a temporary folder") } else { "" }
                ));
                if left_out > 0 {
                    journal::info(tf!(
                        "Не переданы файлы со слишком длинными именами: {left_out}",
                        "Files with too long names were not transferred: {left_out}"
                    ));
                }
                if let Some(s) = self.panes[pane].session.as_mut() {
                    s.job = job;
                }
                self.after_archive_drag(&dest, used, *r.as_ref().unwrap_or(&0));
                if let Some(e) = error {
                    self.toast(RED, tf!("Не удалось извлечь: {e}", "Could not extract: {e}"), None);
                } else if left_out > 0 {
                    self.toast(
                        AMBER,
                        tf!(
                            "Не скопировано из-за длинных имён: {left_out}. Возьмите эти файлы через «Извлечь в…»",
                            "Not copied because of long names: {left_out}. Use “Extract to…” for these files"
                        ),
                        None,
                    );
                } else if r == Ok(0) && streamed > 0 {
                    self.toast(
                        AMBER,
                        tf!(
                            "Копирование прервано, передано только {}",
                            "Copying was interrupted, only {} transferred",
                            easyzip::human(streamed)
                        ),
                        None,
                    );
                }
                own = folder.map(|dir| (sel.clone(), dir));
                locked = landing.map(|l| (sel, l));
                r.map(|_| ())
            }
            Location::Computer => return,
        };
        if let Err(e) = result {
            self.toast(RED, tf!("Перетаскивание: {e}", "Drag: {e}"), None);
        }
        // «Бросок» в соседнюю панель приёмник только записал — выполняем его здесь.
        self.handle_drops(ctx);
        if let Some((sel, landing)) = locked {
            self.drop_locked(sel, landing);
        }
        if let Some((sel, dir)) = own {
            self.drop_own(sel, dir, ctx);
        }
        // Кнопку мыши отпустили внутри цикла перетаскивания Windows — egui об этом не узнал.
        ctx.input_mut(|i| i.pointer = Default::default());
        ctx.request_repaint();
    }

    /// Пароль для перетаскивания из архива активной панели: известен ли он и нужен ли — есть ли
    /// зашифрованные файлы среди перетаскиваемого, в том числе внутри папок.
    fn drag_password(&self) -> dnd::DragPassword {
        let p = self.p();
        let rows = p.selection();
        let needed = if rows.is_empty() { p.rows.iter().any(|r| r.encrypted) } else { rows.iter().any(|r| r.encrypted) };
        dnd::DragPassword { known: p.session.as_ref().and_then(|s| s.password.clone()), needed }
    }

    /// Файлы из архива бросили в папку Проводника — распаковать их туда самим.
    fn drop_own(&mut self, sel: Selection, dir: PathBuf, ctx: &egui::Context) {
        let asked = self.exists.len();
        self.extract_to(sel, dir, ctx);
        if self.exists.len() > asked {
            // Вопрос о замене файлов не должен остаться под окном Проводника.
            self.front_until = Some(Instant::now() + Duration::from_millis(1500));
        }
    }

    /// Файлы под паролем бросили в другую программу. Она уже отпущена и ничего не ждёт: спросить
    /// пароль в своём окне и распаковать туда, куда бросили.
    fn drop_locked(&mut self, sel: Selection, landing: Landing) {
        let place = landing.place();
        journal::info(match &place {
            Place::Folder(dir) => {
                tf!("Файлы бросили в {} — спрашиваю пароль", "The files were dropped into {}, asking for the password", dir.display())
            }
            Place::Unclear(_) => t!(
                "Файлы бросили в Проводник (папка не определена) — спрашиваю пароль",
                "The files were dropped into Explorer (folder unknown), asking for the password"
            )
            .into(),
            Place::Program => t!(
                "Файлы бросили в другую программу — спрашиваю пароль",
                "The files were dropped into another program, asking for the password"
            )
            .into(),
        });
        self.front_until = Some(Instant::now() + Duration::from_millis(1500));
        self.ask_drop_password(sel, place, None);
    }

    fn ask_drop_password(&mut self, sel: Selection, place: Place, error: Option<String>) {
        let wrong = error.is_some();
        // У 7z и старых RAR неверный пароль не отличить от повреждения.
        let reason = error.filter(|e| e != dnd::wrong_password());
        let note = match &place {
            _ if reason.is_some() => t!("Или файл в архиве повреждён", "Or the file in the archive is damaged").into(),
            Place::Folder(dir) => tf!("Распаковать в «{}»", "Unpack to “{}”", folder_name(dir)),
            Place::Unclear(_) => t!("Папку выберете после пароля", "You will choose the folder after the password").into(),
            Place::Program => t!("После пароля перетащите файлы ещё раз", "After the password, drag the files again").into(),
        };
        let details = match &place {
            _ if reason.is_some() => reason.unwrap(),
            Place::Folder(dir) => dir.display().to_string(),
            _ => note.clone(),
        };
        self.password = Some(PasswordPrompt {
            tab: self.tab_id(),
            pane: self.active,
            title: t!("Пароль для извлечения", "Password for extraction").into(),
            wrong,
            note: Some((note, details)),
            text: String::new(),
            retry: Retry::Drop { sel, place },
        });
    }

    /// Проверить пароль на одном файле из выбранного (обычно самом маленьком) — до того, как в папке
    /// назначения что-то появится.
    fn check_drop_password(&mut self, sel: Selection, place: Place, password: String, ctx: &egui::Context) {
        let pane = self.active;
        let tab = self.tab_id();
        let Some(session) = self.pm().session.as_mut() else { return };
        let inside = |inner: &str| {
            sel.paths.iter().any(|s| inner == s || inner.strip_prefix(s.as_str()).is_some_and(|rest| rest.starts_with('/')))
        };
        let encrypted = || session.tree.dirs.values().flatten().filter(|r| r.kind == Kind::ArcFile && r.encrypted);
        let size = |r: &&Row| r.size.unwrap_or(u64::MAX);
        let smallest = encrypted().filter(|r| inside(&r.inner)).min_by_key(size).or_else(|| encrypted().min_by_key(size));
        let smallest = smallest.map(|r| (r.inner.clone(), r.size.unwrap_or(0)));
        // В «сплошном» архиве маленький файл может лежать в самом конце — берём первый по порядку.
        let first = session.job.as_ref().filter(|j| j.analysis().solid).and_then(|j| {
            let item = j.stream_plan(&sel).into_iter().find(|i| !i.is_dir && i.size > 0)?;
            Some((if sel.base.is_empty() { item.rel } else { format!("{}/{}", sel.base, item.rel) }, item.size))
        });
        let check = first.or(smallest);
        let Some(mut job) = session.job.take() else { return };
        let task_ctx = Ctx::new();
        let (tx, rx) = channel();
        let (c, repaint) = (task_ctx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = match check {
                Some((inner, size)) => dnd::verify_password(job.as_mut(), &inner, size, &password, &c),
                None => Ok(()),
            };
            let _ = tx.send(TaskResult::Checked { job, sel, place, password, result });
            repaint.request_repaint();
        });
        self.tasks.push(Task {
            tab,
            pane,
            title: t!("Проверяю пароль", "Checking the password").into(),
            ctx: task_ctx,
            rx,
            started: Instant::now(),
            cancellable: false,
            opening: false,
        });
    }

    /// Пароль подошёл — закончить то, что начал «бросок».
    fn finish_drop(&mut self, sel: Selection, place: Place, ctx: &egui::Context) {
        let dest = match place {
            Place::Folder(dir) => dir,
            Place::Unclear(near) => {
                let Some(dir) = pick_folder(near.as_deref()) else { return };
                dir
            }
            Place::Program => {
                let text = t!("Пароль принят — перетащите файлы ещё раз", "Password accepted: drag the files again");
                return self.toast(GOOD, text, None);
            }
        };
        self.extract_to(sel, dest, ctx);
    }

    /// После «броска» вперёд выходит окно получателя — вернуть своё, чтобы пароль было видно.
    fn keep_in_front(&mut self, ctx: &egui::Context) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx, GetForegroundWindow, HWND_NOTOPMOST, HWND_TOPMOST,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
        };
        let Some(until) = self.front_until else { return };
        let hwnd = self.hwnd as windows_sys::Win32::Foundation::HWND;
        let done = self.password.is_none() || Instant::now() > until;
        unsafe {
            if self.password.is_some() && GetForegroundWindow() != hwnd {
                SetForegroundWindow(hwnd);
                if GetForegroundWindow() != hwnd {
                    // Windows не всегда даёт сделать окно активным, но поднять его над другими можно.
                    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                    SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
                    SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                    if done {
                        let info = FLASHWINFO {
                            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                            hwnd,
                            dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
                            uCount: 3,
                            dwTimeout: 0,
                        };
                        FlashWindowEx(&info);
                    }
                }
            }
        }
        if done {
            self.front_until = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// После перетаскивания из архива: если файлы извлекались во временную папку для другой
    /// программы — держать их, пока она с ними работает; если не пригодились — удалить сразу.
    fn after_archive_drag(&mut self, dest: &Path, used: bool, effect: u32) {
        if used && effect != 0 {
            self.temps.set(dest, temps::Hold::Given);
        } else {
            self.temps.release(dest);
        }
    }

    /// Открыть журнал работы (программой Windows для .log — обычно Блокнотом).
    fn open_journal(&mut self) {
        match easyzip::journal::path() {
            Some(p) if p.exists() => {
                if let Err(e) = shell::open(&p) {
                    self.toast(RED, tf!("Не удалось открыть журнал {}: {e}", "Could not open the log {}: {e}", p.display()), None);
                }
            }
            Some(p) => self.toast(AMBER, tf!("Журнал пока пуст ({})", "The log is still empty ({})", p.display()), None),
            None => self.toast(AMBER, t!("Не удалось определить папку журнала", "Could not determine the log folder"), None),
        }
    }

    /// Открыть файл программой Windows. Возвращает процесс, если Windows его сообщила.
    fn launch(&mut self, f: &Path) -> Result<Option<temps::Process>, String> {
        #[cfg(debug_assertions)]
        if std::env::var_os("EASYZIP_TEST_NO_LAUNCH").is_some() {
            // Проверки не запускают программы на рабочем столе — только сообщают, что открыли бы.
            eprintln!("launch: {}", f.display());
            return Ok(None);
        }
        journal::info(tf!("Открываю программой Windows: {}", "Opening with the Windows program: {}", f.display()));
        shell::open_tracked(f).map(temps::Process::from_handle)
    }

    /// Сообщить приёмнику «бросков», где сейчас панели и что в них открыто.
    fn sync_drop_shared(&mut self, ctx: &egui::Context) {
        let mut s = self.drop_shared.lock().unwrap();
        s.hwnd = self.hwnd;
        s.ppp = ctx.pixels_per_point();
        s.dual = self.dual;
        s.pane_rects = [self.panes[0].rect, self.panes[1].rect];
        s.pane_folder = [self.panes[0].folder().is_some(), self.panes[1].folder().is_some()];
        s.pane_archive = [0, 1].map(|i| matches!(self.panes[i].loc, Location::Archive { .. }));
        if s.repaint.is_none() {
            s.repaint = Some(ctx.clone());
        }
    }

    /// Заменить приёмник «бросков» winit на свой (один раз, когда известно окно).
    fn ensure_drop_target(&mut self, ctx: &egui::Context) {
        if self.drop_registered || self.hwnd == 0 {
            return;
        }
        self.drop_registered = true;
        self.sync_drop_shared(ctx);
        match dnd::register_drop_target(self.hwnd, self.drop_shared.clone()) {
            Ok(t) => self.drop_target = Some(t),
            Err(e) => eprintln!("{}", tf!("приёмник перетаскивания: {e}", "drop target: {e}")),
        }
    }

    /// Выполнить «броски», пойманные приёмником.
    fn handle_drops(&mut self, ctx: &egui::Context) {
        let events = std::mem::take(&mut self.drop_shared.lock().unwrap().events);
        for e in events {
            match e {
                dnd::DropEvent::External { paths, pane } => {
                    self.active = pane;
                    self.drop_external(paths, ctx);
                }
                dnd::DropEvent::Internal { source, target, copy } => self.drop_between(source, target, copy, ctx),
            }
        }
    }

    /// Перетаскивание из панели в соседнюю: перемещение (с Ctrl — копирование);
    /// из архива — извлечение прямо в папку соседней панели, в архив — добавление.
    fn drop_between(&mut self, source: usize, target: usize, copy: bool, ctx: &egui::Context) {
        if source == target || !self.dual {
            return;
        }
        if let (Location::Folder(_), Location::Archive { .. }) = (&self.panes[source].loc, &self.panes[target].loc) {
            let paths = self.panes[source].selected_paths();
            self.active = target;
            return self.add_here(paths, ctx);
        }
        let Some(dest) = self.panes[target].folder() else {
            self.toast(AMBER, t!("Сюда бросать нельзя: откройте папку", "You cannot drop here: open a folder"), None);
            return;
        };
        match self.panes[source].loc.clone() {
            Location::Folder(src) => {
                let paths = self.panes[source].selected_paths();
                if paths.is_empty() {
                    return;
                }
                if src == dest {
                    self.toast(AMBER, t!("Обе панели показывают одну и ту же папку", "Both panes show the same folder"), None);
                    return;
                }
                self.active = target;
                let title = tf!(
                    "{} в {}",
                    "{} to {}",
                    if copy { t!("Копирование", "Copying") } else { t!("Перемещение", "Moving") },
                    dest.display()
                );
                let select = paths.first().map(|f| file_name(f));
                self.file_op(title, select, ctx, move || shell::copy_or_move(&paths, &dest, !copy));
            }
            Location::Archive { .. } => {
                let Some(sel) = self.panes[source].archive_selection() else { return };
                self.in_pane(source, |app| app.extract_to(sel, dest, ctx));
            }
            Location::Computer => {}
        }
    }

    /// Запасной путь, если свой приёмник не встал: «бросок» через winit — открыть брошенное.
    fn on_drop(&mut self, files: Vec<PathBuf>, ctx: &egui::Context) {
        self.active = self.pane_under_cursor(ctx).unwrap_or(self.active);
        self.drop_external(files, ctx);
    }

    fn pane_under_cursor(&self, ctx: &egui::Context) -> Option<usize> {
        let (x, y) = shell::cursor_client_pos(self.hwnd)?;
        let ppp = ctx.pixels_per_point();
        let pos = egui::pos2(x as f32 / ppp, y as f32 / ppp);
        (0..if self.dual { 2 } else { 1 }).find(|&i| self.panes[i].rect.contains(pos))
    }
}
