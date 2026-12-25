//! Окно установки, обновления и удаления.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::install::{self, Installed, Options, Progress, Report};
use crate::payload::Payload;
use crate::sys;

/// Папка, которую нужно дочистить после выхода (там остался работающий uninstall.exe).
pub static CLEANUP: Mutex<Option<PathBuf>> = Mutex::new(None);

pub enum Kind {
    Install(Payload),
    Uninstall,
}

#[derive(Clone, Debug, PartialEq)]
enum Page {
    /// Программа уже установлена: обновить, переустановить или поставить старую версию.
    Existing,
    Options,
    Working,
    Done,
    Failed(String),
    ConfirmUninstall,
    Uninstalled,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Install,
    Uninstall,
}

enum Outcome {
    Installed(Result<Report, String>),
    Uninstalled(Result<Option<PathBuf>, String>),
}

struct Job {
    progress: Arc<Progress>,
    rx: Receiver<Outcome>,
}

pub struct SetupApp {
    kind: Kind,
    page: Page,
    installed: Option<Installed>,
    dir: String,
    dir_fixed: bool,
    opts: Options,
    note: Option<String>,
    /// Запущенные файлы программы, из-за которых действие ждёт.
    busy: Vec<PathBuf>,
    pending: Option<Action>,
    closing: Option<Instant>,
    last_check: Instant,
    job: Option<Job>,
    report: Option<Report>,
    launch_after: bool,
    icon: Option<egui::TextureHandle>,
    window_title: String,
    #[cfg(debug_assertions)]
    test_steps: std::collections::VecDeque<String>,
}

impl SetupApp {
    pub fn new(cc: &eframe::CreationContext<'_>, kind: Kind) -> Self {
        setup_fonts(&cc.egui_ctx);
        let installed = install::installed();
        let page = match (&kind, &installed) {
            (Kind::Install(_), Some(_)) => Page::Existing,
            (Kind::Install(_), None) => Page::Options,
            (Kind::Uninstall, Some(_)) => Page::ConfirmUninstall,
            (Kind::Uninstall, None) => Page::Failed(
                t!(
                    "EasyZip не установлен: сведений об установке в Windows нет.",
                    "EasyZip is not installed: Windows has no record of it."
                )
                .into(),
            ),
        };
        let (dir, dir_fixed, opts) = match &installed {
            Some(i) => (i.dir.to_string_lossy().into_owned(), true, i.opts.clone()),
            None => (install::default_dir().to_string_lossy().into_owned(), false, Options::default()),
        };
        SetupApp {
            kind,
            page,
            installed,
            dir,
            dir_fixed,
            opts,
            note: None,
            busy: Vec::new(),
            pending: None,
            closing: None,
            last_check: Instant::now(),
            job: None,
            report: None,
            launch_after: true,
            icon: None,
            window_title: String::new(),
            #[cfg(debug_assertions)]
            test_steps: std::env::var("EASYZIP_SETUP_TEST_STEPS")
                .map(|s| s.split(';').filter(|s| !s.is_empty()).map(String::from).collect())
                .unwrap_or_default(),
        }
    }

    fn payload(&self) -> Option<&Payload> {
        match &self.kind {
            Kind::Install(p) => Some(p),
            Kind::Uninstall => None,
        }
    }

    fn files_of(&self, action: Action) -> (PathBuf, Vec<String>) {
        match (action, self.payload()) {
            (Action::Install, Some(p)) => (PathBuf::from(self.dir.trim()), install::file_names(p)),
            _ => {
                let dir = self.installed.as_ref().map(|i| i.dir.clone()).unwrap_or_default();
                (dir, vec![install::MAIN_EXE.into(), "easyzip-cli.exe".into()])
            }
        }
    }

