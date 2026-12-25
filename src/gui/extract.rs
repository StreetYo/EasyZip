//! Окно «Распаковать архив»: анализ места, выбор способа (на месте / потоково / обычная),
//! пароль, прогресс и остановка.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use easyzip::{Analysis, Ctx, EzError, Job, Mode, RunOptions, Settings, analyze, error_kind, human, space};
use eframe::egui::{self, Color32, RichText};

use super::theme::{self, Btn, button, ic};
use super::{AMBER, GOOD, RED, eta, fmt_clock, fmt_duration};

type AnalysisResult = anyhow::Result<Box<dyn Job>>;
type RunResult = (Box<dyn Job>, anyhow::Result<()>);

enum Phase {
    Analyzing(Receiver<AnalysisResult>),
    NeedPassword,
    Ready,
    Running { rx: Receiver<RunResult>, started: Instant, mode: Mode },
    Failed(String),
}

/// Чем закончилось окно.
pub enum Outcome {
    /// Закрыто. `job` — анализ, если он ещё годен (вернуть в просмотр архива); `changed` — архив
    /// успел измениться (распаковка была начата и остановлена).
    Closed { job: Option<Box<dyn Job>>, changed: bool },
    /// Распаковано полностью.
    Finished { dest: PathBuf },
}

pub struct ExtractDialog {
    pub archive: PathBuf,
    dest_override: Option<PathBuf>,
    password: String,
    show_password: bool,
    overwrite: bool,
    /// Подтверждено, что исходный архив будет удалён (на месте, потоково).
    delete_ack: bool,
    selected: Option<Mode>,
    job: Option<Box<dyn Job>>,
    analysis: Option<Analysis>,
    phase: Phase,
    ctx: Ctx,
    message: Option<(Color32, String)>,
    confirm_stop: bool,
    changed: bool,
    log: Vec<String>,
    free_now: (Instant, u64),
    /// Высота содержимого прокручиваемой части в прошлом кадре: окно egui помнит свой размер, и без
    /// этого прокрутка не дала бы ему вырасти, когда содержимое стало больше.
    scroll_h: f32,
}

impl ExtractDialog {
    /// Окно для архива; если анализ уже есть (архив открыт для просмотра), он используется сразу.
    pub fn new(archive: PathBuf, job: Option<Box<dyn Job>>, password: Option<String>, ui_ctx: &egui::Context) -> Self {
        let mut d = ExtractDialog {
            archive,
            dest_override: None,
            password: password.unwrap_or_default(),
            show_password: false,
            overwrite: false,
            delete_ack: false,
            selected: None,
            job: None,
            analysis: None,
            phase: Phase::Ready,
            ctx: Ctx::new(),
            message: None,
            confirm_stop: false,
            changed: false,
            log: Vec::new(),
            free_now: (Instant::now() - Duration::from_secs(10), 0),
            scroll_h: 0.0,
        };
        match job {
            Some(job) => d.set_job(job),
            None => d.start_analysis(ui_ctx),
        }
        d
    }

