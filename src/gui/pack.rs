//! Добавление в архив: кнопкой, «Вставить», F5 и «броском» — в открытый архив, окно «Добавить
//! в архив» — для файлов в обычной папке.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::Instant;

use easyzip::add::{AddOptions, AddReport, Existing, Level, add, can_create};
use easyzip::{Ctx, EzError, Job, Selection, error_kind, human, journal, util};
use eframe::egui::{self, Key, Layout, RichText, vec2};

use super::model::{Location, is_archive_name};
use super::tabs::all_panes;
use super::theme::{self, Btn, button};
use super::{AMBER, App, GOOD, PasswordPrompt, RED, Retry, Task, TaskResult, Then, file_name, folder_name, info_row, settings};

/// Что и куда добавить.
#[derive(Clone)]
pub struct AddRequest {
    pub archive: PathBuf,
    pub files: Vec<PathBuf>,
    pub opts: AddOptions,
}

/// Итог добавления вместе с тем, что понадобится дальше.
pub struct Added {
    req: AddRequest,
    /// Прочитанные архивы из панелей: если ничего не вышло, они ещё годны.
    held: Vec<Box<dyn Job>>,
    notes: Vec<String>,
    result: anyhow::Result<AddReport>,
}

/// Вопрос о файлах, которые уже есть в архиве или в папке назначения.
pub struct ExistsPrompt {
    pub tab: u64,
    pub pane: usize,
    pub names: Vec<String>,
    pub what: Clash,
}

/// Что продолжить после ответа.
pub enum Clash {
    Add(AddRequest),
    Extract { sel: Selection, dest: PathBuf },
}

/// Форматы в окне: расширение, название, чем хорош.
fn formats() -> [(&'static str, &'static str, &'static str); 6] {
    [
        ("zip", "ZIP", t!("откроется на любом компьютере", "opens on any computer")),
        ("7z", "7z", t!("обычно занимает меньше места", "usually takes less space")),
        ("tar.gz", "TAR.GZ", t!("привычный для Linux", "common on Linux")),
        ("tar.xz", "TAR.XZ", t!("для Linux, плотнее, но медленнее", "for Linux, smaller but slower")),
        ("tar.zst", "TAR.ZST", t!("для Linux, быстрый", "for Linux, fast")),
        ("tar", "TAR", t!("без сжатия", "no compression")),
    ]
}

pub struct PackDialog {
    pub pane: usize,
    files: Vec<PathBuf>,
    dir: PathBuf,
    pub name: String,
    pub format: usize,
    pub level: Level,
    pub password: String,
    show_password: bool,
    focused: bool,
}

impl PackDialog {
    fn new(pane: usize, files: Vec<PathBuf>, dir: PathBuf) -> Self {
        // Один файл — архив назовём как его, несколько — как папку, где они лежат.
        let name = match files.as_slice() {
            [one] if one.is_file() => one.file_stem().map(|s| s.to_string_lossy().into_owned()),
            [one] => Some(file_name(one)),
            _ => dir.file_name().map(|s| s.to_string_lossy().into_owned()),
        };
        let saved = settings::get("add_format");
        let format = formats().iter().position(|(ext, ..)| saved.as_str() == Some(ext)).unwrap_or(0);
        let level = settings::get("add_level").as_u64().and_then(|n| Level::ALL.get(n as usize).copied()).unwrap_or_default();
        PackDialog {
            pane,
            files,
            dir,
            name: name.filter(|n| !n.is_empty()).unwrap_or_else(|| t!("Архив", "Archive").into()),
            format,
            level,
            password: String::new(),
            show_password: false,
            focused: false,
        }
    }

    fn ext(&self) -> &'static str {
        formats()[self.format].0
    }

    pub fn target(&self) -> PathBuf {
        let name = self.name.trim();
        let ext = format!(".{}", self.ext());
        let full = if name.to_lowercase().ends_with(&ext) { name.to_string() } else { format!("{name}{ext}") };
        self.dir.join(full)
    }

    fn takes_password(&self) -> bool {
        can_create(&self.target()) == Some(true)
    }

    /// Почему создать пока нельзя.
    pub fn problem(&self) -> Option<&'static str> {
        let name = self.name.trim();
        if name.is_empty() {
            return Some(t!("Введите имя архива.", "Enter the archive name."));
        }
        if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            return Some(t!("Имя не может содержать \\ / : * ? \" < > |", "A name cannot contain \\ / : * ? \" < > |"));
        }
        if self.ext() == "zip" && !self.password.is_ascii() {
            return Some(t!(
                "Пароль ZIP — только латинские буквы, цифры и знаки. С другими буквами выберите 7z.",
                "A ZIP password may only have Latin letters, digits and symbols. Choose 7z for other letters."
            ));
        }
        None
    }

    fn request(self) -> AddRequest {
        settings::set("add_format", self.ext().into());
        settings::set("add_level", Level::ALL.iter().position(|l| *l == self.level).into());
        let password = (self.takes_password() && !self.password.is_empty()).then(|| self.password.clone());
        AddRequest {
            archive: self.target(),
            files: self.files,
            opts: AddOptions { password, level: self.level, ..Default::default() },
        }
    }
}