    /// Запустить действие, если программа не запущена; иначе — попросить её закрыть.
    fn start(&mut self, action: Action, ctx: &egui::Context) {
        self.note = None;
        if action == Action::Install {
            if let Err(e) = install::check_dir(&PathBuf::from(self.dir.trim())) {
                self.note = Some(tf!("Папка установки: {e}.", "Install folder: {e}."));
                self.page = Page::Options;
                return;
            }
        }
        let (dir, names) = self.files_of(action);
        self.busy = install::busy_files(&dir, &names);
        if !self.busy.is_empty() {
            self.pending = Some(action);
            return;
        }
        self.pending = None;
        self.closing = None;
        let progress = Arc::new(Progress::default());
        let (tx, rx) = channel();
        let p = progress.clone();
        let ctx2 = ctx.clone();
        match action {
            Action::Install => {
                let payload = self.payload().cloned().expect(t!("установщик без файлов", "installer without files"));
                let dir = PathBuf::from(self.dir.trim());
                let opts = self.opts.clone();
                std::thread::spawn(move || {
                    let r = install::install(&payload, &dir, &opts, &p);
                    let _ = tx.send(Outcome::Installed(r));
                    ctx2.request_repaint();
                });
            }
            Action::Uninstall => {
                std::thread::spawn(move || {
                    let r = install::uninstall(&p);
                    let _ = tx.send(Outcome::Uninstalled(r));
                    ctx2.request_repaint();
                });
            }
        }
        self.job = Some(Job { progress, rx });
        self.page = Page::Working;
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.job {
            match job.rx.try_recv() {
                Ok(Outcome::Installed(r)) => {
                    self.job = None;
                    match r {
                        Ok(report) => {
                            self.report = Some(report);
                            self.page = Page::Done;
                        }
                        Err(e) => self.page = Page::Failed(e),
                    }
                }
                Ok(Outcome::Uninstalled(r)) => {
                    self.job = None;
                    match r {
                        Ok(left) => {
                            *CLEANUP.lock().unwrap() = left;
                            self.page = Page::Uninstalled;
                        }
                        Err(e) => self.page = Page::Failed(e),
                    }
                }
                Err(_) => ctx.request_repaint_after(Duration::from_millis(100)),
            }
        }
        // Ждём, пока закроется запущенный EasyZip, и продолжаем сами.
        if let Some(action) = self.pending {
            ctx.request_repaint_after(Duration::from_millis(400));
            if self.last_check.elapsed() >= Duration::from_millis(700) {
                self.last_check = Instant::now();
                let (dir, names) = self.files_of(action);
                self.busy = install::busy_files(&dir, &names);
                if self.busy.is_empty() {
                    self.start(action, ctx);
                } else if self.closing.is_some_and(|t| t.elapsed() > Duration::from_secs(20)) {
                    self.closing = None;
                    self.note = Some(
                        t!("EasyZip не закрылся сам — закройте его вручную.", "EasyZip did not close by itself: close it manually.")
                            .into(),
                    );
                }
            }
        }
    }

    // --------------------------------------------------------------------------------- отрисовка

