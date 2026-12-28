//! Обновление программы с GitHub.
//!
//! При запуске и потом раз в несколько часов в фоне узнаём номер последнего выпуска. Если он новее, в полосе вкладок появляется
//! кнопка «Обновить до …» — и всё: никаких окон, которые надо закрывать, а не нажимать её можно
//! сколько угодно. По щелчку установщик скачивается, сверяется по SHA-256 и ставится без окон,
//! после чего программа открывается с теми же вкладками. Во время распаковки обновление ждёт.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use easyzip::journal;
use easyzip::util::compare_versions;
use eframe::egui::{self, Align2, FontId, Rect, Sense, Stroke, StrokeKind, pos2};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::model::Location;
use super::theme::{ic, paint_icon, pal};
use super::{AMBER, App, GOOD, http, settings};

/// С этим параметром установщик открывает программу после обновления.
pub const AFTER_UPDATE: &str = "--after-update";

const REPO: &str = "StreetYo/EasyZip";
/// Как часто узнавать о новых версиях, пока окно открыто, и когда попробовать снова, если не вышло.
const EVERY: Duration = Duration::from_secs(3 * 3600);
const RETRY: Duration = Duration::from_secs(15 * 60);
/// Проверка при запуске — не сразу: открытию архива она мешать не должна.
const FIRST: Duration = Duration::from_secs(5);
/// Если только что проверяло другое окно, подождать: архивы открывают и по десять подряд, а GitHub
/// отвечает на 60 запросов в час.
const PAUSE: Duration = Duration::from_secs(2 * 60);
/// Больше установщик быть не может — значит, скачивается что-то не то.
const MAX_SIZE: u64 = 300 << 20;

#[derive(Clone, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    size: u64,
    sha256: String,
}

pub enum Phase {
    Idle,
    Available(Release),
    Downloading(Release),
    /// Скачано и проверено; ставится, как только программа освободится.
    Ready(Release, PathBuf),
    /// Установщик запущен, окно закрывается.
    Installing,
}

enum Msg {
    Checked(Result<Option<Release>, String>, bool),
    Downloaded(Result<PathBuf, String>),
}

/// Что сообщить человеку в строке состояния.
pub enum Note {
    Found(String),
    Latest,
    Failed(String),
}

pub struct Updater {
    pub phase: Phase,
    /// Эту копию поставил установщик — её он и обновит. Для остальных открывается страница загрузки.
    pub installed: bool,
    checking: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    /// Открыты ли другие окна программы — и когда это узнали.
    others: Option<(Instant, bool)>,
    /// Где нарисована кнопка.
    pub button: Rect,
}

/// Через сколько проверить обновление после запуска, если в прошлый раз проверяли в `checked`.
fn first_check(checked: u64, now: u64) -> Duration {
    // Часы могли перевести назад — «проверено в будущем» ничего не значит.
    let since = Duration::from_secs(now.checked_sub(checked).unwrap_or(u64::MAX));
    PAUSE.saturating_sub(since).max(FIRST)
}