/// «3 файла, 1 папка».
fn count(r: &AddReport) -> String {
    let files = || util::plural(r.files, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files"));
    let dirs = || util::plural(r.dirs, t!("папка", "folder"), t!("папки", "folders"), t!("папок", "folders"));
    match (r.files, r.dirs) {
        (_, 0) => files(),
        (0, _) => dirs(),
        _ => format!("{}, {}", files(), dirs()),
    }
}

impl App {
    /// Почему в архив, открытый в панели, сейчас нельзя добавлять.
    pub(super) fn cannot_add(&self, pane: usize) -> Option<String> {
        let p = &self.panes[pane];
        let Location::Archive { file, .. } = &p.loc else { return Some(t!("Откройте архив", "Open an archive").into()) };
        if self.temps.contains(file) {
            return Some(
                t!(
                    "Этот архив лежит внутри другого. Извлеките его — тогда в него можно будет добавлять",
                    "This archive is inside another one. Extract it first, then you can add files to it"
                )
                .into(),
            );
        }
        match p.session.as_ref().filter(|s| s.file == *file) {
            None => Some(t!("Архив ещё открывается", "The archive is still being opened").into()),
            Some(s) => match &s.job {
                None => Some(busy().into()),
                Some(job) => {
                    job.analysis().add_blocked.as_ref().map(|why| tf!("Добавить файлы нельзя: {why}", "Cannot add files: {why}"))
                }
            },
        }
    }

    /// Добавить файлы с диска в архив, открытый в активной панели, — в папку, которая в ней видна.
    pub(super) fn add_here(&mut self, files: Vec<PathBuf>, ctx: &egui::Context) {
        if files.is_empty() {
            return;
        }
        if let Some(why) = self.cannot_add(self.active) {
            self.toast(AMBER, why, None);
            return;
        }
        let Location::Archive { file, inner } = self.p().loc.clone() else { return };
        let password = self.p().session.as_ref().and_then(|s| s.password.clone());
        self.start_add(AddRequest { archive: file, files, opts: AddOptions { into: inner, password, ..Default::default() } }, ctx);
    }

    /// Выбрать файлы (или папку) в окне Windows и добавить в открытый архив.
    pub(super) fn pick_and_add(&mut self, folder: bool, ctx: &egui::Context) {
        let Location::Archive { file, .. } = &self.p().loc else { return };
        let d = rfd::FileDialog::new().set_directory(file.parent().unwrap_or(Path::new("")));
        let files = if folder {
            d.set_title(t!("Какую папку добавить", "Choose a folder to add")).pick_folders()
        } else {
            d.set_title(t!("Какие файлы добавить", "Choose files to add")).pick_files()
        };
        self.add_here(files.unwrap_or_default(), ctx);
    }

    /// Окно «Добавить в архив» для выделенного в папке.
    pub(super) fn open_pack_dialog(&mut self) {
        let Some(dir) = self.p().folder() else { return };
        let files = self.p().selected_paths();
        if files.is_empty() {
            self.toast(AMBER, t!("Выделите файлы или папки", "Select files or folders"), None);
            return;
        }
        self.pack = Some(PackDialog::new(self.active, files, dir));
    }

    pub(super) fn start_add(&mut self, req: AddRequest, ctx: &egui::Context) {
        let same = |p: &Path| util::path_key(p) == util::path_key(&req.archive);
        let taken = self.adding.iter().any(|p| same(p))
            || self.dialog.as_ref().is_some_and(|d| same(&d.archive))
            || all_panes(&mut self.panes, &mut self.tabs)
                .any(|p| p.session.as_ref().is_some_and(|s| s.job.is_none() && same(&s.file)));
        if taken {
            self.toast(AMBER, busy(), None);
            return;
        }
        let held = all_panes(&mut self.panes, &mut self.tabs)
            .filter_map(|p| p.session.as_mut())
            .filter(|s| same(&s.file))
            .filter_map(|s| s.job.take())
            .collect();
        self.adding.push(req.archive.clone());
        let name = file_name(&req.archive);
        journal::info(tf!(
            "Добавляю в {}{}{}: {}",
            "Adding to {}{}{}: {}",
            req.archive.display(),
            if req.opts.into.is_empty() { String::new() } else { format!(" → {}", req.opts.into) },
            if req.opts.password.is_some() { t!(" (с паролем)", " (with a password)") } else { "" },
            req.files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
        let title = if req.archive.exists() {
            tf!("Добавляю в «{name}»", "Adding to “{name}”")
        } else {
            tf!("Создаю «{name}»", "Creating “{name}”")
        };
        let task_ctx = Ctx::new();
        let (tx, rx) = channel();
        let (c, repaint) = (task_ctx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = add(&req.archive, &req.files, &req.opts, &c);
            let notes = c.progress.take_log();
            let _ = tx.send(TaskResult::Added(Box::new(Added { req, held, notes, result })));
            repaint.request_repaint();
        });
        self.tasks.push(Task {
            tab: self.tab_id(),
            pane: self.active,
            title,
            ctx: task_ctx,
            rx,
            started: Instant::now(),
            cancellable: true,
            opening: false,
        });
    }

    pub(super) fn on_added(&mut self, done: Added, ctx: &egui::Context) {
        let Added { req, mut held, notes, result } = done;
        self.adding.retain(|p| *p != req.archive);
        for n in &notes {
            journal::warn(n);
        }
        let name = file_name(&req.archive);
        let report = match result {
            Ok(r) => r,
            Err(e) => {
                // Архив остался прежним — и то, что о нём прочитано, тоже верно.
                for s in all_panes(&mut self.panes, &mut self.tabs).filter_map(|p| p.session.as_mut()) {
                    if s.job.is_none() && s.file == req.archive {
                        s.job = held.pop();
                    }
                }
                let (tab, pane) = (self.tab_id(), self.active);
                match error_kind(&e) {
                    Some(EzError::Exists(names)) => {
                        let names = names.clone();
                        self.exists.push(ExistsPrompt { tab, pane, names, what: Clash::Add(req) });
                    }
                    Some(k @ (EzError::NeedPassword | EzError::WrongPassword)) => {
                        let wrong = matches!(k, EzError::WrongPassword);
                        self.password = Some(PasswordPrompt {
                            tab,
                            pane,
                            title: tf!("Пароль для «{name}»", "Password for “{name}”"),
                            wrong,
                            note: None,
                            text: String::new(),
                            retry: Retry::Add(req),
                        });
                    }
                    Some(EzError::Cancelled) => {
                        self.toast(
                            AMBER,
                            t!("Добавление остановлено, архив не изменился", "Adding stopped, the archive was not changed"),
                            None,
                        );
                        self.refresh_folders(None, ctx);
                    }
                    _ => {
                        self.toast(RED, tf!("Не удалось добавить в «{name}»: {e:#}", "Could not add to “{name}”: {e:#}"), None);
                        self.refresh_folders(None, ctx);
                    }
                }
                self.close_if_asked(ctx);
                return;
            }
        };
        drop(held);

        let mut text = if report.created {
            tf!("Создан «{name}»: {}, {}", "Created “{name}”: {}, {}", count(&report), human(report.size_after))
        } else if report.files + report.dirs == 0 {
            tf!("В «{name}» всё это уже есть", "“{name}” already has all of this")
        } else {
            tf!("Добавлено в «{name}»: {}", "Added to “{name}”: {}", count(&report))
        };
        if report.replaced > 0 {
            text += &tf!(", заменено: {}", ", replaced: {}", report.replaced);
        }
        if report.skipped > 0 {
            text += &tf!(", пропущено: {}", ", skipped: {}", report.skipped);
        }
        if !notes.is_empty() {
            text += &tf!(", ссылок не добавлено: {}", ", links not added: {}", notes.len());
        }
        self.toast(GOOD, text, None);

        // Архив изменился — перечитать его везде, где он открыт (в других вкладках — когда до них дойдут).
        for p in all_panes(&mut self.panes, &mut self.tabs) {
            if p.session.as_ref().is_some_and(|s| s.file == req.archive) {
                p.session = None;
            }
        }
        for i in 0..if self.dual { 2 } else { 1 } {
            let Location::Archive { file, inner } = self.panes[i].loc.clone() else { continue };
            if file != req.archive {
                continue;
            }
            let password = req.opts.password.clone();
            let here = i == self.active && inner == req.opts.into;
            self.in_pane(i, |app| {
                let keep = app.p().selection().iter().map(|r| r.name.clone()).collect();
                app.pm().pending_select = if here { report.top.clone() } else { keep };
                app.open_archive(file, inner, password, ctx);
            });
        }
        if report.created {
            self.pm().selected.clear();
        }
        self.refresh_folders(report.created.then_some(name), ctx);
        self.close_if_asked(ctx);
    }

    /// Окно закрывали во время добавления — теперь можно.
    fn close_if_asked(&mut self, ctx: &egui::Context) {
        if self.close_requested && self.adding.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Файлы, брошенные из Проводника: на открытый архив — добавить в него, иначе — открыть.
    /// Один брошенный архив всегда открывается.
    pub(super) fn drop_external(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let one_archive = matches!(paths.as_slice(), [p] if p.is_file() && is_archive_name(&file_name(p)));
        if matches!(self.p().loc, Location::Archive { .. }) && !one_archive {
            self.add_here(paths, ctx);
        } else {
            self.open_path(paths.into_iter().next(), ctx);
        }
    }

    pub(super) fn answer_exists(&mut self, answer: Existing, ctx: &egui::Context) {
        if self.exists.is_empty() {
            return;
        }
        let ExistsPrompt { tab, pane, names, what } = self.exists.remove(0);
        if answer == Existing::Ask {
            return;
        }
        let go = |app: &mut App| match what {
            Clash::Add(mut req) => {
                req.opts.existing = answer;
                app.start_add(req, ctx);
            }
            Clash::Extract { mut sel, dest } => {
                if answer == Existing::Skip {
                    sel.skip = names.into_iter().collect();
                }
                app.extract(sel, dest.clone(), Then::Report(dest), ctx);
            }
        };
        self.in_tab(tab, |app| app.in_pane(pane, go));
    }

    pub(super) fn submit_pack(&mut self, ctx: &egui::Context) {
        if self.pack.as_ref().is_none_or(|d| d.problem().is_some()) {
            return;
        }
        let d = self.pack.take().unwrap();
        let pane = d.pane;
        self.in_pane(pane, |app| app.start_add(d.request(), ctx));
    }

    pub(super) fn ui_pack_dialogs(&mut self, ctx: &egui::Context) {
        let mut answer = None;
        if let Some(p) = self.exists.first() {
            theme::modal(ctx, "easyzip-exists").show(ctx, |ui| {
                ui.set_width(420.0);
                let n = p.names.len() as u64;
                let title = tf!(
                    "В «{}» уже есть {}",
                    "“{}” already has {}",
                    match &p.what {
                        Clash::Add(req) => file_name(&req.archive),
                        Clash::Extract { dest, .. } => folder_name(dest),
                    },
                    if n == 1 {
                        t!("такой файл", "this file").into()
                    } else {
                        util::plural(
                            n,
                            t!("такой файл", "such file"),
                            t!("таких файла", "such files"),
                            t!("таких файлов", "such files"),
                        )
                    }
                );
                ui.label(RichText::new(title).font(theme::semibold(15.0)));
                ui.add_space(4.0);
                for f in p.names.iter().take(6) {
                    ui.add(egui::Label::new(f).truncate()).on_hover_text(f);
                }
                if n > 6 {
                    ui.label(tf!("… и ещё {}", "… and {} more", n - 6));
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, Btn::Primary, true, t!("Заменить", "Replace")).clicked() || ui.input(|i| i.key_pressed(Key::Enter))
                    {
                        answer = Some(Existing::Replace);
                    }
                    if button(ui, Btn::Plain, true, t!("Пропустить", "Skip")).clicked() {
                        answer = Some(Existing::Skip);
                    }
                    if button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape))
                    {
                        answer = Some(Existing::Ask);
                    }
                });
            });
        }
        if let Some(a) = answer {
            self.answer_exists(a, ctx);
        }

        let (mut create, mut close) = (false, false);
        if let Some(d) = &mut self.pack {
            theme::modal(ctx, "easyzip-pack").show(ctx, |ui| {
                ui.set_width(460.0);
                ui.label(RichText::new(t!("Добавить в архив", "Add to archive")).font(theme::semibold(18.0)));
                let what = match d.files.as_slice() {
                    [one] => file_name(one),
                    many => util::plural(many.len() as u64, t!("элемент", "item"), t!("элемента", "items"), t!("элементов", "items")),
                };
                ui.add(egui::Label::new(RichText::new(what).weak()).truncate());
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.y = 8.0;
                info_row(ui, t!("Имя:", "Name:"), |ui| {
                    let r = ui.add(field(&mut d.name, 316.0));
                    if !std::mem::replace(&mut d.focused, true) {
                        r.request_focus();
                    }
                });
                info_row(ui, t!("Формат:", "Format:"), |ui| {
                    egui::ComboBox::from_id_salt("pack-format").width(316.0).selected_text(formats()[d.format].1).show_ui(ui, |ui| {
                        for (i, (_, name, about)) in formats().into_iter().enumerate() {
                            ui.selectable_value(&mut d.format, i, format!("{name} — {about}"));
                        }
                    });
                });
                if d.ext() != "tar" {
                    info_row(ui, t!("Сжатие:", "Compression:"), |ui| {
                        egui::ComboBox::from_id_salt("pack-level").width(316.0).selected_text(d.level.title()).show_ui(ui, |ui| {
                            for l in Level::ALL {
                                ui.selectable_value(&mut d.level, l, l.title());
                            }
                        });
                    });
                }
                if d.takes_password() {
                    info_row(ui, t!("Пароль:", "Password:"), |ui| {
                        let hint = RichText::new(t!("можно не задавать", "optional")).weak();
                        ui.add(field(&mut d.password, 220.0).password(!d.show_password).hint_text(hint));
                        ui.checkbox(&mut d.show_password, t!("показать", "show"));
                    });
                }
                let problem = d.problem();
                if let Some(text) = problem {
                    ui.colored_label(theme::tone(ui, AMBER), text);
                } else if d.target().exists() {
                    let text = t!(
                        "Такой архив здесь уже есть — файлы добавятся в него.",
                        "This archive already exists here: the files will be added to it."
                    );
                    ui.colored_label(theme::tone(ui, AMBER), text);
                }
                ui.add_space(4.0);
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if d.target().exists() { t!("Добавить", "Add") } else { t!("Создать", "Create") };
                    let enter = ui.input(|i| i.key_pressed(Key::Enter)) && !egui::Popup::is_any_open(ui.ctx());
                    if button(ui, Btn::Primary, problem.is_none(), label).clicked() || enter && problem.is_none() {
                        create = true;
                    }
                    let esc = ui.input(|i| i.key_pressed(Key::Escape)) && !egui::Popup::is_any_open(ui.ctx());
                    if button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() || esc {
                        close = true;
                    }
                });
            });
        }
        if create {
            self.submit_pack(ctx);
        } else if close {
            self.pack = None;
        }
    }
}

fn busy() -> &'static str {
    t!("Архив занят — дождитесь окончания текущей операции", "The archive is busy: wait until the current operation finishes")
}

fn field(text: &mut String, width: f32) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .min_size(vec2(width, 32.0))
        .desired_width(width)
        .margin(egui::Margin::symmetric(10, 4))
        .align(egui::Align2::LEFT_CENTER)
}