    fn title(&self) -> String {
        match (&self.kind, &self.page) {
            (Kind::Uninstall, _) | (_, Page::ConfirmUninstall | Page::Uninstalled) => {
                t!("Удаление EasyZip", "Uninstall EasyZip").into()
            }
            _ => match &self.installed {
                Some(i) if install::compare_versions(&i.version, &install::version()).is_lt() => {
                    t!("Обновление EasyZip", "EasyZip Update").into()
                }
                _ => t!("Установка EasyZip", "EasyZip Setup").into(),
            },
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let version = install::version();
        let title = self.title();
        let tex = self
            .icon
            .get_or_insert_with(|| {
                let (w, h, rgba) = icon_rgba();
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                ui.ctx().load_texture("icon", img, egui::TextureOptions::LINEAR)
            })
            .id();
        ui.horizontal(|ui| {
            ui.add(egui::Image::new((tex, egui::vec2(44.0, 44.0))));
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.add_space(2.0);
                ui.label(egui::RichText::new(title).size(22.0).strong());
                let sub = match &self.kind {
                    Kind::Install(_) => tf!(
                        "Версия {version} · файловый менеджер и распаковка архивов",
                        "Version {version} · file manager and archive unpacker"
                    ),
                    Kind::Uninstall => match &self.installed {
                        Some(i) => tf!("Установленная версия {}", "Installed version {}", i.version),
                        None => String::new(),
                    },
                };
                ui.label(egui::RichText::new(sub).weak());
            });
        });
    }

    fn page_existing(&mut self, ui: &mut egui::Ui) {
        let Some(inst) = self.installed.clone() else { return };
        let version = install::version();
        let order = install::compare_versions(&inst.version, &version);
        let text = if order.is_lt() {
            tf!(
                "Найдена установленная версия {}. Она будет обновлена до {version}.",
                "Version {} is installed. It will be updated to {version}.",
                inst.version
            )
        } else if order.is_eq() {
            tf!(
                "Версия {version} уже установлена. Её можно переустановить — например, если программа повреждена.",
                "Version {version} is already installed. You can reinstall it, for example if the program is damaged."
            )
        } else {
            tf!(
                "Установлена более новая версия {}, а эта программа установки содержит {version}. \
                 Обычно ставить старую версию поверх новой не нужно.",
                "A newer version {} is installed, and this installer contains {version}. \
                 Installing an old version over a new one is usually not needed.",
                inst.version
            )
        };
        ui.label(egui::RichText::new(text).size(15.0));
        ui.add_space(10.0);
        ui.label(tf!("Папка программы: {}", "Program folder: {}", inst.dir.display()));
        ui.add_space(8.0);
        ui.label(egui::RichText::new(t!("Сохранятся текущие параметры:", "Current options will be kept:")).strong());
        let yes_no = |b: bool| if b { t!("да", "yes") } else { t!("нет", "no") };
        for (name, on) in [
            (t!("Ярлык в меню «Пуск»", "Start menu shortcut"), self.opts.start_menu),
            (t!("Ярлык на рабочем столе", "Desktop shortcut"), self.opts.desktop),
            (
                t!("EasyZip — программа по умолчанию для архивов", "EasyZip is the default program for archives"),
                self.opts.default_apps,
            ),
            (
                t!("Команды easyzip и easyzip-cli в терминале (PATH)", "easyzip and easyzip-cli commands in the terminal (PATH)"),
                self.opts.add_path,
            ),
        ] {
            ui.label(format!("  •  {name}: {}", yes_no(on)));
        }
        ui.add_space(6.0);
        if ui.link(t!("Изменить параметры…", "Change options…")).clicked() {
            self.page = Page::Options;
        }
    }

    fn page_options(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new(t!("Папка установки", "Install folder")).strong());
        ui.horizontal(|ui| {
            ui.add_enabled(!self.dir_fixed, egui::TextEdit::singleline(&mut self.dir).desired_width(ui.available_width() - 90.0));
            if ui.add_enabled(!self.dir_fixed, egui::Button::new(t!("Обзор…", "Browse…"))).clicked() {
                let start = PathBuf::from(self.dir.trim());
                let mut dlg = rfd::FileDialog::new().set_title(t!("Папка для установки EasyZip", "EasyZip install folder"));
                if let Some(p) = start.ancestors().find(|p| p.is_dir()) {
                    dlg = dlg.set_directory(p);
                }
                if let Some(mut p) = dlg.pick_folder() {
                    // Как в обычных установщиках: программа ставится в свою подпапку.
                    if !p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(install::APP)) {
                        p.push(install::APP);
                    }
                    self.dir = p.to_string_lossy().into_owned();
                }
            }
        });
        let dir = PathBuf::from(self.dir.trim());
        let need = self.payload().map(|p| p.total() + p.stub_len).unwrap_or(0);
        let mut info = tf!("Нужно {}", "Needs {}", size(need));
        if let Some(free) = sys::free_space(&dir) {
            info += &tf!(", свободно {}", ", {} free", size(free));
        }
        if self.dir_fixed {
            info += t!(" · программа уже установлена в эту папку", " · the program is already installed in this folder");
        } else {
            info += t!(
                " · права администратора не нужны: программа ставится только для вас",
                " · no administrator rights needed: the program is installed only for you"
            );
        }
        ui.label(egui::RichText::new(info).weak());
        ui.add_space(12.0);

        ui.label(egui::RichText::new(t!("Дополнительно", "Options")).strong());
        ui.checkbox(&mut self.opts.start_menu, t!("Ярлык в меню «Пуск»", "Start menu shortcut"));
        ui.checkbox(&mut self.opts.desktop, t!("Ярлык на рабочем столе", "Desktop shortcut"));
        ui.checkbox(&mut self.opts.default_apps, t!("Открывать архивы в EasyZip по умолчанию", "Open archives in EasyZip by default"));
        let exts: Vec<&str> = install::TYPES.iter().map(|(e, _)| *e).collect();
        hint(
            ui,
            &tf!(
                "{}. Даже без этой галочки EasyZip появится в «Открыть с помощью» и в «Приложениях по умолчанию» Windows.",
                "{}. Even without this option EasyZip will appear in “Open with” and in Windows “Default apps”.",
                exts.join(", ")
            ),
        );
        ui.checkbox(
            &mut self.opts.add_path,
            t!(
                "Добавить команды easyzip и easyzip-cli в терминал (PATH)",
                "Add easyzip and easyzip-cli commands to the terminal (PATH)"
            ),
        );
        hint(
            ui,
            t!(
                "Нужно, чтобы распаковывать из командной строки и давать это делать ИИ-агентам.",
                "Needed to unpack from the command line and let AI agents do it."
            ),
        );
    }

    fn page_working(&mut self, ui: &mut egui::Ui) {
        let Some(job) = &self.job else { return };
        ui.add_space(30.0);
        let stage = job.progress.stage.lock().unwrap().clone();
        ui.label(egui::RichText::new(if stage.is_empty() { t!("Подготовка…", "Preparing…").into() } else { stage }).size(15.0));
        ui.add_space(8.0);
        ui.add(egui::ProgressBar::new(job.progress.fraction()).show_percentage());
    }

    fn page_done(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.report.clone() else { return };
        let head = match &r.previous {
            Some(prev) if install::compare_versions(prev, &r.version).is_lt() => {
                tf!("EasyZip обновлён: {prev} → {}.", "EasyZip updated: {prev} → {}.", r.version)
            }
            Some(_) => tf!("EasyZip {} установлен заново.", "EasyZip {} was reinstalled.", r.version),
            None => tf!("EasyZip {} установлен.", "EasyZip {} is installed.", r.version),
        };
        ui.label(egui::RichText::new(head).size(16.0).strong());
        ui.add_space(4.0);
        ui.label(tf!("Папка программы: {}", "Program folder: {}", r.dir.display()));
        if self.opts.add_path {
            ui.label(
                egui::RichText::new(t!(
                    "Команды easyzip и easyzip-cli заработают в новых окнах терминала.",
                    "The easyzip and easyzip-cli commands will work in new terminal windows."
                ))
                .weak(),
            );
        }
        if self.opts.default_apps {
            ui.add_space(10.0);
            if r.needs_confirm.is_empty() {
                ui.label(t!("Архивы теперь открываются в EasyZip.", "Archives now open in EasyZip."));
            } else {
                let done: Vec<&str> =
                    install::TYPES.iter().map(|(e, _)| *e).filter(|e| !r.needs_confirm.iter().any(|c| c == e)).collect();
                if !done.is_empty() {
                    ui.label(tf!("В EasyZip теперь открываются: {}.", "These now open in EasyZip: {}.", done.join(", ")));
                }
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(tf!(
                        "Для {} у вас уже выбрана другая программа. Сменить её Windows разрешает только вам: \
                         откройте параметры и нажмите «Установить по умолчанию» у EasyZip \
                         (или выберите EasyZip для нужных типов).",
                        "You have already chosen another program for {}. Windows lets only you change that: \
                         open Settings and click “Set default” for EasyZip \
                         (or choose EasyZip for the types you need).",
                        r.needs_confirm.join(", ")
                    ));
                    if ui.button(t!("Открыть «Приложения по умолчанию»", "Open “Default apps”")).clicked()
                    {
                        if let Err(e) = install::open_default_apps_settings() {
                            self.note = Some(tf!("Не удалось открыть параметры: {e}", "Could not open Settings: {e}"));
                        }
                    }
                });
            }
        }
        for w in &r.warnings {
            ui.colored_label(ui.visuals().warn_fg_color, tf!("Не получилось: {w}", "Failed: {w}"));
        }
        ui.add_space(10.0);
        ui.checkbox(&mut self.launch_after, t!("Запустить EasyZip", "Start EasyZip"));
    }

    fn page_confirm_uninstall(&mut self, ui: &mut egui::Ui) {
        let Some(inst) = &self.installed else { return };
        ui.label(
            egui::RichText::new(tf!("Удалить EasyZip {} с компьютера?", "Remove EasyZip {} from this computer?", inst.version))
                .size(16.0),
        );
        ui.add_space(6.0);
        ui.label(tf!("Папка программы: {}", "Program folder: {}", inst.dir.display()));
        ui.add_space(8.0);
        ui.label(t!(
            "Будут удалены программа, её ярлыки, связи с архивами, запись в PATH и журнал работы.",
            "The program, its shortcuts, archive associations, PATH entry and log will be removed."
        ));
        ui.label(t!("Ваши файлы и архивы останутся на месте.", "Your files and archives will stay where they are."));
    }

    fn busy_banner(&mut self, ui: &mut egui::Ui) {
        if self.pending.is_none() {
            return;
        }
        egui::Frame::group(ui.style()).fill(ui.visuals().faint_bg_color).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(t!("EasyZip сейчас открыт", "EasyZip is open")).strong());
            if self.closing.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(t!(
                        "Ждём, пока EasyZip закроется… Если он спросит про незаконченную работу — ответьте в его окне.",
                        "Waiting for EasyZip to close… If it asks about unfinished work, answer in its window."
                    ));
                });
            } else {
                ui.label(t!(
                    "Чтобы продолжить, его нужно закрыть. Продолжим сами, как только он закроется.",
                    "It must be closed to continue. Setup will go on as soon as it closes."
                ));
                ui.horizontal(|ui| {
                    if ui.button(t!("Закрыть EasyZip", "Close EasyZip")).clicked() {
                        let n = sys::close_windows_of(&self.busy);
                        self.closing = Some(Instant::now());
                        if n == 0 {
                            self.note = Some(
                                t!(
                                    "Окно EasyZip не найдено — возможно, работает команда easyzip-cli. Дождитесь её конца.",
                                    "No EasyZip window found: the easyzip-cli command may be running. Wait for it to finish."
                                )
                                .into(),
                            );
                        }
                    }
                    if ui.button(t!("Не ждать", "Stop waiting")).clicked() {
                        self.pending = None;
                        self.closing = None;
                    }
                });
            }
        });
    }

    fn buttons(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let size = egui::vec2(ui.available_width(), 30.0);
        ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let waiting = self.pending.is_some();
            match self.page.clone() {
                Page::Existing => {
                    let order = self.installed.as_ref().map(|i| install::compare_versions(&i.version, &install::version()));
                    if ui.button(t!("Отмена", "Cancel")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    let label = match order {
                        Some(o) if o.is_lt() => t!("Обновить", "Update").to_string(),
                        Some(o) if o.is_eq() => t!("Переустановить", "Reinstall").to_string(),
                        _ => tf!("Установить {}", "Install {}", install::version()),
                    };
                    if primary(ui, &label, !waiting) {
                        self.start(Action::Install, ctx);
                    }
                }
                Page::Options => {
                    if ui.button(t!("Отмена", "Cancel")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    let label = match &self.installed {
                        Some(i) if install::compare_versions(&i.version, &install::version()).is_lt() => t!("Обновить", "Update"),
                        Some(_) => t!("Применить", "Apply"),
                        None => t!("Установить", "Install"),
                    };
                    if primary(ui, label, !waiting) {
                        self.start(Action::Install, ctx);
                    }
                    if self.installed.is_some() && ui.button(t!("Назад", "Back")).clicked() {
                        self.page = Page::Existing;
                    }
                }
                Page::Working => {
                    ui.add_enabled(false, egui::Button::new(t!("Отмена", "Cancel")));
                }
                Page::Done => {
                    if primary(ui, t!("Готово", "Done"), true) {
                        if self.launch_after {
                            if let Some(r) = &self.report {
                                sys::launch(&r.dir.join(install::MAIN_EXE), &[]);
                            }
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                Page::Failed(_) => {
                    if ui.button(t!("Закрыть", "Close")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    let back = match (&self.kind, &self.installed) {
                        (Kind::Install(_), _) => Some(if self.installed.is_some() { Page::Existing } else { Page::Options }),
                        (Kind::Uninstall, Some(_)) => Some(Page::ConfirmUninstall),
                        _ => None,
                    };
                    if let Some(back) = back {
                        if ui.button(t!("Назад", "Back")).clicked() {
                            self.installed = install::installed().or(self.installed.take());
                            self.page = back;
                        }
                    }
                }
                Page::ConfirmUninstall => {
                    if ui.button(t!("Отмена", "Cancel")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if primary(ui, t!("Удалить", "Uninstall"), !waiting) {
                        self.start(Action::Uninstall, ctx);
                    }
                }
                Page::Uninstalled => {
                    if primary(ui, t!("Закрыть", "Close"), true) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        });
    }

    /// Отладочные шаги для проверок окна без мыши (EASYZIP_SETUP_TEST_STEPS="options;install").
    #[cfg(debug_assertions)]
    fn run_test_step(&mut self, ctx: &egui::Context) {
        if self.job.is_some() || self.pending.is_some() && self.closing.is_some() {
            return;
        }
        let Some(step) = self.test_steps.pop_front() else { return };
        ctx.request_repaint_after(Duration::from_millis(300));
        let (name, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        match name {
            "options" => self.page = Page::Options,
            "desktop" => self.opts.desktop = arg != "0",
            "default" => self.opts.default_apps = arg != "0",
            "path" => self.opts.add_path = arg != "0",
            "startmenu" => self.opts.start_menu = arg != "0",
            "dir" => self.dir = arg.to_string(),
            "install" => self.start(Action::Install, ctx),
            "uninstall" => self.start(Action::Uninstall, ctx),
            "closeapp" => {
                let n = sys::close_windows_of(&self.busy);
                sys::test_log(&format!("closeapp {n}"));
                self.closing = Some(Instant::now());
            }
            "settings" => {
                let _ = install::open_default_apps_settings();
            }
            "nolaunch" => self.launch_after = false,
            "finish" => {
                if self.launch_after {
                    if let Some(r) = &self.report {
                        sys::launch(&r.dir.join(install::MAIN_EXE), &[]);
                    }
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            "wait" => {
                // Подождать, не выполняя следующий шаг: шаг возвращается, пока не выйдет время.
                let ms: u64 = arg.parse().unwrap_or(1000);
                let until = format!("waituntil:{}", now_ms() + ms);
                self.test_steps.push_front(until);
            }
            "waituntil" => {
                if now_ms() < arg.parse().unwrap_or(0) {
                    self.test_steps.push_front(step.clone());
                }
            }
            "page" => sys::test_log(&format!("page {:?}", self.page)),
            "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            _ => sys::test_log(&format!("unknown step {step}")),
        }
    }
}

#[cfg(debug_assertions)]
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl eframe::App for SetupApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let title = self.title();
        if self.window_title != title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
        self.poll(&ctx);
        #[cfg(debug_assertions)]
        self.run_test_step(&ctx);
        if ctx.input(|i| i.viewport().close_requested()) && self.job.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }

        egui::Panel::bottom("buttons").show(ui, |ui| {
            ui.add_space(8.0);
            self.buttons(ui, &ctx);
            ui.add_space(8.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(6.0);
            self.header(ui);
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(8.0);
            match self.page.clone() {
                Page::Existing => self.page_existing(ui),
                Page::Options => self.page_options(ui),
                Page::Working => self.page_working(ui),
                Page::Done => self.page_done(ui),
                Page::Failed(e) => {
                    ui.label(egui::RichText::new(t!("Не получилось", "Failed")).size(16.0).strong());
                    ui.add_space(6.0);
                    ui.label(e);
                }
                Page::ConfirmUninstall => self.page_confirm_uninstall(ui),
                Page::Uninstalled => {
                    ui.label(egui::RichText::new(t!("EasyZip удалён.", "EasyZip was removed.")).size(16.0).strong());
                    ui.add_space(6.0);
                    ui.label(t!("Ваши файлы и архивы остались на месте.", "Your files and archives stayed where they were."));
                }
            }
            ui.add_space(10.0);
            self.busy_banner(ui);
            if let Some(n) = &self.note {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().warn_fg_color, n);
            }
        });
    }
}

fn primary(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    let fill = ui.visuals().selection.bg_fill;
    let label = egui::RichText::new(text).strong().color(egui::Color32::WHITE);
    ui.add_enabled(enabled, egui::Button::new(label).fill(fill).min_size(egui::vec2(110.0, 28.0))).clicked()
}

/// Пояснение под галочкой: с отступом, перенос строк — внутри отступа.
fn hint(ui: &mut egui::Ui, text: &str) {
    egui::Frame::NONE.inner_margin(egui::Margin { left: 26, right: 0, top: 0, bottom: 4 }).show(ui, |ui| {
        ui.add(egui::Label::new(egui::RichText::new(text).weak().small()).wrap());
    });
}

fn size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    let s = if mb >= 1024.0 { tf!("{:.1} ГБ", "{:.1} GB", mb / 1024.0) } else { tf!("{mb:.0} МБ", "{mb:.0} MB") };
    if easyzip::lang::is_ru() { s.replace('.', ",") } else { s }
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    for (name, file) in [("segoe", "segoeui.ttf"), ("segoe-symbol", "seguisym.ttf")] {
        if let Ok(bytes) = std::fs::read(std::path::Path::new(&windir).join("Fonts").join(file)) {
            fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
            let fam = fonts.families.entry(egui::FontFamily::Proportional).or_default();
            if name == "segoe" {
                fam.insert(0, name.into());
            } else {
                fam.push(name.into());
            }
        }
    }
    ctx.set_fonts(fonts);
}

/// Значок программы (тот же рисунок, что у окна EasyZip), 64×64.
pub fn icon_rgba() -> (usize, usize, Vec<u8>) {
    let (w, h) = (64usize, 64usize);
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            if !(8..56).contains(&x) || !(6..58).contains(&y) {
                continue;
            }
            let band = ((y - 6) / 13).min(3);
            let shade = [[52, 120, 246, 255], [74, 140, 250, 255], [110, 165, 252, 255], [160, 196, 253, 160]][band];
            let zip = (29..35).contains(&x) && (y / 3) % 2 == 0;
            let i = (y * w + x) * 4;
            rgba[i..i + 4].copy_from_slice(&if zip { [255, 255, 255, 230] } else { shade });
        }
    }
    (w, h, rgba)
}