/// Подождать `delay` по часам на стене: пока компьютер спит, время для `sleep` не идёт.
fn wait(delay: Duration) {
    let (began, wall) = (Instant::now(), SystemTime::now());
    let gone = || began.elapsed().max(wall.elapsed().unwrap_or_default());
    while let Some(rest) = delay.checked_sub(gone()).filter(|r| !r.is_zero()) {
        std::thread::sleep(rest.min(Duration::from_secs(60)));
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Строка из сведений об установке (их пишет установщик).
fn setup_value(name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let sandbox = cfg!(debug_assertions) && std::env::var_os("EASYZIP_SETUP_TEST_ROOT").is_some();
    let key = if sandbox { r"Software\EasyZipSetupTest\Software\EasyZip\Setup" } else { r"Software\EasyZip\Setup" };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut buf = [0u16; 1024];
    let mut len = size_of_val(&buf) as u32;
    let r = unsafe {
        let out = buf.as_mut_ptr().cast();
        RegGetValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), out, &mut len)
    };
    (r == 0).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

/// Версия программы (в песочнице проверок — та, что «установлена»).
pub fn version() -> String {
    if cfg!(debug_assertions) && std::env::var_os("EASYZIP_SETUP_TEST_ROOT").is_some() {
        if let Some(v) = setup_value("Version") {
            return v;
        }
    }
    env!("CARGO_PKG_VERSION").into()
}

fn is_installed() -> bool {
    let norm = |p: &Path| std::fs::canonicalize(p).ok();
    let here = std::env::current_exe().ok().and_then(|e| norm(e.parent()?));
    here.is_some() && here == setup_value("Dir").and_then(|d| norm(Path::new(&d)))
}

/// Адрес сведений о последнем выпуске. `None` — отладочной сборке без проверочного сервера
/// в сеть ходить незачем.
fn feed() -> Option<String> {
    if cfg!(debug_assertions) {
        return std::env::var("EASYZIP_TEST_UPDATE_URL").ok();
    }
    Some(format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

pub fn page() -> String {
    format!("https://github.com/{REPO}/releases/latest")
}

fn parse(body: &[u8]) -> Result<Option<Release>, String> {
    let bad = || t!("непонятный ответ сервера", "unexpected server response").to_string();
    let v: Value = serde_json::from_slice(body).map_err(|_| bad())?;
    let version = v["tag_name"].as_str().ok_or_else(bad)?.trim_start_matches('v').to_string();
    // Номер попадёт в имя файла: только цифры и точки.
    if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(bad());
    }
    if compare_versions(&version, &self::version()).is_le() {
        return Ok(None);
    }
    let name = format!("EasyZip-Setup-{version}.exe");
    let asset = v["assets"].as_array().and_then(|a| a.iter().find(|a| a["name"] == name.as_str())).ok_or_else(bad)?;
    let release = Release {
        version,
        url: asset["browser_download_url"].as_str().ok_or_else(bad)?.into(),
        size: asset["size"].as_u64().filter(|s| (1..=MAX_SIZE).contains(s)).ok_or_else(bad)?,
        sha256: asset["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|d| d.len() == 64)
            .ok_or_else(bad)?
            .to_lowercase(),
    };
    if trusted(&release.url) { Ok(Some(release)) } else { Err(bad()) }
}

/// Установщик берём только из выпусков своего репозитория.
fn trusted(url: &str) -> bool {
    url.starts_with(&format!("https://github.com/{REPO}/releases/download/"))
        || cfg!(debug_assertions) && std::env::var_os("EASYZIP_TEST_UPDATE_URL").is_some() && url.starts_with("http://127.0.0.1")
}

fn check() -> Result<Option<Release>, String> {
    let Some(url) = feed() else { return Ok(None) };
    let mut body = Vec::new();
    let status = http::get(&url, &AtomicBool::new(false), |part| {
        body.extend_from_slice(part);
        if body.len() > 4 << 20 {
            Err(t!("слишком длинный ответ", "the response is too long").into())
        } else {
            Ok(())
        }
    })?;
    match status {
        200 => parse(&body),
        // Выпусков ещё нет.
        404 => Ok(None),
        n => Err(tf!("сервер ответил кодом {n}", "the server responded with code {n}")),
    }
}

/// Папка для скачанного установщика — рядом с настройками.
fn folder() -> Option<PathBuf> {
    journal::settings_path()?.parent().map(|p| p.join("update"))
}

fn hash(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf).ok()? {
            0 => return Some(hex(&h.finalize())),
            n => h.update(&buf[..n]),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn download(r: &Release, done: &AtomicU64, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let dir = folder().ok_or_else(|| t!("нет папки для загрузки", "no folder to download to").to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("EasyZip-Setup-{}.exe", r.version));
    if hash(&file).as_ref() == Some(&r.sha256) {
        return Ok(file);
    }
    // У каждого окна свой недокачанный файл: два обновления сразу друг другу не мешают.
    let part = dir.join(format!("{}.part", std::process::id()));
    let result = (|| {
        let mut out = std::fs::File::create(&part).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let mut got = 0u64;
        let status = http::get(&r.url, cancel, |data| {
            got += data.len() as u64;
            if got > r.size {
                return Err(t!("файл больше, чем обещано", "the file is larger than expected").into());
            }
            h.update(data);
            done.store(got, Ordering::Relaxed);
            out.write_all(data).map_err(|e| e.to_string())
        })?;
        if status != 200 {
            return Err(tf!("сервер ответил кодом {status}", "the server responded with code {status}"));
        }
        if got != r.size || hex(&h.finalize()) != r.sha256 {
            return Err(t!("скачанный файл повреждён", "the downloaded file is damaged").into());
        }
        out.sync_all().map_err(|e| e.to_string())?;
        drop(out);
        std::fs::rename(&part, &file).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|()| file)
}

impl Updater {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let mut u = Updater {
            phase: Phase::Idle,
            installed: is_installed(),
            checking: false,
            tx,
            rx,
            done: Arc::default(),
            cancel: Arc::default(),
            others: None,
            button: Rect::NOTHING,
        };
        // О найденной раньше версии помним: в сеть для этого идти не надо.
        let known = settings::get("update");
        if let (Some(version), Some(url), Some(size), Some(sha256)) =
            (known["version"].as_str(), known["url"].as_str(), known["size"].as_u64(), known["sha256"].as_str())
        {
            if compare_versions(version, &self::version()).is_gt() && trusted(url) {
                u.phase = Phase::Available(Release { version: version.into(), url: url.into(), size, sha256: sha256.into() });
            }
        }
        if let Phase::Idle = u.phase {
            clean_up();
        }
        let first = first_check(known["checked"].as_u64().unwrap_or(0), unix_now());
        // В проверках ждать незачем.
        u.schedule(if cfg!(debug_assertions) { Duration::from_millis(300) } else { first }, ctx);
        u
    }

    fn schedule(&self, delay: Duration, ctx: &egui::Context) {
        if feed().is_none() {
            return;
        }
        self.spawn_check(delay, false, ctx);
    }

    fn spawn_check(&self, delay: Duration, manual: bool, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            wait(delay);
            if tx.send(Msg::Checked(check(), manual)).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// Проверить сейчас (из меню).
    pub fn check_now(&mut self, ctx: &egui::Context) {
        if !self.checking {
            self.checking = true;
            self.spawn_check(Duration::ZERO, true, ctx);
        }
    }

    pub fn download(&mut self, ctx: &egui::Context) {
        let Phase::Available(r) = &self.phase else { return };
        let r = r.clone();
        journal::info(tf!("Обновление: скачиваю версию {}", "Update: downloading version {}", r.version));
        self.phase = Phase::Downloading(r.clone());
        self.done = Arc::default();
        self.cancel = Arc::default();
        let (tx, ctx, done, cancel) = (self.tx.clone(), ctx.clone(), self.done.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Downloaded(download(&r, &done, &cancel)));
            ctx.request_repaint();
        });
    }

    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Доля скачанного.
    pub fn fraction(&self) -> f32 {
        match &self.phase {
            Phase::Downloading(r) => self.done.load(Ordering::Relaxed) as f32 / r.size as f32,
            _ => 0.0,
        }
    }

    /// Забрать новости из фона. Скачалось — `phase` становится `Ready`.
    pub fn poll(&mut self, ctx: &egui::Context) -> Option<Note> {
        let mut note = None;
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Checked(r, manual) => {
                    if manual {
                        self.checking = false;
                    } else {
                        self.schedule_next(r.is_ok(), ctx);
                    }
                    match r {
                        Ok(found) => {
                            self.remember(found.as_ref());
                            if manual {
                                note = Some(found.as_ref().map_or(Note::Latest, |r| Note::Found(r.version.clone())));
                            }
                            // Идущую загрузку и готовый файл не трогаем.
                            if let Phase::Idle | Phase::Available(_) = self.phase {
                                self.phase = found.map_or(Phase::Idle, Phase::Available);
                            }
                        }
                        // Нет сети — не повод отвлекать: только в журнал.
                        Err(e) if !manual => {
                            journal::info(tf!("Обновления проверить не удалось: {e}", "Could not check for updates: {e}"))
                        }
                        Err(e) => {
                            note = Some(Note::Failed(tf!("Не удалось проверить обновления: {e}", "Could not check for updates: {e}")))
                        }
                    }
                }
                Msg::Downloaded(r) => {
                    let Phase::Downloading(release) = std::mem::replace(&mut self.phase, Phase::Idle) else { continue };
                    self.phase = match r {
                        Ok(file) => Phase::Ready(release, file),
                        Err(e) => {
                            if !self.cancel.load(Ordering::Relaxed) {
                                note = Some(Note::Failed(tf!(
                                    "Не удалось скачать обновление: {e}",
                                    "Could not download the update: {e}"
                                )));
                            }
                            Phase::Available(release)
                        }
                    };
                }
            }
        }
        if let Phase::Downloading(_) = self.phase {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        note
    }

    #[cfg(debug_assertions)]
    pub fn debug_state(&self) -> String {
        match &self.phase {
            Phase::Idle => "idle".into(),
            Phase::Available(r) => format!("available {} installed={}", r.version, self.installed),
            Phase::Downloading(r) => format!("downloading {} {:.2}", r.version, self.fraction()),
            Phase::Ready(r, _) => format!("ready {}", r.version),
            Phase::Installing => "installing".into(),
        }
    }

    fn schedule_next(&self, ok: bool, ctx: &egui::Context) {
        let mut delay = if ok { EVERY } else { RETRY };
        if cfg!(debug_assertions) {
            // Проверочному серверу хватает одного запроса, если не просили иначе.
            let Some(ms) = std::env::var("EASYZIP_TEST_UPDATE_EVERY").ok().and_then(|v| v.parse().ok()) else { return };
            delay = Duration::from_millis(ms);
        }
        self.schedule(delay, ctx);
    }

    fn remember(&self, found: Option<&Release>) {
        let mut v = json!({ "checked": unix_now() });
        if let Some(r) = found {
            v = json!({ "checked": unix_now(), "version": r.version, "url": r.url, "size": r.size, "sha256": r.sha256 });
        }
        settings::set("update", v);
    }
}

impl App {
    /// Новости обновления — в строку состояния; скачанное — установить, как только можно.
    pub(super) fn poll_update(&mut self, ctx: &egui::Context) {
        match self.updater.poll(ctx) {
            Some(Note::Found(v)) => self.toast(
                GOOD,
                tf!(
                    "Вышла версия {v}: кнопка обновления — вверху справа",
                    "Version {v} is out: the update button is at the top right"
                ),
                None,
            ),
            Some(Note::Latest) => {
                self.toast(GOOD, tf!("Установлена последняя версия: {}", "You have the latest version: {}", version()), None)
            }
            Some(Note::Failed(e)) => self.toast(AMBER, e, None),
            None => {}
        }
        if let Phase::Ready(..) = self.updater.phase {
            if self.update_blocked().is_none() {
                self.install_update(ctx);
            } else {
                ctx.request_repaint_after(Duration::from_secs(1));
            }
        }
    }

    /// Почему поставить скачанное обновление пока нельзя.
    fn update_blocked(&mut self) -> Option<&'static str> {
        if !self.tasks.is_empty() || self.dialog.as_ref().is_some_and(|d| d.running()) {
            return Some(t!("закончится текущая операция", "the current operation finishes"));
        }
        let asking = self.dialog.is_some()
            || self.password.is_some()
            || self.confirm_delete.is_some()
            || self.pack.is_some()
            || !self.exists.is_empty();
        if asking || self.panes.iter().any(|p| p.rename.is_some()) {
            return Some(t!("вы закончите начатое в этом окне", "you finish what is open in this window"));
        }
        if self.temps.opened() {
            return Some(t!("вы закроете файлы, открытые из архивов", "you close the files opened from archives"));
        }
        let others = match self.updater.others {
            Some((at, others)) if at.elapsed() < Duration::from_secs(1) => others,
            _ => {
                let others = others_running();
                self.updater.others = Some((Instant::now(), others));
                others
            }
        };
        others.then_some(t!("вы закроете другие окна EasyZip", "you close the other EasyZip windows"))
    }

    fn install_update(&mut self, ctx: &egui::Context) {
        let Phase::Ready(release, file) = std::mem::replace(&mut self.updater.phase, Phase::Installing) else { return };
        settings::set("reopen", self.session(ctx));
        match run_installer(&file) {
            Ok(()) => {
                journal::info(tf!("Обновление: ставлю версию {}", "Update: installing version {}", release.version));
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                settings::set("reopen", Value::Null);
                self.updater.phase = Phase::Available(release);
                self.toast(AMBER, tf!("Не удалось запустить обновление: {e}", "Could not start the update: {e}"), None);
            }
        }
    }

    /// Открытые вкладки — чтобы вернуть их после обновления. Пароли не сохраняются: вместо
    /// архива с паролем и вложенного архива откроется папка.
    fn session(&self, ctx: &egui::Context) -> Value {
        let place = |p: &super::Pane| match &p.loc {
            Location::Computer => Value::Null,
            Location::Folder(d) => json!(d.to_string_lossy()),
            Location::Archive { file, .. } if self.temps.contains(file) => Value::Null,
            Location::Archive { file, .. } => {
                let secret = p.session.as_ref().is_none_or(|s| s.password.is_some());
                let shown = if secret { file.parent().unwrap_or(file) } else { file };
                json!(shown.to_string_lossy())
            }
        };
        let tabs: Vec<Value> = (self.tabs.iter())
            .map(|t| {
                let (panes, active, dual) = match &t.parked {
                    Some(s) => (&s.panes, s.active, s.dual),
                    None => (&self.panes, self.active, self.dual),
                };
                json!({ "panes": panes.iter().map(place).collect::<Vec<_>>(), "active": active, "dual": dual })
            })
            .collect();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        json!({ "tabs": tabs, "tab": self.tab, "hidden": self.show_hidden, "maximized": maximized })
    }

    /// Программу открыл установщик: вернуть вкладки и сказать, чем кончилось обновление.
    pub(super) fn after_update(&mut self, ctx: &egui::Context) {
        let saved = settings::get("reopen");
        settings::set("reopen", Value::Null);
        self.show_hidden = saved["hidden"].as_bool().unwrap_or(false);
        for (i, t) in saved["tabs"].as_array().into_iter().flatten().enumerate() {
            if i > 0 {
                self.new_tab(Location::Computer, false, ctx);
            }
            self.dual = t["dual"].as_bool().unwrap_or(false);
            for k in 0..if self.dual { 2 } else { 1 } {
                let path = t["panes"][k].as_str().map(PathBuf::from);
                self.in_pane(k, |app| {
                    app.open_path(path, ctx);
                    app.pm().back.retain(|l| *l != Location::Computer);
                });
            }
            self.active = if self.dual { t["active"].as_u64().unwrap_or(0).min(1) as usize } else { 0 };
        }
        self.show_tab(saved["tab"].as_u64().unwrap_or(0) as usize, ctx);
        if saved["maximized"] == true {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
        match &self.updater.phase {
            Phase::Available(r) => {
                let v = r.version.clone();
                let text = tf!(
                    "Обновить до версии {v} не получилось — работает прежняя. Причина в журнале",
                    "Could not update to version {v}, the previous one is running. The log has the reason"
                );
                self.toast(AMBER, text, None);
            }
            _ => self.toast(GOOD, tf!("EasyZip обновлён до версии {}", "EasyZip updated to version {}", version()), None),
        }
    }

    // -------------------------------------------------------------------------------- кнопка

    /// Надпись на кнопке обновления; `None` — кнопки нет.
    fn update_label(&self) -> Option<String> {
        Some(match &self.updater.phase {
            Phase::Idle => return None,
            Phase::Available(r) if self.updater.installed => tf!("Обновить до {}", "Update to {}", r.version),
            Phase::Available(r) => tf!("Скачать {}", "Download {}", r.version),
            Phase::Downloading(_) => {
                tf!("Скачивание {:.0} %", "Downloading {:.0}%", (self.updater.fraction() * 100.0).floor())
            }
            Phase::Ready(..) => t!("Обновление ждёт", "Update is waiting").into(),
            Phase::Installing => t!("Обновление…", "Updating…").into(),
        })
    }

    /// Сколько места в полосе вкладок занимает кнопка вместе с отступом (0 — её нет).
    pub(super) fn update_button_width(&self, ui: &egui::Ui) -> f32 {
        let Some(mut text) = self.update_label() else { return 0.0 };
        if let Phase::Downloading(_) = self.updater.phase {
            // Ширина не должна дёргаться вместе с процентами.
            text = t!("Скачивание 100 %", "Downloading 100%").into();
        }
        let g = ui.painter().layout_no_wrap(text, FontId::proportional(12.0), egui::Color32::WHITE);
        g.size().x + 40.0 + 10.0
    }

    pub(super) fn ui_update_button(&mut self, ui: &mut egui::Ui, rect: Rect, ctx: &egui::Context) {
        let Some(label) = self.update_label() else { return };
        self.updater.button = rect;
        let p = pal(ui);
        let resp = ui.interact(rect, ui.scope_id().with("update"), Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, &label));
        let strength = if resp.is_pointer_button_down_on() {
            0.30
        } else if resp.hovered() {
            0.24
        } else {
            0.14
        };
        let line = Stroke::new(1.0, p.accent.gamma_multiply(0.35));
        ui.painter().rect(rect, 13.0, p.accent.gamma_multiply(strength), line, StrokeKind::Inside);
        if let Phase::Downloading(_) = self.updater.phase {
            let mut done = rect;
            done.set_width(rect.width() * self.updater.fraction().clamp(0.0, 1.0));
            ui.painter().with_clip_rect(done).rect_filled(rect, 13.0, p.accent.gamma_multiply(0.30));
        }
        paint_icon(ui.painter(), pos2(rect.left() + 17.0, rect.center().y), ic::DOWNLOAD, 12.0, p.accent);
        let at = pos2(rect.left() + 29.0, rect.center().y);
        ui.painter().text(at, Align2::LEFT_CENTER, &label, FontId::proportional(12.0), p.accent);
        let tip = match &self.updater.phase {
            Phase::Available(r) if self.updater.installed => tf!(
                "Скачать и установить версию {} ({}).\nПрограмма закроется и откроется снова с теми же вкладками.",
                "Download and install version {} ({}).\nThe program will close and open again with the same tabs.",
                r.version,
                easyzip::human(r.size)
            ),
            Phase::Available(_) => t!(
                "Эта копия запущена без установки — откроется страница загрузки",
                "This copy runs without installation: the download page will open"
            )
            .into(),
            Phase::Downloading(_) => t!("Нажмите, чтобы остановить загрузку", "Click to stop the download").into(),
            Phase::Ready(..) => tf!(
                "Обновление установится, когда {}.\nНажмите, чтобы отложить его.",
                "The update will be installed when {}.\nClick to postpone it.",
                self.update_blocked().unwrap_or_default()
            ),
            _ => String::new(),
        };
        let resp = if tip.is_empty() { resp } else { resp.on_hover_text(tip) };
        if !resp.clicked() {
            return;
        }
        match std::mem::replace(&mut self.updater.phase, Phase::Idle) {
            Phase::Ready(r, _) => self.updater.phase = Phase::Available(r),
            Phase::Available(r) if !self.updater.installed => {
                self.updater.phase = Phase::Available(r);
                if let Err(e) = self.launch(Path::new(&page())) {
                    self.toast(AMBER, e, None);
                }
            }
            other => {
                self.updater.phase = other;
                match self.updater.phase {
                    Phase::Available(_) => self.updater.download(ctx),
                    Phase::Downloading(_) => self.updater.cancel(),
                    _ => {}
                }
            }
        }
    }
}

/// Запустить скачанный установщик: он дождётся закрытия программы, обновит её и откроет снова.
pub fn run_installer(file: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(file);
    cmd.args(["/S", "--after-exit", &std::process::id().to_string(), "--start"]).creation_flags(CREATE_NO_WINDOW);
    if let Some(dir) = file.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Работают ли другие программы из папки EasyZip: ещё одно окно или `easyzip-cli`.
/// Пока они открыты, заменить файлы нельзя.
pub fn others_running() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_string_lossy().to_lowercase())) else {
        return false;
    };
    let me = std::process::id();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let (mut found, mut more) = (false, Process32FirstW(snap, &mut e));
        while more != 0 && !found {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if e.th32ProcessID != me && name.starts_with("easyzip") {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, e.th32ProcessID);
                if !h.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut n = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) != 0 {
                        let path = PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]).to_lowercase());
                        found = path.parent().is_some_and(|p| p.to_string_lossy() == dir);
                    }
                    CloseHandle(h);
                }
            }
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
        found
    }
}

/// Убрать скачанный установщик, когда он закончит работу.
pub fn clean_up() {
    let Some(dir) = folder().filter(|d| d.exists()) else { return };
    std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_secs(1));
            if std::fs::remove_dir_all(&dir).is_ok() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_at_every_start() {
        assert_eq!(first_check(0, 1_800_000_000), FIRST);
        assert_eq!(first_check(1_800_000_000 - 3600, 1_800_000_000), FIRST);
        // Другое окно спросило 20 секунд назад.
        assert_eq!(first_check(1_800_000_000 - 20, 1_800_000_000), Duration::from_secs(100));
        assert_eq!(first_check(1_800_000_000 - 118, 1_800_000_000), FIRST);
        // Часы перевели назад.
        assert_eq!(first_check(1_800_000_500, 1_800_000_000), FIRST);
    }

    #[test]
    fn waits_as_long_as_asked() {
        let t = Instant::now();
        wait(Duration::from_millis(120));
        assert!((110..600).contains(&t.elapsed().as_millis()));
        wait(Duration::ZERO);
    }
}