    /// Для проверки интерфейса: запустить выбранный по умолчанию способ (или `mode` — «inplace»,
    /// «stream», «normal»), подтвердив удаление архива.
    #[cfg(debug_assertions)]
    pub fn debug_start(&mut self, ctx: &egui::Context, mode: &str) {
        if matches!(self.phase, Phase::Ready) {
            if let Some(m) = Mode::ALL.into_iter().find(|m| m.key() == mode) {
                self.selected = Some(m);
            }
            self.delete_ack = true;
            self.start_run(ctx);
        }
    }

    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Running { .. } | Phase::Analyzing(_))
    }

    /// Попросить остановиться (при закрытии программы).
    pub fn request_stop(&mut self) {
        self.ctx.cancel.store(true, Ordering::Relaxed);
    }

    /// Что советовать: обычную распаковку, если на неё хватает места, — исходный архив тогда
    /// остаётся. Удаляющие архив способы — только когда иначе не помещается (или когда продолжается
    /// прерванная распаковка на месте).
    fn preferred(a: &Analysis) -> Option<Mode> {
        a.preferred()
    }

    /// Этот способ удаляет исходный архив, и пользователь должен это подтвердить.
    fn needs_delete_ack(a: &Analysis, mode: Mode) -> bool {
        mode != Mode::Normal && a.resumed.is_none()
    }

    fn set_job(&mut self, job: Box<dyn Job>) {
        let a = job.analysis().clone();
        self.selected = Self::preferred(&a).or_else(|| a.options.iter().find(|o| o.unavailable.is_none()).map(|o| o.mode));
        self.analysis = Some(a);
        self.job = Some(job);
        self.phase = Phase::Ready;
    }

    fn start_analysis(&mut self, ui_ctx: &egui::Context) {
        self.job = None;
        self.analysis = None;
        self.ctx = Ctx::new();
        let settings = Settings {
            dest: self.dest_override.clone(),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            encoding: None,
        };
        let (tx, rx) = channel();
        let (ctx, path, repaint) = (self.ctx.clone(), self.archive.clone(), ui_ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(analyze(&path, &settings, &ctx));
            repaint.request_repaint();
        });
        self.phase = Phase::Analyzing(rx);
    }

    fn start_run(&mut self, ui_ctx: &egui::Context) {
        let (Some(mut job), Some(mode)) = (self.job.take(), self.selected) else { return };
        let opts = RunOptions {
            mode,
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            overwrite: self.overwrite,
            // Обычная распаковка всегда оставляет исходный архив.
            keep_archive: true,
        };
        self.ctx = Ctx::new();
        self.message = None;
        self.log.clear();
        easyzip::journal::info(tf!(
            "Распаковка архива {} → {}: способ «{}»{}",
            "Unpacking archive {} → {}: method “{}”{}",
            self.archive.display(),
            self.analysis.as_ref().map(|a| a.dest.display().to_string()).unwrap_or_default(),
            mode.title(),
            if self.overwrite { t!(", с заменой файлов", ", replacing files") } else { "" }
        ));
        let (tx, rx) = channel();
        let (ctx, repaint) = (self.ctx.clone(), ui_ctx.clone());
        std::thread::spawn(move || {
            let r = job.run(&opts, &ctx);
            let _ = tx.send((job, r));
            repaint.request_repaint();
        });
        self.phase = Phase::Running { rx, started: Instant::now(), mode };
    }

    fn poll(&mut self, ui_ctx: &egui::Context) -> Option<Outcome> {
        let fresh = self.ctx.progress.take_log();
        for l in &fresh {
            easyzip::journal::info(tf!("Распаковка: {l}", "Unpacking: {l}"));
        }
        self.log.extend(fresh);
        match &self.phase {
            Phase::Analyzing(rx) => {
                if let Ok(r) = rx.try_recv() {
                    match r {
                        Ok(job) => self.set_job(job),
                        Err(e) => match error_kind(&e) {
                            Some(EzError::NeedPassword) => {
                                self.phase = Phase::NeedPassword;
                                self.message = Some((
                                    AMBER,
                                    t!("Чтобы прочитать архив, нужен пароль.", "A password is needed to read this archive.").into(),
                                ));
                            }
                            Some(EzError::WrongPassword) => {
                                self.phase = Phase::NeedPassword;
                                self.message = Some((RED, t!("Неверный пароль.", "Wrong password.").into()));
                            }
                            _ => {
                                easyzip::journal::error(tf!(
                                    "Не удалось прочитать архив {}: {e:#}",
                                    "Could not read archive {}: {e:#}",
                                    self.archive.display()
                                ));
                                self.phase = Phase::Failed(format!("{e:#}"));
                            }
                        },
                    }
                }
            }
            Phase::Running { rx, mode, .. } => {
                let mode = *mode;
                if let Ok((job, r)) = rx.try_recv() {
                    let dest = job.analysis().dest.clone();
                    drop(job);
                    match r {
                        Ok(()) => {
                            easyzip::journal::info(tf!("Распаковка закончена: {}", "Unpacking finished: {}", dest.display()));
                            return Some(Outcome::Finished { dest });
                        }
                        Err(e) => {
                            let (color, text) = match error_kind(&e) {
                                Some(EzError::Cancelled) if mode == Mode::Streaming => (
                                    AMBER,
                                    t!(
                                        "Остановлено. Непрочитанная часть архива потеряна — так работает потоковый режим.",
                                        "Stopped. The unread part of the archive is lost: this is how streaming mode works."
                                    )
                                    .to_string(),
                                ),
                                Some(EzError::Cancelled) => (
                                    AMBER,
                                    t!(
                                        "Остановлено. Распаковку можно продолжить позже.",
                                        "Stopped. You can continue unpacking later."
                                    )
                                    .to_string(),
                                ),
                                Some(EzError::NeedPassword) => (AMBER, t!("Нужен пароль.", "A password is required.").to_string()),
                                Some(EzError::WrongPassword) => (
                                    RED,
                                    t!("Неверный пароль — ничего не изменено.", "Wrong password: nothing was changed.").to_string(),
                                ),
                                _ => (RED, tf!("Ошибка: {e:#}", "Error: {e:#}")),
                            };
                            let level = if color == RED { easyzip::journal::Level::Error } else { easyzip::journal::Level::Warn };
                            easyzip::journal::write(
                                level,
                                &tf!("Распаковка {}: {text} ({e:#})", "Unpacking {}: {text} ({e:#})", self.archive.display()),
                            );
                            self.changed = !matches!(error_kind(&e), Some(EzError::WrongPassword | EzError::NeedPassword));
                            // Состояние архива могло измениться — анализируем заново.
                            if self.archive.exists() {
                                self.start_analysis(ui_ctx);
                            } else {
                                self.phase = Phase::Failed(text.clone());
                            }
                            self.message = Some((color, text));
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn free_space(&mut self, dest: &Path) -> u64 {
        if self.free_now.0.elapsed() > Duration::from_millis(700) {
            self.free_now = (Instant::now(), space::free_space(dest));
        }
        self.free_now.1
    }

    /// Рисует окно; возвращает итог, когда его нужно закрыть.
    pub fn show(&mut self, ui_ctx: &egui::Context) -> Option<Outcome> {
        if let Some(o) = self.poll(ui_ctx) {
            return Some(o);
        }
        let mut close = false;
        let name = self.archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Закрыть можно всё время, кроме самой распаковки (её сначала останавливают).
        let running = matches!(self.phase, Phase::Running { .. });
        let modal = theme::modal(ui_ctx, "easyzip-extract").show(ui_ctx, |ui| {
            ui.set_width((ui_ctx.content_rect().width() - 60.0).min(640.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new(t!("Распаковать архив", "Unpack archive")).font(theme::semibold(18.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::icon_button(ui, !running, ic::CLOSE, 12.0, egui::vec2(28.0, 28.0), t!("Закрыть", "Close"))
                        .on_hover_text(if running {
                            t!("Сначала остановите распаковку", "Stop unpacking first")
                        } else {
                            t!("Закрыть (Esc)", "Close (Esc)")
                        })
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
            ui.add(egui::Label::new(RichText::new(&name).weak()).truncate()).on_hover_text(self.archive.display().to_string());
            ui.separator();
            // Внизу закреплены кнопка «Распаковать» или прогресс — прокручивается только остальное.
            let max_h = (ui_ctx.content_rect().height() - 330.0).max(120.0);
            let scroll = egui::ScrollArea::vertical().max_height(max_h).min_scrolled_height(self.scroll_h.min(max_h)).show(ui, |ui| {
                if let Some((color, text)) = &self.message {
                    ui.colored_label(theme::tone(ui, *color), text);
                }
                match &self.phase {
                    Phase::Analyzing(_) => {
                        let p = &self.ctx.progress;
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(p.stage());
                        });
                        if p.total() > 0 {
                            let frac = p.done() as f32 / p.total() as f32;
                            let width = ui.available_width();
                            theme::progress(ui, frac, &format!("{} %", (frac * 100.0) as u32), egui::vec2(width, 20.0));
                        }
                    }
                    Phase::NeedPassword => {
                        ui.horizontal(|ui| {
                            ui.label(t!("Пароль:", "Password:"));
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut self.password).password(!self.show_password).desired_width(240.0),
                            );
                            ui.checkbox(&mut self.show_password, t!("показать", "show"));
                            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if (button(ui, Btn::Primary, !self.password.is_empty(), t!("Открыть", "Open")).clicked() || enter)
                                && !self.password.is_empty()
                            {
                                self.start_analysis(ui_ctx);
                            }
                        });
                    }
                    Phase::Failed(text) => {
                        ui.colored_label(theme::tone(ui, RED), text);
                    }
                    Phase::Ready | Phase::Running { .. } => {
                        self.ui_analysis(ui, ui_ctx);
                    }
                }
                if !self.log.is_empty() {
                    egui::CollapsingHeader::new(tf!("Журнал ({})", "Log ({})", self.log.len())).id_salt("x-log").show(ui, |ui| {
                        for l in &self.log {
                            ui.label(RichText::new(l).small().monospace());
                        }
                    });
                }
            });
            self.scroll_h = scroll.content_size.y;
            match self.phase {
                Phase::Ready if self.analysis.is_some() && self.selected.is_some() => {
                    ui.separator();
                    self.ui_actions(ui, ui_ctx);
                }
                Phase::Running { .. } => {
                    ui.separator();
                    self.ui_progress(ui);
                }
                _ => {}
            }
        });
        if modal.should_close() && !running {
            close = true;
        }
        if self.confirm_stop {
            theme::modal(ui_ctx, "easyzip-stop").show(ui_ctx, |ui| {
                ui.set_max_width(380.0);
                ui.label(
                    RichText::new(t!("Остановить потоковую распаковку?", "Stop streaming extraction?")).font(theme::semibold(15.0)),
                );
                ui.label(t!(
                    "Непрочитанная часть архива будет потеряна — в этом режиме продолжить потом нельзя.",
                    "The unread part of the archive will be lost: this mode cannot be continued later."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if button(ui, Btn::Danger, true, t!("Остановить", "Stop")).clicked() {
                        self.ctx.cancel.store(true, Ordering::Relaxed);
                        self.confirm_stop = false;
                    }
                    if button(ui, Btn::Plain, true, t!("Продолжить распаковку", "Continue unpacking")).clicked() {
                        self.confirm_stop = false;
                    }
                });
            });
        }
        if self.running() {
            ui_ctx.request_repaint_after(Duration::from_millis(150));
        }
        if close {
            let job = if self.changed { None } else { self.job.take() };
            return Some(Outcome::Closed { job, changed: self.changed });
        }
        None
    }

    fn ui_analysis(&mut self, ui: &mut egui::Ui, ui_ctx: &egui::Context) {
        let Some(a) = self.analysis.clone() else { return };
        let running = matches!(self.phase, Phase::Running { .. });
        super::info_row(ui, t!("Формат:", "Format:"), |ui| {
            ui.label(&a.format);
        });
        super::info_row(ui, t!("Содержимое:", "Contents:"), |ui| {
            ui.label(format!(
                "{}, {}",
                easyzip::util::plural(a.files, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files")),
                easyzip::util::plural(a.dirs, t!("папка", "folder"), t!("папки", "folders"), t!("папок", "folders"))
            ));
        });
        super::info_row(ui, t!("Размер:", "Size:"), |ui| {
            ui.label(tf!("{} в архиве → {} после распаковки", "{} packed → {} unpacked", human(a.packed), human(a.unpacked)));
        });
        if let Some((done, total)) = a.resumed {
            super::info_row(ui, t!("Продолжение:", "Resuming:"), |ui| {
                ui.label(
                    RichText::new(tf!(
                        "распаковка уже начата, готово {done} из {total}",
                        "unpacking was already started, {done} of {total} done"
                    ))
                    .color(theme::tone(ui, AMBER)),
                );
            });
        }
        super::info_row(ui, t!("Куда:", "Destination:"), |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::button_sized(
                    ui,
                    Btn::Plain,
                    !running && a.resumed.is_none(),
                    t!("Изменить…", "Change…"),
                    egui::vec2(84.0, 26.0),
                )
                .clicked()
                {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(&a.dest).pick_folder() {
                        self.dest_override = Some(dir);
                        self.start_analysis(ui_ctx);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(a.dest.display().to_string()).truncate()).on_hover_text(a.dest.display().to_string());
                });
            });
        });
        if a.strip_root {
            super::info_row(ui, "", |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(t!(
                            "корневая папка архива совпадает с этой — лишней вложенности не будет",
                            "the archive's root folder matches this one, so there will be no extra nesting"
                        ))
                        .weak()
                        .small(),
                    )
                    .truncate(),
                );
            });
        }
        super::info_row(ui, t!("Свободно:", "Free space:"), |ui| {
            let drive = space::volume_root(&a.dest).unwrap_or_default().to_uppercase();
            ui.label(tf!("{} на диске {}", "{} on drive {}", human(a.free), drive.trim_end_matches('\\')));
        });
        if a.encrypted {
            super::info_row(ui, t!("Пароль:", "Password:"), |ui| {
                ui.add_enabled(
                    !running,
                    egui::TextEdit::singleline(&mut self.password).password(!self.show_password).desired_width(220.0),
                );
                ui.checkbox(&mut self.show_password, t!("показать", "show"));
            });
        }
        for p in &a.problems {
            ui.colored_label(theme::tone(ui, RED), format!("⚠ {p}"));
        }
        for n in &a.notes {
            ui.label(RichText::new(n).weak().small());
        }
        ui.add_space(8.0);
        ui.label(RichText::new(t!("Способ распаковки", "Unpacking method")).font(theme::semibold(13.0)));
        for o in &a.options {
            let enabled = !running && o.unavailable.is_none();
            let p = theme::pal(ui);
            let chosen = self.selected == Some(o.mode);
            let line = egui::Stroke::new(1.0, if chosen { p.primary } else { p.line });
            let card = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(12, 8)).corner_radius(8.0).stroke(line);
            card.fill(if chosen { p.select.gamma_multiply(0.45) } else { p.card }).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_enabled_ui(enabled, |ui| {
                    ui.horizontal(|ui| {
                        let title = if Some(o.mode) == Self::preferred(&a) {
                            tf!("{} (рекомендуется)", "{} (recommended)", o.mode.title())
                        } else {
                            o.mode.title().to_string()
                        };
                        ui.scope(|ui| {
                            // Точка выбранного способа — синяя, кружок — заметнее обычной рамки.
                            let w = &mut ui.visuals_mut().widgets;
                            for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
                                v.fg_stroke.color = p.accent;
                                v.bg_stroke.color = p.weak.gamma_multiply(0.6);
                            }
                            let title = RichText::new(title).font(theme::semibold(13.0)).color(p.text);
                            ui.radio_value(&mut self.selected, Some(o.mode), title);
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match &o.unavailable {
                            Some(_) => {
                                ui.label(RichText::new(t!("недоступно", "unavailable")).weak());
                            }
                            None if o.fits => {
                                ui.colored_label(theme::tone(ui, GOOD), tf!("нужно ~{}", "needs ~{}", human(o.need)));
                            }
                            None => {
                                ui.colored_label(
                                    theme::tone(ui, RED),
                                    tf!("нужно ~{}, не хватает {}", "needs ~{}, {} short", human(o.need), human(o.need - a.free)),
                                );
                            }
                        });
                    });
                    let text = o.unavailable.clone().unwrap_or_else(|| o.mode.description().to_string());
                    ui.label(RichText::new(text).small().weak());
                });
            });
        }
        if a.recommended.is_none() && a.problems.is_empty() {
            ui.colored_label(
                theme::tone(ui, RED),
                t!("Места не хватает ни для одного способа.", "There is not enough space for any method."),
            );
            if let Some((name, size)) = &a.biggest {
                ui.label(
                    RichText::new(tf!("Самый большой файл: {name} ({})", "Largest file: {name} ({})", human(*size))).weak().small(),
                );
            }
        }
        ui.add_space(6.0);
        ui.add_enabled_ui(!running, |ui| {
            if a.leftovers > 0 {
                ui.label(
                    RichText::new(tf!("Пустые файлы от прошлой неудачной попытки будут заменены: {}", "Empty files left by a previous failed attempt will be replaced: {}", a.leftovers))
                        .weak()
                        .small(),
                );
            }
            if !a.conflicts.is_empty() {
                ui.colored_label(theme::tone(ui, AMBER), tf!("В папке назначения уже есть {} файл(ов) из архива.", "Files from the archive already in the destination folder: {}.", a.conflicts.len()));
                egui::CollapsingHeader::new(t!("Показать", "Show")).id_salt("x-conflicts").show(ui, |ui| {
                    for p in a.conflicts.iter().take(30) {
                        ui.label(RichText::new(p.display().to_string()).small());
                    }
                });
                ui.checkbox(&mut self.overwrite, t!("Заменить их", "Replace them"));
            }
            match self.selected {
                Some(Mode::InPlace) if Self::needs_delete_ack(&a, Mode::InPlace) => {
                    ui.checkbox(&mut self.delete_ack, t!("Понимаю: исходный архив будет удалён — распаковать его повторно будет нельзя", "I understand: the source archive will be deleted and cannot be unpacked again"));
                }
                Some(Mode::Streaming) => {
                    ui.checkbox(
                        &mut self.delete_ack,
                        t!("Понимаю: исходный архив будет удалён, а если распаковку прервать, непрочитанная часть пропадёт", "I understand: the source archive will be deleted, and if unpacking is interrupted, the unread part will be lost"),
                    );
                }
                _ => {}
            }
        });
    }

    fn ui_actions(&mut self, ui: &mut egui::Ui, ui_ctx: &egui::Context) {
        let Some(a) = self.analysis.clone() else { return };
        let Some(mode) = self.selected else { return };
        let Some(opt) = a.option(mode).cloned() else { return };
        ui.add_space(8.0);
        let mut blockers = Vec::new();
        if !a.problems.is_empty() {
            blockers.push(t!("в архиве есть записи, которые нельзя распаковать", "the archive has entries that cannot be unpacked"));
        }
        if opt.unavailable.is_some() {
            blockers.push(t!("этот способ недоступен", "this method is unavailable"));
        } else if !opt.fits {
            blockers.push(t!("не хватает места", "not enough space"));
        }
        if !a.conflicts.is_empty() && !self.overwrite {
            blockers.push(t!("в папке назначения уже есть такие файлы", "the destination folder already has these files"));
        }
        if a.encrypted && self.password.is_empty() {
            blockers.push(t!("введите пароль", "enter the password"));
        }
        if Self::needs_delete_ack(&a, mode) && !self.delete_ack {
            blockers.push(t!("подтвердите, что исходный архив будет удалён", "confirm that the source archive will be deleted"));
        }
        ui.horizontal(|ui| {
            let label = if a.resumed.is_some() {
                t!("Продолжить распаковку", "Continue unpacking")
            } else {
                t!("Распаковать", "Unpack")
            };
            if theme::button_sized(ui, Btn::Primary, blockers.is_empty(), label, egui::vec2(180.0, 36.0)).clicked() {
                self.start_run(ui_ctx);
            }
            let hint = match blockers.first() {
                Some(b) => format!("— {b}"),
                None => match mode {
                    Mode::InPlace => t!(
                        "исходный архив будет уменьшаться по ходу и в конце удалится",
                        "the source archive will shrink along the way and be deleted at the end"
                    )
                    .into(),
                    Mode::Streaming => t!(
                        "исходный архив будет уменьшаться прямо во время чтения и в конце удалится",
                        "the source archive will shrink while being read and be deleted at the end"
                    )
                    .into(),
                    Mode::Normal => t!("исходный архив останется на месте", "the source archive will be kept").into(),
                },
            };
            ui.label(RichText::new(hint).weak());
        });
    }

    fn ui_progress(&mut self, ui: &mut egui::Ui) {
        let Phase::Running { started, mode, .. } = &self.phase else { return };
        let (started, mode) = (*started, *mode);
        let p = self.ctx.progress.clone();
        let (done, total) = (p.done(), p.total());
        let frac = if total > 0 { (done as f32 / total as f32).min(1.0) } else { 0.0 };
        let elapsed = started.elapsed();
        let percent = (frac * 100.0) as u32;
        let bar = match eta(done, total, elapsed) {
            Some(left) => tf!("{percent} %  ·  осталось ~{}", "{percent}%  ·  ~{} left", fmt_duration(left)),
            None => format!("{percent} %"),
        };
        ui.add_space(4.0);
        let width = ui.available_width();
        theme::progress(ui, frac, &bar, egui::vec2(width, 24.0));
        let dest = self.analysis.as_ref().map(|a| a.dest.clone()).unwrap_or_default();
        let free = self.free_space(&dest);
        ui.horizontal_wrapped(|ui| {
            ui.label(tf!("{} из {}", "{} of {}", human(done), human(total)));
            ui.label(RichText::new(tf!("· прошло {}", "· elapsed {}", fmt_clock(elapsed.as_secs()))).weak());
            if elapsed >= Duration::from_secs(1) {
                let speed = done as f64 / elapsed.as_secs_f64();
                ui.label(RichText::new(tf!("· {}/с", "· {}/s", human(speed as u64))).weak());
            }
            if p.freed() > 0 {
                ui.label(
                    RichText::new(tf!("· освобождено из архива {}", "· freed from the archive {}", human(p.freed())))
                        .color(theme::tone(ui, GOOD)),
                );
            }
            ui.label(RichText::new(tf!("· свободно на диске {}", "· free on disk {}", human(free))).weak());
        });
        let cur = p.current();
        ui.add(egui::Label::new(RichText::new(if cur.is_empty() { p.stage() } else { cur }).small().weak()).truncate());
        ui.add_space(6.0);
        if self.ctx.cancel.load(Ordering::Relaxed) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(t!("Останавливаю после текущего файла…", "Stopping after the current file…"));
            });
        } else if button(ui, Btn::Danger, true, t!("Остановить", "Stop")).clicked() {
            if mode == Mode::Streaming {
                self.confirm_stop = true;
            } else {
                self.ctx.cancel.store(true, Ordering::Relaxed);
            }
        }
    }
}
