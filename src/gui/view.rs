//! Отрисовка файлового менеджера: одна или две панели со списком, «Этот компьютер», нижняя
//! полоса с кнопками, клавиатура, перетаскивание, диалоги.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use easyzip::human;
use eframe::egui::{self, Key, Layout, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
use egui_extras::{Column, TableBuilder};

use super::band::Drawn;
use super::drives;
use super::extract::Outcome;
use super::model::{Kind, Location, Row, SortBy, is_archive_name};
use super::tabs::TITLE_H;
use super::theme::{self, Btn, button, ic, icon_button, menu_item, menu_line, paint_icon, paint_text, pal};
use super::{App, GOOD, RED, ROW_HEIGHT, Retry, fmt_time, shell};

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Open,
    OpenInTab,
    OpenWith,
    Browse,
    ExtractDialog,
    ExtractHere,
    ExtractTo,
    CopyToOther,
    MoveToOther,
    Copy,
    Cut,
    Paste,
    Rename,
    Delete,
    DeletePermanently,
    Properties,
    Reveal,
    CopyPath,
    NewFolder,
    /// Добавить выделенное в архив (окно).
    Pack,
    /// Добавить файлы или папку в открытый архив.
    AddFiles,
    AddFolder,
}

fn folder_row(name: &str, path: PathBuf) -> Row {
    Row {
        name: name.to_string(),
        kind: Kind::Folder,
        path,
        inner: String::new(),
        size: None,
        packed: None,
        modified: None,
        hidden: false,
        encrypted: false,
        drive: None,
    }
}

impl App {
    fn act(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Open => {
                if let Some(&i) = self.p().selected.iter().next() {
                    self.open_row(i, ctx);
                }
            }
            Action::OpenInTab => {
                if let Some(row) = self.p().selection().first().map(|r| (*r).clone()) {
                    self.open_in_tab(&row, ctx);
                }
            }
            Action::OpenWith => {
                if let Some(p) = self.p().selection().first().map(|r| r.path.clone()) {
                    if let Err(e) = shell::open_with(&p) {
                        self.toast(RED, e, None);
                    }
                }
            }
            Action::Browse => {
                if let Some(p) = self.p().selection().first().map(|r| r.path.clone()) {
                    self.open_archive(p, String::new(), None, ctx);
                }
            }
            Action::ExtractDialog => self.open_extract_dialog(ctx),
            Action::ExtractHere => self.extract_selected_to(false, ctx),
            Action::ExtractTo => self.extract_selected_to(true, ctx),
            Action::CopyToOther => self.transfer(false, ctx),
            Action::MoveToOther => self.transfer(true, ctx),
            Action::Copy => self.copy(false),
            Action::Cut => self.copy(true),
            Action::Paste => {
                if let Some(dir) = self.p().folder() {
                    self.paste_into(dir, ctx);
                } else if let (Location::Archive { .. }, Some((files, _))) = (&self.p().loc, shell::clipboard_get()) {
                    self.add_here(files, ctx);
                }
            }
            Action::Rename => self.start_rename(),
            Action::Delete | Action::DeletePermanently => {
                let paths = self.p().selected_paths();
                if !paths.is_empty() && matches!(self.p().loc, Location::Folder(_)) {
                    self.confirm_delete = Some((self.active, paths, a == Action::DeletePermanently));
                }
            }
            Action::Properties => {
                let p = match self.p().selection().first() {
                    Some(r) if matches!(r.kind, Kind::File | Kind::Folder | Kind::Drive) => Some(r.path.clone()),
                    _ => self.p().folder(),
                };
                if let Some(p) = p {
                    if let Err(e) = shell::properties(&p) {
                        self.toast(RED, e, None);
                    }
                }
            }
            Action::Reveal => {
                if let Some(p) = self.p().selection().first().map(|r| r.path.clone()) {
                    shell::reveal(&p);
                }
            }
            Action::CopyPath => {
                let text: Vec<String> = self
                    .p()
                    .selection()
                    .iter()
                    .map(|r| match r.kind {
                        Kind::ArcFile | Kind::ArcFolder => format!("{}\\{}", r.path.display(), r.inner.replace('/', "\\")),
                        _ => r.path.display().to_string(),
                    })
                    .collect();
                ctx.copy_text(text.join("\r\n"));
            }
            Action::NewFolder => self.new_folder(ctx),
            Action::Pack => self.open_pack_dialog(),
            Action::AddFiles => self.pick_and_add(false, ctx),
            Action::AddFolder => self.pick_and_add(true, ctx),
        }
    }

    pub(super) fn toggle_hidden(&mut self, ctx: &egui::Context) {
        self.show_hidden = !self.show_hidden;
        self.tree.reload(self.show_hidden, ctx);
        for i in 0..2 {
            if matches!(self.panes[i].loc, Location::Folder(_)) {
                self.in_pane(i, |app| app.load(ctx));
            }
        }
    }

    pub(super) fn toggle_dual(&mut self, ctx: &egui::Context) {
        self.dual = !self.dual;
        if self.dual {
            // Вторая панель открывается там же, где первая (как в 7-Zip).
            let other = 1 - self.active;
            if self.panes[other].loc == Location::Computer {
                if let Some(dir) = self.p().folder() {
                    self.in_pane(other, |app| app.navigate(Location::Folder(dir), false, ctx));
                }
            }
        } else if self.active == 1 {
            // Остаётся одна панель — показываем в ней то, что было активным.
            self.panes.swap(0, 1);
            self.active = 0;
        }
    }

    // ----------------------------------------------------------------------------- клавиатура

    fn keyboard(&mut self, ctx: &egui::Context) {
        if self.band_keys(ctx) {
            return;
        }
        let asking = self.password.is_some() || self.confirm_delete.is_some() || self.pack.is_some() || !self.exists.is_empty();
        if self.p().rename.is_some() || self.dialog.is_some() || asking {
            return;
        }
        let (mods, tab, f9) = ctx.input(|i| (i.modifiers, i.key_pressed(Key::Tab), i.key_pressed(Key::F9)));
        if f9 {
            return self.toggle_dual(ctx);
        }
        if mods.command && tab {
            return self.cycle_tab(mods.shift, ctx);
        }
        let (t, w) = ctx.input(|i| (i.key_pressed(Key::T), i.key_pressed(Key::W)));
        if mods.command && !mods.alt && t {
            return self.new_tab(Location::Computer, false, ctx);
        }
        if mods.command && !mods.alt && w {
            return self.close_tab(self.tab, ctx);
        }
        if tab && self.dual && !mods.command && !mods.alt {
            // Tab — переключить панель (и не отдавать фокус полям ввода).
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            self.active = 1 - self.active;
            return;
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let (keys, events) = ctx.input(|i| {
            let k = |key| i.key_pressed(key);
            (
                [
                    k(Key::ArrowUp),
                    k(Key::ArrowDown),
                    k(Key::Home),
                    k(Key::End),
                    k(Key::PageUp),
                    k(Key::PageDown),
                    k(Key::Enter),
                    k(Key::Backspace),
                    k(Key::Delete),
                    k(Key::F2),
                    k(Key::F5),
                    k(Key::A),
                    k(Key::ArrowLeft),
                    k(Key::ArrowRight),
                    k(Key::C),
                    k(Key::X),
                    k(Key::V),
                    k(Key::N),
                    k(Key::L),
                    k(Key::F6),
                    k(Key::R),
                ],
                i.events.clone(),
            )
        });
        let [up, down, home, end, pgup, pgdn, enter, backspace, del, f2, f5, a, left, right, c, x, v, n, l, f6, r] = keys;
        let copy_ev = events.iter().any(|e| matches!(e, egui::Event::Copy));
        let cut_ev = events.iter().any(|e| matches!(e, egui::Event::Cut));
        let paste_ev = events.iter().any(|e| matches!(e, egui::Event::Paste(_)));

        if mods.alt && left {
            return self.go_back(ctx);
        }
        if mods.alt && right {
            return self.go_forward(ctx);
        }
        if (mods.alt && up) || backspace {
            return self.go_up(ctx);
        }
        if mods.command && r {
            return self.refresh(ctx);
        }
        if f5 {
            // Как в 7-Zip: в двух панелях F5 — копировать в соседнюю, иначе — обновить.
            return if self.dual { self.act(Action::CopyToOther, ctx) } else { self.refresh(ctx) };
        }
        if f6 && self.dual {
            return self.act(Action::MoveToOther, ctx);
        }
        if mods.command && l {
            self.pm().address_focus = true;
            return;
        }
        if enter {
            if mods.alt {
                return self.act(Action::Properties, ctx);
            }
            if let Some(i) = self.p().cursor.or_else(|| self.p().selected.iter().next().copied()) {
                self.open_row(i, ctx);
            }
            return;
        }
        if del {
            // Как в Проводнике: Shift+Delete — навсегда, мимо корзины (с подтверждением).
            return self.act(if mods.shift { Action::DeletePermanently } else { Action::Delete }, ctx);
        }
        if f2 {
            return self.act(Action::Rename, ctx);
        }
        if mods.command && a {
            let n = self.p().rows.len();
            self.pm().selected = (0..n).collect();
            return;
        }
        if copy_ev || (mods.command && c) {
            return self.act(Action::Copy, ctx);
        }
        if cut_ev || (mods.command && x) {
            return self.act(Action::Cut, ctx);
        }
        if paste_ev || (mods.command && v) {
            return self.act(Action::Paste, ctx);
        }
        if mods.command && mods.shift && n {
            return self.act(Action::NewFolder, ctx);
        }
        let p = self.pm();
        let n_rows = p.rows.len();
        if n_rows == 0 {
            return;
        }
        let page = 15;
        let cur = p.cursor.unwrap_or(0);
        let target = if down {
            Some(if p.cursor.is_none() { 0 } else { (cur + 1).min(n_rows - 1) })
        } else if up {
            Some(cur.saturating_sub(1))
        } else if home {
            Some(0)
        } else if end {
            Some(n_rows - 1)
        } else if pgdn {
            Some((cur + page).min(n_rows - 1))
        } else if pgup {
            Some(cur.saturating_sub(page))
        } else {
            None
        };
        if let Some(t) = target {
            if mods.shift {
                let a = p.anchor.unwrap_or(cur);
                p.selected = (a.min(t)..=a.max(t)).collect();
            } else {
                p.selected.clear();
                p.selected.insert(t);
                p.anchor = Some(t);
            }
            p.cursor = Some(t);
            p.scroll_to = Some(t);
            return;
        }
        // Поиск по первым буквам имени, как в Проводнике.
        for e in &events {
            if let egui::Event::Text(t) = e {
                if mods.command || mods.alt {
                    continue;
                }
                if p.type_ahead.1.elapsed() > Duration::from_millis(900) {
                    p.type_ahead.0.clear();
                }
                p.type_ahead.0.push_str(&t.to_lowercase());
                p.type_ahead.1 = Instant::now();
                let prefix = p.type_ahead.0.clone();
                if let Some(i) = p.rows.iter().position(|r| r.name.to_lowercase().starts_with(&prefix)) {
                    p.selected.clear();
                    p.selected.insert(i);
                    p.cursor = Some(i);
                    p.anchor = Some(i);
                    p.scroll_to = Some(i);
                }
            }
        }
    }

    // ----------------------------------------------------------------------------- нижняя полоса

    /// Строка прогресса над строкой состояния, пока идёт операция: полоса с процентом и оценкой,
    /// сколько осталось, рядом — сколько сделано из скольких, сколько прошло и скорость.
    fn ui_task_progress(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(t) = self.tasks.iter().find(|t| !t.title.is_empty()) else { return };
        let pr = &t.ctx.progress;
        let (done, total, elapsed) = (pr.done(), pr.total(), t.started.elapsed());
        let clock = super::fmt_clock(elapsed.as_secs());
        ui.horizontal(|ui| {
            if total == 0 {
                // Сколько всего — неизвестно (например, ещё читается список файлов).
                ui.spinner();
                let mut label = t.title.clone();
                if elapsed > Duration::from_secs(1) && !pr.stage().is_empty() {
                    label += &format!(" — {}", pr.stage());
                }
                ui.label(label);
                ui.label(RichText::new(tf!("· прошло {clock}", "· elapsed {clock}")).weak());
                if t.cancellable && button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() {
                    t.ctx.cancel.store(true, Ordering::Relaxed);
                }
                return;
            }
            let frac = (done as f32 / total as f32).min(1.0);
            let percent = (frac * 100.0) as u32;
            let (speed, left) = pr.pace();
            let bar = match left {
                Some(left) => tf!("{percent} %  ·  осталось ~{}", "{percent}%  ·  ~{} left", super::fmt_left(left)),
                None => format!("{percent} %"),
            };
            let mut stats = tf!("{} из {} · прошло {clock}", "{} of {} · elapsed {clock}", human(done), human(total));
            if let Some(speed) = speed {
                stats += &tf!(" · {}/с", " · {}/s", human(speed));
            }
            ui.add(egui::Label::new(&t.title).truncate()).on_hover_text(&t.title);
            ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                if t.cancellable && button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() {
                    t.ctx.cancel.store(true, Ordering::Relaxed);
                }
                ui.label(RichText::new(stats).weak());
                let width = ui.available_width().max(120.0);
                theme::progress(ui, frac, &bar, vec2(width, 20.0));
            });
        });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    /// Нижняя полоса: слева — журнал и сведения о списке, справа — главные кнопки.
    fn ui_status(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = pal(ui);
        let in_archive = matches!(self.p().loc, Location::Archive { .. });
        let sel = self.p().selection();
        let can_extract = in_archive || sel.len() == 1 && sel[0].kind == Kind::File && sel[0].is_archive();
        let can_pack = sel.iter().any(|r| matches!(r.kind, Kind::File | Kind::Folder));
        let size: u64 = sel.iter().filter(|r| !matches!(r.kind, Kind::Folder | Kind::Drive)).filter_map(|r| r.size).sum();
        let mut info = if sel.is_empty() {
            tf!("Элементов: {}", "Items: {}", self.p().rows.len())
        } else {
            tf!("Выделено {} из {}", "Selected {} of {}", sel.len(), self.p().rows.len())
        };
        if size > 0 {
            info += &format!(" · {}", human(size));
        }
        if let (Some(s), true) = (&self.p().session, in_archive) {
            info += &format!(
                "   ·   {}, {}",
                s.format,
                easyzip::util::plural(s.tree.files, t!("файл", "file"), t!("файла", "files"), t!("файлов", "files"))
            );
        }
        if let Some((drive, free)) = self.free_space() {
            info += &tf!("   ·   Свободно на {drive} {}", "   ·   Free on {drive} {}", human(free));
        }

        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let kind = if self.dual { Btn::On } else { Btn::Plain };
            if button(ui, kind, true, t!("Две панели", "Two panes"))
                .on_hover_text(t!(
                    "Две панели, как в 7-Zip (F9). Tab — переключить панель, F5/F6 — копировать/переместить в соседнюю",
                    "Two panes, as in 7-Zip (F9). Tab switches panes, F5/F6 copies/moves to the other pane"
                ))
                .clicked()
            {
                self.toggle_dual(ctx);
            }
            let tip = if can_extract {
                t!(
                    "Распаковать архив целиком: на месте, потоково или обычным способом",
                    "Unpack the whole archive: in place, streaming or the normal way"
                )
            } else {
                t!("Выделите архив", "Select an archive")
            };
            if theme::button_sized(ui, Btn::Primary, can_extract, t!("Распаковать", "Unpack"), vec2(116.0, 32.0))
                .on_hover_text(tip)
                .clicked()
            {
                self.act(Action::ExtractDialog, ctx);
            }
            if in_archive {
                let blocked = self.cannot_add(self.active);
                let tip = blocked.as_deref().unwrap_or(t!(
                    "Добавить файлы или папку в открытый архив. Можно и перетащить их сюда из Проводника",
                    "Add files or a folder to the open archive. You can also drag them here from File Explorer"
                ));
                let b = button(ui, Btn::Plain, blocked.is_none(), t!("Добавить", "Add")).on_hover_text(tip);
                egui::Popup::menu(&b).gap(4.0).show(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    if menu_item(ui, true, ic::ADD, t!("Файлы…", "Files…"), "") {
                        ui.close();
                        self.act(Action::AddFiles, ctx);
                    }
                    if menu_item(ui, true, ic::NEW_FOLDER, t!("Папку…", "Folder…"), "") {
                        ui.close();
                        self.act(Action::AddFolder, ctx);
                    }
                });
            } else {
                let tip = if can_pack {
                    t!("Добавить выделенное в архив: новый или уже готовый", "Add the selection to an archive, new or existing")
                } else {
                    t!("Выделите файлы или папки", "Select files or folders")
                };
                if button(ui, Btn::Plain, can_pack, t!("В архив", "Add to archive")).on_hover_text(tip).clicked() {
                    self.act(Action::Pack, ctx);
                }
            }
            ui.add_space(4.0);
            ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
                let g = ui.painter().layout_no_wrap(t!("Журнал", "Log").into(), egui::FontId::proportional(12.0), p.weak);
                let (rect, log) = ui.allocate_exact_size(vec2(g.size().x + 34.0, 28.0), Sense::click());
                log.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, t!("Журнал", "Log")));
                if log.hovered() {
                    ui.painter().rect_filled(rect, 6.0, p.hover);
                }
                paint_icon(ui.painter(), pos2(rect.left() + 14.0, rect.center().y), ic::JOURNAL, 13.0, p.weak);
                ui.painter().galley(pos2(rect.left() + 26.0, rect.center().y - g.size().y / 2.0), g, p.weak);
                if log
                    .on_hover_text(t!(
                        "Открыть журнал работы программы: что делалось и какие были ошибки",
                        "Open the program log: what was done and which errors occurred"
                    ))
                    .clicked()
                {
                    self.open_journal();
                }
                // Сообщение на время занимает место сведений о списке.
                let mut clear = false;
                match &self.toast {
                    Some((color, _, at, _)) if at.elapsed() > Duration::from_secs(if *color == RED { 30 } else { 8 }) => clear = true,
                    Some((color, text, _, link)) => {
                        let w = ui.available_width() - if link.is_some() { 130.0 } else { 0.0 };
                        // Рядом с «готово» стоит синяя ссылка — сам текст обычный, чтобы они не сливались.
                        let color = if *color == GOOD { p.text } else { theme::tone(ui, *color) };
                        ui.scope(|ui| {
                            ui.set_max_width(w.max(40.0));
                            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).truncate()).on_hover_text(text);
                        });
                        if let Some(dir) = link {
                            if ui.link(RichText::new(t!("Открыть папку", "Open folder")).size(12.0)).clicked() {
                                let _ = std::process::Command::new("explorer").arg(dir).spawn();
                            }
                        }
                        ctx.request_repaint_after(Duration::from_millis(500));
                    }
                    None => {}
                }
                if clear {
                    self.toast = None;
                }
                if self.toast.is_none() {
                    ui.add(egui::Label::new(RichText::new(&info).size(12.0).color(p.weak)).truncate());
                }
            });
        });
    }

    // ----------------------------------------------------------------------------- панель

    /// Шапка панели: назад/вперёд/вверх/обновить и адрес.
    fn ui_pane_header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let nav = |ui: &mut egui::Ui, enabled: bool, glyph: &str, name: &str, keys: &str| {
                icon_button(ui, enabled, glyph, 13.0, vec2(30.0, 30.0), name).on_hover_text(format!("{name} ({keys})")).clicked()
            };
            if nav(ui, !self.p().back.is_empty(), ic::BACK, t!("Назад", "Back"), "Alt+←") {
                self.go_back(ctx);
            }
            if nav(ui, !self.p().forward.is_empty(), ic::FORWARD, t!("Вперёд", "Forward"), "Alt+→") {
                self.go_forward(ctx);
            }
            if nav(ui, self.p().loc.parent().is_some(), ic::UP, t!("Вверх", "Up"), "Backspace") {
                self.go_up(ctx);
            }
            if nav(ui, true, ic::REFRESH, t!("Обновить", "Refresh"), "Ctrl+R") {
                self.refresh(ctx);
            }
            ui.add_space(6.0);
            let p = &mut self.panes[self.active];
            let field = egui::TextEdit::singleline(&mut p.address)
                .desired_width(f32::INFINITY)
                .min_size(vec2(0.0, 30.0))
                .margin(egui::Margin::symmetric(10, 4))
                .align(egui::Align2::LEFT_CENTER);
            let resp = ui.add(field);
            if p.address_focus {
                resp.request_focus();
                p.address_focus = false;
            }
            if resp.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.go_address(ctx);
                } else {
                    let a = self.p().loc.address();
                    self.pm().address = a;
                }
            } else if !resp.has_focus() {
                let a = self.p().loc.address();
                self.pm().address = a;
            }
        });
    }

    fn ui_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, is_active: bool) {
        self.ui_pane_header(ui, ctx);
        ui.add_space(4.0);
        if self.p().loc == Location::Computer {
            self.ui_computer(ui, ctx);
        } else {
            self.ui_table(ui, ctx, is_active);
        }
    }

    fn ui_computer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut open = None;
        egui::ScrollArea::vertical().id_salt(("computer", self.active)).auto_shrink([false, false]).show(ui, |ui| {
            let p = pal(ui);
            let tile = |ui: &mut egui::Ui, size: egui::Vec2, selected: bool| {
                let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                let fill = if selected {
                    p.select
                } else if resp.hovered() {
                    p.button_hover
                } else {
                    p.button
                };
                let line = if selected { p.primary } else { p.line };
                ui.painter().rect(rect, 8.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);
                (rect, resp)
            };
            // Плитки занимают ширину карточки целиком, сколько бы их ни встало в ряд.
            let gap = 8.0;
            let full = ui.available_width() - 4.0;
            let fit = |min: f32| {
                let n = ((full + gap) / (min + gap)).floor().max(1.0);
                (n as usize, (full - gap * (n - 1.0)) / n)
            };
            ui.spacing_mut().item_spacing = vec2(gap, gap);
            ui.add_space(4.0);
            ui.label(RichText::new(t!("Папки", "Folders")).font(theme::semibold(13.0)));
            let (n, w) = fit(170.0);
            for line in self.quick.clone().chunks(n) {
                ui.horizontal(|ui| {
                    for (name, path) in line {
                        let (rect, resp) = tile(ui, vec2(w, 44.0), false);
                        if let Some(t) = self.icons.icon(ctx, &folder_row(name, path.clone())) {
                            let r = egui::Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), vec2(16.0, 16.0));
                            egui::Image::new(&t).paint_at(ui, r);
                        }
                        let font = egui::FontId::proportional(13.0);
                        paint_text(ui.painter(), pos2(rect.left() + 40.0, rect.center().y), rect.width() - 48.0, name, font, p.text);
                        if resp.clicked() {
                            open = Some(Location::Folder(path.clone()));
                        }
                    }
                });
            }
            ui.add_space(8.0);
            ui.label(RichText::new(t!("Устройства и диски", "Devices and drives")).font(theme::semibold(13.0)));
            let (n, w) = fit(260.0);
            let rows: Vec<(usize, Row)> = self.p().rows.iter().cloned().enumerate().collect();
            for line in rows.chunks(n) {
                ui.horizontal(|ui| {
                    for (i, row) in line {
                        let Some((free, total, _)) = row.drive else { continue };
                        let selected = self.p().selected.contains(i);
                        let (rect, resp) = tile(ui, vec2(w, 76.0), selected);
                        if let Some(t) = self.icons.icon(ctx, row) {
                            let r = egui::Rect::from_center_size(pos2(rect.left() + 28.0, rect.center().y), vec2(24.0, 24.0));
                            egui::Image::new(&t).paint_at(ui, r);
                        }
                        let (x, inner) = (rect.left() + 54.0, rect.width() - 68.0);
                        paint_text(
                            ui.painter(),
                            pos2(x, rect.top() + 19.0),
                            inner,
                            &row.name,
                            egui::FontId::proportional(13.0),
                            p.text,
                        );
                        let bar = egui::Rect::from_min_size(pos2(x, rect.top() + 34.0), vec2(inner, 6.0));
                        drives::paint_bar(ui.painter(), bar, free, total, p);
                        let text = drives::space_text(free, total);
                        paint_text(ui.painter(), pos2(x, rect.top() + 56.0), inner, &text, egui::FontId::proportional(11.0), p.weak);
                        if resp.clicked() {
                            let p = self.pm();
                            p.selected.clear();
                            p.selected.insert(*i);
                            p.cursor = Some(*i);
                        }
                        if resp.double_clicked() {
                            open = Some(Location::Folder(row.path.clone()));
                        }
                    }
                });
            }
        });
        if let Some(loc) = open {
            self.navigate(loc, true, ctx);
        }
    }

    fn ui_table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, is_active: bool) {
        let p = self.p();
        let message = if let Some(err) = &p.error {
            Some((ic::WARNING, RichText::new(err.as_str()).color(theme::tone(ui, RED))))
        } else if (p.loading && p.rows.is_empty())
            || matches!(&p.loc, Location::Archive { file, .. } if p.session.as_ref().is_none_or(|s| &s.file != file))
        {
            Some((ic::REFRESH, RichText::new(t!("Загрузка…", "Loading…")).weak()))
        } else if p.rows.is_empty() {
            Some((ic::FOLDER, RichText::new(t!("Эта папка пуста.", "This folder is empty.")).weak()))
        } else {
            None
        };
        if let Some((glyph, text)) = message {
            ui.add_space((ui.available_height() * 0.3).min(140.0));
            ui.vertical_centered(|ui| {
                ui.label(theme::icon(glyph, 30.0).color(pal(ui).weak.gamma_multiply(0.55)));
                ui.label(text);
            });
            let bg = ui.allocate_response(ui.available_size(), Sense::click());
            #[cfg(debug_assertions)]
            {
                LIST_RECT.lock().unwrap()[self.active] = bg.rect;
            }
            self.background_menu(&bg, ctx);
            return;
        }
        let in_archive = matches!(p.loc, Location::Archive { .. });
        // В узкой панели (например, в режиме двух панелей) — компактный набор столбцов.
        let width = ui.available_width();
        let name = (SortBy::Name, t!("Имя", "Name"), Column::remainder().at_least(140.0).clip(true));
        let size = (SortBy::Size, t!("Размер", "Size"), Column::initial(76.0).at_least(50.0));
        let columns: Vec<(SortBy, &str, Column)> = match (in_archive, width) {
            (_, w) if w < 250.0 => vec![name],
            (_, w) if w < 320.0 => vec![name, size],
            (true, w) if w >= 760.0 => vec![
                name,
                size,
                (SortBy::Packed, t!("Сжатый", "Packed"), Column::initial(76.0).at_least(50.0)),
                (SortBy::Modified, t!("Изменён", "Modified"), Column::initial(108.0).at_least(60.0)),
                (SortBy::Type, t!("Тип", "Type"), Column::initial(140.0).at_least(50.0).clip(true)),
            ],
            (true, _) => vec![name, size, (SortBy::Modified, t!("Изменён", "Modified"), Column::initial(108.0).at_least(60.0))],
            (false, w) if w >= 660.0 => vec![
                name,
                (SortBy::Modified, t!("Дата изменения", "Date modified"), Column::initial(108.0).at_least(60.0)),
                (SortBy::Type, t!("Тип", "Type"), Column::initial(150.0).at_least(50.0).clip(true)),
                size,
            ],
            (false, _) => {
                vec![name, (SortBy::Modified, t!("Дата изменения", "Date modified"), Column::initial(108.0).at_least(60.0)), size]
            }
        };
        let pane_index = self.active;
        let dual = self.dual;
        let other_folder = dual && self.panes[1 - pane_index].folder().is_some();
        let other_archive = dual && matches!(self.panes[1 - pane_index].loc, Location::Archive { .. });
        let paste_ok = shell::clipboard_has_files();
        // Пустое место списка: строки таблицы рисуются поверх и перехватывают свои щелчки.
        let bg = ui.interact(ui.available_rect_before_wrap(), ui.scope_id().with(("list-bg", pane_index)), Sense::click_and_drag());
        let band_offset = self.band_scroll(ctx);
        let band_active = self.band.is_some();
        #[cfg(debug_assertions)]
        {
            LIST_RECT.lock().unwrap()[pane_index] = bg.rect;
        }
        let list_right = ui.available_rect_before_wrap().right();
        let table_id = egui::Id::unique(("table-width", self.tab_id(), pane_index, columns.len(), self.p().loc.address()));
        let resized = ctx.data_mut(|d| {
            let old: Option<f32> = d.get_temp(table_id);
            d.insert_temp(table_id, width);
            old.is_some_and(|w| (w - width).abs() > 0.5)
        });
        // Текст в ячейках не выделяется: нажатие на него — это нажатие на строку.
        ui.style_mut().interaction.selectable_labels = false;
        let pane = &mut self.panes[pane_index];
        let mut table = TableBuilder::new(ui)
            .id_salt(("table", pane_index, columns.len(), pane.loc.address()))
            .resizable(true)
            .sense(Sense::click_and_drag())
            .cell_layout(Layout::left_to_right(egui::Align::Center))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false]);
        for (by, _, c) in &columns {
            // Окно изменило ширину — столбец с именем занимает освободившееся место (или уступает его),
            // остальные остаются такими, какими их сделали.
            table = table.column(if resized && *by == SortBy::Name { c.resizable(false) } else { *c });
        }
        if let Some(r) = pane.scroll_to.take() {
            table = table.scroll_to_row(r, None);
        }
        if let Some(y) = band_offset {
            table = table.vertical_scroll_offset(y);
        }
        let mut sort_click = None;
        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        let mut double: Option<usize> = None;
        let mut menu: Option<(usize, Action)> = None;
        let mut secondary: Option<usize> = None;
        let mut drag: Option<usize> = None;
        let mut band = bg.drag_started_by(egui::PointerButton::Primary);
        let mut rename_done: Option<bool> = None;
        let sort = pane.sort;
        let rows = &pane.rows;
        let selected = &pane.selected;
        let rename = &mut pane.rename;
        let icons = &mut self.icons;
        let list = table
            .header(30.0, |mut header| {
                for (by, title, _) in &columns {
                    header.col(|ui| {
                        let p = pal(ui);
                        let sorted = sort.0 == *by;
                        let arrow = if !sorted {
                            ""
                        } else if sort.1 {
                            " ▴"
                        } else {
                            " ▾"
                        };
                        let color = if sorted { p.text } else { p.weak };
                        let text = RichText::new(format!("{title}{arrow}")).size(12.0).color(color);
                        // Нажимается вся ячейка заголовка; числа выровнены вправо — их заголовок тоже.
                        let right = matches!(by, SortBy::Size | SortBy::Packed);
                        let cell = ui.interact(ui.max_rect(), ui.scope_id().with("sort"), Sense::click());
                        let layout = if right {
                            Layout::right_to_left(egui::Align::Center)
                        } else {
                            Layout::left_to_right(egui::Align::Center)
                        };
                        ui.with_layout(layout, |ui| ui.add(egui::Label::new(text).truncate().selectable(false).sense(Sense::hover())));
                        if cell.clicked() {
                            sort_click = Some(*by);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(ROW_HEIGHT, rows.len(), |mut row| {
                    let i = row.index();
                    let r = &rows[i];
                    row.set_hovered(false);
                    // Значок и имя: за них файл перетаскивают, с остальной строки начинается поле.
                    let mut grip = egui::Rect::NOTHING;
                    for (by, _, _) in &columns {
                        // Подсветка — одна на всю строку, со скруглением; рисуется под первой ячейкой.
                        let first = *by == SortBy::Name;
                        row.col(|ui| {
                            if first {
                                paint_row(ui, list_right, selected.contains(&i), is_active || !dual, !band_active);
                            }
                            match by {
                                SortBy::Name => {
                                    let icon = match icons.icon(ui.ctx(), r) {
                                        Some(t) => ui.add(egui::Image::new(&t).fit_to_exact_size(egui::vec2(16.0, 16.0))),
                                        None => {
                                            ui.label(theme::icon(if r.kind.is_dir() { ic::FOLDER } else { ic::DOCUMENT }, 14.0).weak())
                                        }
                                    };
                                    grip = icon.rect.expand(4.0);
                                    if let Some((_, text, first)) = rename.as_mut().filter(|(ri, _, _)| *ri == i) {
                                        let resp = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
                                        if *first {
                                            resp.request_focus();
                                            *first = false;
                                        } else if resp.lost_focus() {
                                            rename_done = Some(!ui.input(|i| i.key_pressed(Key::Escape)));
                                        }
                                    } else {
                                        let mut text = RichText::new(&r.name);
                                        if r.hidden {
                                            text = text.weak();
                                        }
                                        grip |= ui.add(egui::Label::new(text).truncate().selectable(false)).rect.expand(4.0);
                                        if r.encrypted {
                                            let tip = if r.kind.is_dir() {
                                                t!("Внутри есть зашифрованные файлы", "Contains encrypted files")
                                            } else {
                                                t!("Зашифрован", "Encrypted")
                                            };
                                            ui.label(theme::icon(ic::LOCK, 11.0).weak()).on_hover_text(tip);
                                        }
                                    }
                                }
                                SortBy::Size => {
                                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                                        let show = match r.kind {
                                            Kind::Folder | Kind::Drive => None,
                                            _ => r.size,
                                        };
                                        if let Some(s) = show {
                                            ui.label(RichText::new(human(s)).weak());
                                        }
                                    });
                                }
                                SortBy::Packed => {
                                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                                        if let Some(s) = r.packed {
                                            ui.label(RichText::new(human(s)).weak());
                                        }
                                    });
                                }
                                SortBy::Modified => {
                                    if let Some(t) = r.modified {
                                        ui.label(RichText::new(fmt_time(t)).weak());
                                    }
                                }
                                SortBy::Type => {
                                    ui.add(egui::Label::new(RichText::new(icons.type_name(r)).weak()).truncate().selectable(false));
                                }
                            }
                        });
                    }
                    let resp = row.response();
                    if resp.drag_started() {
                        let from = resp.ctx.input(|i| i.pointer.press_origin());
                        let grabbed = from.is_none_or(|p| grip.x_range().contains(p.x)) || selected.contains(&i);
                        if grabbed || !resp.drag_started_by(egui::PointerButton::Primary) {
                            drag = Some(i);
                        } else {
                            band = true;
                        }
                    } else if resp.double_clicked() {
                        double = Some(i);
                    } else if resp.clicked() {
                        clicked = Some((i, resp.ctx.input(|inp| inp.modifiers)));
                    }
                    if resp.secondary_clicked() {
                        secondary = Some(i);
                    }
                    resp.context_menu(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        let dir = r.kind.is_dir();
                        let arch = matches!(r.kind, Kind::File) && r.is_archive();
                        let mut item = |ui: &mut egui::Ui, enabled: bool, glyph: &str, text: &str, keys: &str, a: Action| {
                            if menu_item(ui, enabled, glyph, text, keys) {
                                menu = Some((i, a));
                                ui.close();
                            }
                        };
                        match r.kind {
                            Kind::ArcFile | Kind::ArcFolder => {
                                item(ui, true, ic::OPEN, t!("Открыть", "Open"), "Enter", Action::Open);
                                if dir {
                                    item(
                                        ui,
                                        true,
                                        ic::NEW_TAB,
                                        t!("Открыть в новой вкладке", "Open in new tab"),
                                        "",
                                        Action::OpenInTab,
                                    );
                                }
                                menu_line(ui);
                                if dual {
                                    item(
                                        ui,
                                        other_folder,
                                        ic::TO_PANE,
                                        t!("Извлечь в соседнюю панель", "Extract to the other pane"),
                                        "F5",
                                        Action::CopyToOther,
                                    );
                                }
                                item(ui, true, ic::EXTRACT, t!("Извлечь в…", "Extract to…"), "", Action::ExtractTo);
                                item(
                                    ui,
                                    true,
                                    ic::FOLDER,
                                    t!("Извлечь рядом с архивом", "Extract next to the archive"),
                                    "",
                                    Action::ExtractHere,
                                );
                                item(
                                    ui,
                                    true,
                                    ic::ARCHIVE,
                                    t!("Распаковать весь архив…", "Unpack the whole archive…"),
                                    "",
                                    Action::ExtractDialog,
                                );
                                menu_line(ui);
                                item(ui, true, ic::LINK, t!("Копировать путь", "Copy path"), "", Action::CopyPath);
                            }
                            _ => {
                                item(
                                    ui,
                                    true,
                                    ic::OPEN,
                                    if arch {
                                        t!("Открыть в EasyZip", "Open in EasyZip")
                                    } else {
                                        t!("Открыть", "Open")
                                    },
                                    "Enter",
                                    Action::Open,
                                );
                                if dir || arch {
                                    item(
                                        ui,
                                        true,
                                        ic::NEW_TAB,
                                        t!("Открыть в новой вкладке", "Open in new tab"),
                                        "",
                                        Action::OpenInTab,
                                    );
                                }
                                if arch {
                                    item(ui, true, ic::ARCHIVE, t!("Распаковать…", "Unpack…"), "", Action::ExtractDialog);
                                    item(ui, true, ic::OPEN_WITH, t!("Открыть в Windows", "Open in Windows"), "", Action::OpenWith);
                                } else if !dir {
                                    item(ui, true, ic::OPEN_WITH, t!("Открыть с помощью…", "Open with…"), "", Action::OpenWith);
                                    if is_archive_name(&r.name) {
                                        item(ui, true, ic::ARCHIVE, t!("Открыть как архив", "Open as archive"), "", Action::Browse);
                                    }
                                }
                                let fs = matches!(r.kind, Kind::File | Kind::Folder);
                                item(ui, fs, ic::ADD, t!("Добавить в архив…", "Add to archive…"), "", Action::Pack);
                                menu_line(ui);
                                if dual {
                                    item(
                                        ui,
                                        fs && (other_folder || other_archive),
                                        ic::TO_PANE,
                                        if other_archive {
                                            t!("Добавить в архив соседней панели", "Add to the archive in the other pane")
                                        } else {
                                            t!("Копировать в соседнюю панель", "Copy to the other pane")
                                        },
                                        "F5",
                                        Action::CopyToOther,
                                    );
                                    item(
                                        ui,
                                        fs && other_folder,
                                        ic::FORWARD,
                                        t!("Переместить в соседнюю панель", "Move to the other pane"),
                                        "F6",
                                        Action::MoveToOther,
                                    );
                                    menu_line(ui);
                                }
                                item(ui, fs, ic::CUT, t!("Вырезать", "Cut"), "Ctrl+X", Action::Cut);
                                item(ui, fs, ic::COPY, t!("Копировать", "Copy"), "Ctrl+C", Action::Copy);
                                item(ui, paste_ok && dir, ic::PASTE, t!("Вставить", "Paste"), "Ctrl+V", Action::Paste);
                                menu_line(ui);
                                item(ui, fs, ic::RENAME, t!("Переименовать", "Rename"), "F2", Action::Rename);
                                item(ui, fs, ic::DELETE, t!("Удалить", "Delete"), "Delete", Action::Delete);
                                item(
                                    ui,
                                    fs,
                                    ic::CLOSE,
                                    t!("Удалить навсегда…", "Delete permanently…"),
                                    "Shift+Delete",
                                    Action::DeletePermanently,
                                );
                                menu_line(ui);
                                item(ui, true, ic::LINK, t!("Копировать путь", "Copy path"), "", Action::CopyPath);
                                item(ui, fs, ic::REVEAL, t!("Показать в Проводнике", "Show in File Explorer"), "", Action::Reveal);
                                item(ui, true, ic::PROPERTIES, t!("Свойства", "Properties"), "Alt+Enter", Action::Properties);
                            }
                        }
                    });
                });
            });
        let table_style = &ui.visuals().table;
        let list = Drawn {
            view: list.inner_rect,
            offset: list.state.unclamped_offset().y,
            stride: ROW_HEIGHT + table_style.cell_margin.sum().y + table_style.row_stroke.width,
        };
        if bg.clicked() && ctx.input(|i| i.modifiers.is_none()) && bg.interact_pointer_pos().is_some_and(|p| list.view.contains(p)) {
            // Щелчок по свободному месту снимает выделение.
            let p = self.pm();
            p.selected.clear();
            p.anchor = None;
        }
        if band {
            self.band_start(&list, ctx);
        }
        self.band_update(list, ui);
        if let Some(by) = sort_click {
            self.sort_by(by);
        }
        if let Some(ok) = rename_done {
            if ok {
                self.commit_rename(ctx);
            } else {
                self.pm().rename = None;
            }
        }
        if let Some(i) = secondary {
            let p = self.pm();
            if !p.selected.contains(&i) {
                p.selected.clear();
                p.selected.insert(i);
                p.anchor = Some(i);
            }
            p.cursor = Some(i);
        }
        if let Some(i) = drag {
            let p = self.pm();
            if !p.selected.contains(&i) {
                p.selected.clear();
                p.selected.insert(i);
                p.anchor = Some(i);
                p.cursor = Some(i);
            }
            self.drag_request = Some(pane_index);
        }
        if let Some((i, mods)) = clicked {
            if self.p().rename.as_ref().is_some_and(|(ri, _, _)| *ri != i) {
                self.commit_rename(ctx);
            }
            self.pm().click(i, mods);
        }
        if let Some(i) = double {
            self.open_row(i, ctx);
        } else if let Some((i, a)) = menu {
            let p = self.pm();
            if !p.selected.contains(&i) {
                p.selected.clear();
                p.selected.insert(i);
            }
            // «Вставить» на папке — вставка внутрь неё.
            if a == Action::Paste {
                if let Some(dir) = self.p().rows.get(i).filter(|r| r.kind == Kind::Folder).map(|r| r.path.clone()) {
                    self.paste_into(dir, ctx);
                    return;
                }
            }
            self.act(a, ctx);
        }
        self.background_menu(&bg, ctx);
    }

    /// Меню правой кнопки на пустом месте списка, как в Проводнике: действия с текущей папкой
    /// или со всем, что лежит здесь в архиве.
    fn background_menu(&mut self, bg: &egui::Response, ctx: &egui::Context) {
        if bg.secondary_clicked() {
            // Щелчок мимо файлов снимает выделение — действия относятся к самой папке.
            let p = self.pm();
            p.selected.clear();
            p.anchor = None;
        }
        let loc = self.p().loc.clone();
        let other_folder = self.dual && self.panes[1 - self.active].folder().is_some();
        let dual = self.dual;
        let can_add = self.cannot_add(self.active).is_none();
        let mut action = None;
        bg.context_menu(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let mut item = |ui: &mut egui::Ui, enabled: bool, glyph: &str, text: &str, keys: &str, a: Action| {
                if menu_item(ui, enabled, glyph, text, keys) {
                    action = Some(a);
                    ui.close();
                }
            };
            match loc {
                Location::Folder(_) => {
                    item(ui, true, ic::NEW_FOLDER, t!("Новая папка", "New folder"), "Ctrl+Shift+N", Action::NewFolder);
                    item(ui, shell::clipboard_has_files(), ic::PASTE, t!("Вставить", "Paste"), "Ctrl+V", Action::Paste);
                    menu_line(ui);
                    item(ui, true, ic::PROPERTIES, t!("Свойства папки", "Folder properties"), "", Action::Properties);
                }
                Location::Archive { .. } => {
                    item(ui, can_add, ic::ADD, t!("Добавить файлы…", "Add files…"), "", Action::AddFiles);
                    item(ui, can_add, ic::NEW_FOLDER, t!("Добавить папку…", "Add folder…"), "", Action::AddFolder);
                    let paste = can_add && shell::clipboard_has_files();
                    item(ui, paste, ic::PASTE, t!("Вставить", "Paste"), "Ctrl+V", Action::Paste);
                    menu_line(ui);
                    if dual {
                        item(
                            ui,
                            other_folder,
                            ic::TO_PANE,
                            t!("Извлечь всё отсюда в соседнюю панель", "Extract everything here to the other pane"),
                            "F5",
                            Action::CopyToOther,
                        );
                    }
                    item(ui, true, ic::EXTRACT, t!("Извлечь всё отсюда в…", "Extract everything here to…"), "", Action::ExtractTo);
                    item(
                        ui,
                        true,
                        ic::FOLDER,
                        t!("Извлечь всё отсюда рядом с архивом", "Extract everything here next to the archive"),
                        "",
                        Action::ExtractHere,
                    );
                    item(ui, true, ic::ARCHIVE, t!("Распаковать весь архив…", "Unpack the whole archive…"), "", Action::ExtractDialog);
                }
                Location::Computer => {
                    ui.close();
                }
            }
        });
        if let Some(a) = action {
            self.act(a, ctx);
        }
    }

    // ----------------------------------------------------------------------------- диалоги

    fn ui_dialogs(&mut self, ctx: &egui::Context) {
        if let Some(d) = &mut self.dialog {
            if let Some(out) = d.show(ctx) {
                let file = d.archive.clone();
                self.dialog = None;
                match out {
                    Outcome::Closed { job, changed } => {
                        let mut job = job;
                        for i in 0..2 {
                            if self.panes[i].session.as_ref().is_some_and(|s| s.file == file) {
                                if changed {
                                    self.panes[i].session = None;
                                    if matches!(self.panes[i].loc, Location::Archive { .. }) {
                                        self.in_pane(i, |app| app.refresh(ctx));
                                    }
                                } else if let Some(s) = self.panes[i].session.as_mut().filter(|s| s.job.is_none()) {
                                    s.job = job.take();
                                }
                            }
                        }
                        if changed {
                            self.refresh_folders(None, ctx);
                        }
                        if self.close_requested {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    Outcome::Finished { dest } => {
                        for i in 0..2 {
                            if self.panes[i].session.as_ref().is_some_and(|s| s.file == file) {
                                self.panes[i].session = None;
                                if i != self.active && matches!(self.panes[i].loc, Location::Archive { .. }) {
                                    let parent = file.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                                    self.in_pane(i, |app| app.navigate(Location::Folder(parent), false, ctx));
                                }
                            }
                        }
                        // Другие вкладки: архив мог исчезнуть — тогда показать папку, где он лежал.
                        if !file.exists() {
                            let parent = file.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                            for s in self.tabs.iter_mut().filter_map(|t| t.parked.as_mut()) {
                                for p in s.panes.iter_mut() {
                                    if matches!(&p.loc, Location::Archive { file: f, .. } if *f == file) {
                                        p.session = None;
                                        p.rows.clear();
                                        p.selected.clear();
                                        p.loc = Location::Folder(parent.clone());
                                    }
                                }
                            }
                        }
                        self.toast(GOOD, tf!("Архив распакован в {}", "Archive unpacked to {}", dest.display()), Some(dest.clone()));
                        if self.close_requested {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        self.navigate(Location::Folder(dest), true, ctx);
                        self.refresh_other(ctx);
                    }
                }
            }
        }

        self.ui_pack_dialogs(ctx);

        let mut submit = None;
        let mut cancel = false;
        if let Some(p) = &mut self.password {
            theme::modal(ctx, "easyzip-password").show(ctx, |ui| {
                ui.set_width(360.0);
                ui.label(RichText::new(&p.title).font(theme::semibold(15.0)));
                ui.add_space(4.0);
                if p.wrong {
                    ui.colored_label(
                        theme::tone(ui, RED),
                        t!("Неверный пароль, попробуйте ещё раз.", "Wrong password, please try again."),
                    );
                }
                if let Some((note, details)) = &p.note {
                    ui.add(egui::Label::new(RichText::new(note).weak()).truncate()).on_hover_text(details);
                    ui.add_space(4.0);
                }
                let field = egui::TextEdit::singleline(&mut p.text).password(true).desired_width(f32::INFINITY);
                let resp =
                    ui.add(field.min_size(vec2(0.0, 32.0)).margin(egui::Margin::symmetric(10, 4)).align(egui::Align2::LEFT_CENTER));
                resp.request_focus();
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, Btn::Primary, !p.text.is_empty(), "OK").clicked() || (enter && !p.text.is_empty()) {
                        submit = Some(p.text.clone());
                    }
                    if button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape))
                    {
                        cancel = true;
                    }
                });
            });
        }
        if let Some(pw) = submit {
            if let Some(p) = self.password.take() {
                self.submit_password(p.tab, p.pane, p.retry, pw, ctx);
            }
        } else if cancel {
            self.cancel_password(ctx);
        }

        let mut do_delete = false;
        let mut cancel_delete = false;
        if let Some((_, paths, permanent)) = &self.confirm_delete {
            let permanent = *permanent;
            theme::modal(ctx, "easyzip-delete").show(ctx, |ui| {
                ui.set_width(420.0);
                let what = if paths.len() == 1 {
                    format!("«{}»", paths[0].file_name().unwrap_or_default().to_string_lossy())
                } else {
                    easyzip::util::plural(paths.len() as u64, t!("элемент", "item"), t!("элемента", "items"), t!("элементов", "items"))
                };
                if permanent {
                    ui.label(
                        RichText::new(tf!("Удалить навсегда {what}?", "Permanently delete {what}?"))
                            .font(theme::semibold(15.0))
                            .color(theme::tone(ui, RED)),
                    );
                    ui.add_space(4.0);
                    if paths.len() > 1 {
                        for p in paths.iter().take(6) {
                            ui.add(egui::Label::new(format!("• {}", p.file_name().unwrap_or_default().to_string_lossy())).truncate());
                        }
                        if paths.len() > 6 {
                            ui.label(tf!("… и ещё {}", "… and {} more", paths.len() - 6));
                        }
                        ui.add_space(4.0);
                    }
                    ui.label(t!(
                        "Файлы не попадут в корзину — восстановить их будет нельзя.",
                        "The files will not go to the Recycle Bin and cannot be restored."
                    ));
                } else {
                    ui.label(
                        RichText::new(tf!("Переместить в корзину {what}?", "Move {what} to the Recycle Bin?"))
                            .font(theme::semibold(15.0)),
                    );
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if permanent {
                        t!("Удалить навсегда", "Delete permanently")
                    } else {
                        t!("Удалить", "Delete")
                    };
                    if button(ui, Btn::Danger, true, label).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        do_delete = true;
                    }
                    if button(ui, Btn::Plain, true, t!("Отмена", "Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape))
                    {
                        cancel_delete = true;
                    }
                });
            });
        }
        if do_delete {
            self.delete(ctx);
        } else if cancel_delete {
            self.confirm_delete = None;
        }
    }

    fn submit_password(&mut self, tab: u64, pane: usize, retry: Retry, pw: String, ctx: &egui::Context) {
        let submit = |app: &mut App| match retry {
            Retry::Open { file, inner } => app.open_archive(file, inner, Some(pw), ctx),
            Retry::Extract { sel, dest, then } => {
                if let Some(s) = app.pm().session.as_mut() {
                    s.password = Some(pw);
                }
                app.extract(sel, dest, then, ctx);
            }
            Retry::Drop { sel, place } => app.check_drop_password(sel, place, pw, ctx),
            Retry::Add(mut req) => {
                req.opts.password = Some(pw);
                app.start_add(req, ctx);
            }
        };
        self.in_tab(tab, |app| app.in_pane(pane, submit));
    }
}

/// Подсветка строки списка: выделение (в неактивной панели — серое) или строка под курсором.
fn paint_row(ui: &egui::Ui, right: f32, selected: bool, active: bool, hover: bool) {
    let p = pal(ui);
    let cell = ui.max_rect();
    let rect = egui::Rect::from_min_max(pos2(cell.left() - 8.0, cell.top() + 1.0), pos2(right, cell.bottom() - 1.0));
    let fill = match (selected, active) {
        (true, true) => p.select,
        (true, false) => p.select_dim,
        _ if hover && ui.rect_contains_pointer(rect) => p.hover,
        _ => return,
    };
    // Ячейка обрезает рисование по своей ширине — строке нужна вся ширина списка.
    let mut painter = ui.painter().clone();
    let clip = ui.clip_rect();
    painter.set_clip_rect(egui::Rect::from_x_y_ranges(rect.x_range(), clip.y_range()));
    painter.rect_filled(rect, 6.0, fill);
}

impl eframe::App for App {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        theme::clear_color(visuals)
    }

    /// Для проверки интерфейса: щелчки из сценария подаются во ввод egui (мышь системы не трогается).
    #[cfg(debug_assertions)]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let mut q = SYNTH.lock().unwrap();
        if let Some(batch) = q.pop_front() {
            // Окно могло открыться под настоящей мышью: её события не должны сбить проверочный щелчок.
            raw.events.retain(|e| {
                use egui::Event::{MouseMoved, PointerButton, PointerGone, PointerMoved};
                let real = matches!(e, PointerMoved(_) | PointerGone | PointerButton { .. } | MouseMoved(_));
                if real {
                    eprintln!("real mouse ignored: {e:?}");
                }
                !real
            });
            raw.events.extend(batch);
        }
        if !q.is_empty() {
            ctx.request_repaint();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.hwnd == 0 {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = frame.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    self.hwnd = w.hwnd.get();
                }
            }
        }
        self.poll_tasks(&ctx);
        self.keep_in_front(&ctx);
        self.sweep_temps(&ctx);
        self.poll_update(&ctx);
        self.sync_drives();

        // «Броски» в окно ловит свой приёмник (из Проводника — открыть брошенное);
        // через winit они приходят, только если свой приёмник не удалось поставить.
        self.ensure_drop_target(&ctx);
        self.sync_drop_shared(&ctx);
        self.handle_drops(&ctx);
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.on_drop(dropped, &ctx);
        }

        let title = format!("{} — EasyZip", self.p().loc.title());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        // Закрытие окна во время распаковки или добавления: сначала аккуратно останавливаемся.
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.adding.is_empty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_requested = true;
                for t in self.tasks.iter().filter(|t| t.cancellable) {
                    t.ctx.cancel.store(true, Ordering::Relaxed);
                }
            }
            if let Some(d) = &mut self.dialog {
                if d.running() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.close_requested = true;
                    d.request_stop();
                }
            }
        }

        self.keyboard(&ctx);
        #[cfg(debug_assertions)]
        run_test_script(self, &ctx);

        theme::backdrop(ui, TITLE_H);
        // Границы столбцов и дерева, когда их тянут мышью: спокойная линия вместо чёрной.
        let p = pal(ui);
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.hovered.fg_stroke = Stroke::new(1.0, p.weak.gamma_multiply(0.45));
        widgets.active.fg_stroke = Stroke::new(1.5, p.primary);
        let bare = |l: i8, r: i8, t: i8, b: i8| egui::Frame::NONE.inner_margin(egui::Margin { left: l, right: r, top: t, bottom: b });
        egui::Panel::top("tabs")
            .exact_size(TITLE_H)
            .frame(egui::Frame::NONE)
            .show_separator_line(false)
            .show(ui, |ui| self.ui_titlebar(ui, &ctx));
        egui::Panel::bottom("status")
            .exact_size(50.0)
            .frame(bare(10, 10, 8, 10))
            .show_separator_line(false)
            .show(ui, |ui| self.ui_status(ui, &ctx));
        if self.tasks.iter().any(|t| !t.title.is_empty()) {
            egui::Panel::bottom("progress")
                .exact_size(40.0)
                .frame(bare(16, 10, 6, 0))
                .show_separator_line(false)
                .show(ui, |ui| self.ui_task_progress(ui, &ctx));
        }
        egui::Panel::left("places")
            .resizable(true)
            .default_size(248.0)
            .min_size(150.0)
            .frame(bare(6, 6, 8, 0))
            .show_separator_line(false)
            .show(ui, |ui| self.ui_places(ui, &ctx));
        egui::CentralPanel::no_frame().frame(bare(2, 8, 6, 0)).show(ui, |ui| {
            let p = pal(ui);
            let full = ui.available_rect_before_wrap();
            let n = if self.dual { 2 } else { 1 };
            let gap = 8.0;
            let w = (full.width() - gap * (n as f32 - 1.0)) / n as f32;
            let press = ctx.input(|i| if i.pointer.any_pressed() { i.pointer.interact_pos() } else { None });
            let mut activate = None;
            for i in 0..n {
                let rect = egui::Rect::from_min_size(full.min + vec2(i as f32 * (w + gap), 0.0), vec2(w, full.height()));
                self.panes[i].rect = rect;
                if press.is_some_and(|p| rect.contains(p)) {
                    activate = Some(i);
                }
                let is_active = i == self.active;
                let line = if n == 2 && is_active { Stroke::new(1.5, p.primary) } else { Stroke::new(1.0, p.line) };
                ui.painter().rect(rect, 8.0, p.card, line, StrokeKind::Inside);
                let inner = rect.shrink2(vec2(8.0, 7.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner).id_salt(("pane", self.tab_id(), i)), |ui| {
                    ui.set_clip_rect(rect.shrink(2.0).intersect(ui.clip_rect()));
                    self.in_pane(i, |app| app.ui_pane(ui, &ctx, is_active));
                });
            }
            if let Some(i) = activate {
                self.active = i;
            }
        });
        self.ui_dialogs(&ctx);

        // Перетаскивание наружу — после отрисовки кадра (Windows ведёт его сама до «броска»).
        if let Some(pane) = self.drag_request.take() {
            // В проверках кнопка мыши не нажата: Windows «бросила» бы файлы туда, где стоит курсор.
            if cfg!(debug_assertions) && std::env::var_os("EASYZIP_TEST_SCRIPT").is_some() {
                eprintln!("drag from pane {pane}: {} selected", self.panes[pane].selected.len());
            } else {
                self.start_drag(pane, &ctx);
            }
        }

        if !self.tasks.is_empty()
            || self.dialog.is_some()
            || cfg!(debug_assertions) && std::env::var_os("EASYZIP_TEST_SCRIPT").is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

/// Сценарий для автоматической проверки интерфейса (только в отладочной сборке):
/// `EASYZIP_TEST_SCRIPT="open:Имя;selectall;extract_here;..."`. Шаги выполняются, когда
/// программа ничем не занята.
#[cfg(debug_assertions)]
pub(super) fn run_test_script(app: &mut App, ctx: &egui::Context) {
    use std::sync::OnceLock;
    static STEPS: OnceLock<std::sync::Mutex<std::collections::VecDeque<String>>> = OnceLock::new();
    let steps = STEPS.get_or_init(|| {
        let s = std::env::var("EASYZIP_TEST_SCRIPT").unwrap_or_default();
        std::sync::Mutex::new(s.split(';').filter(|x| !x.is_empty()).map(str::to_string).collect())
    });
    let idle = app.tasks.is_empty() && !app.panes.iter().any(|p| p.loading) && app.dialog.as_ref().is_none_or(|d| !d.running());
    // Шаг, который начинается с «!», не ждёт окончания операции.
    let urgent = steps.lock().unwrap().front().is_some_and(|s| s.starts_with('!'));
    if !(idle || urgent) || app.hwnd == 0 || !SYNTH.lock().unwrap().is_empty() {
        return;
    }
    if PAUSE.lock().unwrap().is_some_and(|t| Instant::now() < t) {
        return;
    }
    let Some(step) = steps.lock().unwrap().pop_front() else { return };
    let step = step.trim_start_matches('!').to_string();
    eprintln!("script: {step}");
    let mut pending_release: Vec<PathBuf> = Vec::new();
    let mut pending_after: Vec<(PathBuf, bool, u32)> = Vec::new();
    let (cmd, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
    let find = |app: &App, name: &str| app.p().rows.iter().position(|r| r.name == name);
    match cmd {
        "select" => {
            if let Some(i) = find(app, arg) {
                let p = app.pm();
                p.selected = [i].into();
                p.cursor = Some(i);
                p.anchor = Some(i);
            }
        }
        "add" => {
            if let Some(i) = find(app, arg) {
                app.pm().selected.insert(i);
            }
        }
        "open" => {
            if let Some(i) = find(app, arg) {
                app.pm().selected = [i].into();
                app.open_row(i, ctx);
            }
        }
        "selectall" => {
            let n = app.p().rows.len();
            app.pm().selected = (0..n).collect();
        }
        "up" => app.go_up(ctx),
        "back" => app.go_back(ctx),
        "pane" => app.active = arg.parse().unwrap_or(0),
        "dual" => app.toggle_dual(ctx),
        "tab_new" => app.new_tab(Location::Computer, false, ctx),
        // Извлечь рядом и сразу уйти в новую вкладку: результат придёт уже в фоновую.
        "extract_bg" => {
            app.act(Action::ExtractHere, ctx);
            app.new_tab(Location::Computer, false, ctx);
        }
        "tab_open" => {
            if let Some(i) = find(app, arg) {
                let row = app.p().rows[i].clone();
                app.open_in_tab(&row, ctx);
            }
        }
        "tab" => app.show_tab(arg.parse().unwrap_or(0), ctx),
        "tab_close" => app.close_tab(arg.parse().unwrap_or(app.tab), ctx),
        // Вид окна: glass, light или dark (без сохранения).
        "look" => {
            if let Some((l, _)) = theme::Look::ALL.into_iter().find(|(_, key)| *key == arg) {
                theme::set_look(ctx, app.hwnd, app.alpha, l);
            }
        }
        "hidden" => app.toggle_hidden(ctx),
        "menu" => app.test_menu = true,
        // Раскрыть (или свернуть) ветку дерева: «номер ветки|папка».
        "tree" => {
            if let Some((root, path)) = arg.split_once('|') {
                app.toggle_node(root.parse().unwrap_or(0), std::path::Path::new(path), ctx);
            }
        }
        // Левый щелчок в точке окна (отрицательные x и y — от правого и нижнего края).
        "click" | "mclick" => {
            let xy: Vec<f32> = arg.split(',').filter_map(|v| v.parse().ok()).collect();
            let r = ctx.content_rect();
            let at = |v: f32, max: f32| if v < 0.0 { max + v } else { v };
            let pos = pos2(at(xy[0], r.right()), at(xy[1], r.bottom()));
            let button = if cmd == "click" { egui::PointerButton::Primary } else { egui::PointerButton::Middle };
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE };
            let mut q = SYNTH.lock().unwrap();
            q.extend([vec![egui::Event::PointerMoved(pos)], vec![press(true)], vec![press(false)], vec![], vec![]]);
            ctx.request_repaint();
        }
        // Протянуть левой кнопкой: «drag:x1,y1,x2,y2» (например, край бокового меню).
        "drag" => {
            let v: Vec<f32> = arg.split(',').filter_map(|v| v.parse().ok()).collect();
            let (from, to) = (pos2(v[0], v[1]), pos2(v[2], v[3]));
            let press = |pos, pressed| {
                let (button, modifiers) = (egui::PointerButton::Primary, egui::Modifiers::NONE);
                vec![egui::Event::PointerButton { pos, button, pressed, modifiers }]
            };
            let go = |pos| vec![egui::Event::PointerMoved(pos)];
            let steps = [go(from), vec![], press(from, true), go(from.lerp(to, 0.5)), go(to), vec![], press(to, false), vec![]];
            SYNTH.lock().unwrap().extend(steps);
            ctx.request_repaint();
        }
        // Выделение полем: «band:x1,y1,x2,y2|клавиши|сколько кадров держать». x — от левого края списка
        // (отрицательный — от правого), y — от верха первой строки, с 5000 — от нижнего края списка.
        // Клавиши: ctrl, shift — держать с начала; esc — нажать в конце; right — тянуть правой кнопкой.
        "band" => {
            let mut parts = arg.split('|');
            let v: Vec<f32> = parts.next().unwrap().split(',').filter_map(|v| v.parse().ok()).collect();
            let (keys, hold) = (parts.next().unwrap_or(""), parts.next().and_then(|v| v.parse().ok()).unwrap_or(1));
            let r = LIST_RECT.lock().unwrap()[app.active];
            let at = |x: f32, y: f32| {
                let x = if x < 0.0 { r.right() + x } else { r.left() + x };
                pos2(x, if y >= 5000.0 { r.bottom() + y - 5000.0 } else { r.top() + 31.0 + y })
            };
            let (from, to) = (at(v[0], v[1]), at(v[2], v[3]));
            let modifiers = match keys {
                "ctrl" => egui::Modifiers { ctrl: true, command: true, ..Default::default() },
                "shift" => egui::Modifiers::SHIFT,
                _ => egui::Modifiers::NONE,
            };
            let button = if keys == "right" { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
            let press = |pos, pressed| vec![egui::Event::PointerButton { pos, button, pressed, modifiers }];
            let go = |pos| vec![egui::Event::PointerMoved(pos)];
            let mut steps = vec![vec![egui::Event::ModifiersChanged(modifiers)], go(from), vec![], press(from, true)];
            steps.extend([go(from.lerp(to, 0.5)), go(to)]);
            steps.extend(vec![vec![]; hold]);
            if keys == "esc" {
                let key = |pressed| egui::Event::Key { key: Key::Escape, physical_key: None, pressed, repeat: false, modifiers };
                steps.extend([vec![key(true)], vec![key(false)], go(to + vec2(0.0, 1.0))]);
            }
            steps.extend([press(to, false), vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)], vec![]]);
            SYNTH.lock().unwrap().extend(steps);
            ctx.request_repaint();
        }
        "sel" => {
            let p = app.p();
            let names: Vec<&str> = p.selected.iter().map(|&i| p.rows[i].name.as_str()).collect();
            eprintln!("sel {arg}: {names:?} anchor={:?} cursor={:?} band={}", p.anchor, p.cursor, app.band.is_some());
        }
        // Клавиша: «key:ctrl+T», «key:ctrl+shift+Tab».
        "key" => {
            let mut modifiers = egui::Modifiers::NONE;
            let mut key = Key::Escape;
            for part in arg.split('+') {
                match part {
                    "ctrl" => modifiers |= egui::Modifiers { ctrl: true, command: true, ..Default::default() },
                    "shift" => modifiers |= egui::Modifiers::SHIFT,
                    "alt" => modifiers |= egui::Modifiers::ALT,
                    k => key = Key::from_name(k).unwrap(),
                }
            }
            let press = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
            SYNTH.lock().unwrap().extend([
                vec![egui::Event::ModifiersChanged(modifiers), press(true)],
                vec![press(false), egui::Event::ModifiersChanged(egui::Modifiers::NONE)],
                vec![],
            ]);
            ctx.request_repaint();
        }
        "size" => {
            let (w, h) = arg.split_once(',').unwrap();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w.parse().unwrap(), h.parse().unwrap())));
        }
        // Нажать кнопку окна: 0 — свернуть, 1 — развернуть, 2 — закрыть.
        "caption" => super::chrome::probe_press(app.hwnd, arg.parse().unwrap_or(0)),
        "maximize" => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(arg != "0")),
        // Что Windows видит в точке окна (x,y в точках egui): 1 — содержимое, 2 — заголовок…
        "hit" => {
            let xy: Vec<f32> = arg.split(',').filter_map(|v| v.parse().ok()).collect();
            let k = ctx.pixels_per_point();
            let w = ctx.content_rect().width();
            // Отрицательный x — от правого края.
            let x = if xy[0] < 0.0 { w + xy[0] } else { xy[0] };
            eprintln!("hit {arg}: {}", super::chrome::probe_hit(app.hwnd, (x * k) as i32, (xy[1] * k) as i32));
        }
        "transfer" => app.act(Action::CopyToOther, ctx),
        "move" => app.act(Action::MoveToOther, ctx),
        "extract_here" => app.act(Action::ExtractHere, ctx),
        "extract_to" => app.act(Action::ExtractTo, ctx),
        "extract_dialog" => app.act(Action::ExtractDialog, ctx),
        "dialog_start" => {
            if let Some(d) = &mut app.dialog {
                d.debug_start(ctx, arg);
            }
        }
        "newfolder" => app.act(Action::NewFolder, ctx),
        "rename" => {
            if let Some((ri, _, _)) = app.pm().rename.take() {
                app.pm().rename = Some((ri, arg.to_string(), false));
                app.commit_rename(ctx);
            }
        }
        "delete" => {
            app.act(Action::Delete, ctx);
            app.delete(ctx);
        }
        // Удалить навсегда: открыть подтверждение (dump покажет его), затем «yes» или «no».
        "delete_perm" => {
            app.act(Action::DeletePermanently, ctx);
            if let Some((_, paths, permanent)) = &app.confirm_delete {
                eprintln!("confirm: permanent={permanent} n={}", paths.len());
            }
        }
        "yes" => app.delete(ctx),
        "no" => app.confirm_delete = None,
        "cancel_password" => app.cancel_password(ctx),
        // Проверка записи сбоев в журнал.
        "panic" => panic!("проверочный сбой из сценария"),
        "journal_path" => eprintln!("journal: {}", easyzip::journal::path().map(|p| p.display().to_string()).unwrap_or_default()),
        "temps" => app.temps.debug_dump(),
        // Подождать, не останавливая окно (в отличие от «wait»).
        "pause" => *PAUSE.lock().unwrap() = Some(Instant::now() + Duration::from_millis(arg.parse().unwrap_or(1000))),
        "goto" => {
            app.pm().address = arg.to_string();
            app.go_address(ctx);
        }
        "password" => {
            if let Some(p) = app.password.take() {
                app.submit_password(p.tab, p.pane, p.retry, arg.to_string(), ctx);
            }
            match &app.password {
                Some(p) => eprintln!("password prompt: wrong={} {} note={:?}", p.wrong, p.title, p.note),
                None => eprintln!("password accepted"),
            }
        }
        // Проверка перетаскивания без мыши. Сначала объект данных опрашивается так, как это делает
        // Проводник при «броске» (с диска — список файлов; из архива — виртуальные файлы,
        // которые пишутся во временную папку и печатаются). Затем, если указана панель («1», с
        // Ctrl — «1c»), выполняется «бросок» в её середину через свой приёмник.
        "probe_drag" | "probe_hdrop" | "probe_vrev" => {
            let pane = app.active;
            let from_archive = matches!(app.p().loc, Location::Archive { .. });
            let files = match app.p().loc.clone() {
                Location::Folder(_) => super::dnd::probe_files(&app.p().selected_paths()),
                Location::Archive { .. } => {
                    let sel = app.p().archive_selection().unwrap();
                    let pw = app.drag_password();
                    let dest = app.temps.reserve(false);
                    let out = app.temps.reserve(true);
                    let hwnd = app.hwnd;
                    let job = app.pm().session.as_mut().unwrap().job.take().unwrap();
                    let (job, r) = if cmd == "probe_hdrop" {
                        super::dnd::probe_hdrop(hwnd, job, sel, dest.clone(), pw)
                    } else {
                        super::dnd::probe_virtual(hwnd, job, sel, dest.clone(), pw, &out, cmd == "probe_vrev")
                    };
                    app.pm().session.as_mut().unwrap().job = job;
                    // Как после настоящего перетаскивания: «бросок» состоялся (или отменён — «probe_hdrop:cancel»).
                    let used = dest.exists();
                    pending_release.push(out);
                    pending_after.push((dest, used, if arg == "cancel" { 0 } else { 1 }));
                    r
                }
                Location::Computer => Err("нечего тащить".into()),
            };
            match files {
                Ok(files) => {
                    for f in &files {
                        let sha = std::fs::read(f).ok().map(|b| {
                            use sha2::Digest;
                            sha2::Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect::<String>()
                        });
                        eprintln!("drag: {} exists={} sha={}", f.display(), f.exists(), sha.unwrap_or_default());
                    }
                }
                Err(e) => eprintln!("drag error: {e}"),
            }
            let (target, copy) = (arg.trim_end_matches('c'), arg.ends_with('c'));
            if let (Ok(target), Some(t)) = (target.parse::<usize>(), app.drop_target.clone()) {
                app.sync_drop_shared(ctx);
                let c = app.panes[target].rect.center() * ctx.pixels_per_point();
                app.drop_shared.lock().unwrap().internal = Some((pane, from_archive));
                let effect = super::dnd::probe_drop(&t, app.hwnd, (c.x as i32, c.y as i32), copy);
                app.drop_shared.lock().unwrap().internal = None;
                eprintln!("drop effect: {effect}");
                app.handle_drops(ctx);
            }
        }
        // «Бросок» выбранного из архива в папку настоящим приёмником оболочки Windows.
        // «probe_explorer» — тем же приёмником, но в процессе Проводника.
        "probe_shell" | "probe_explorer" => {
            let sel = app.p().archive_selection().unwrap();
            let pw = app.drag_password();
            let dest = app.temps.reserve(false);
            pending_release.push(dest.clone());
            let hwnd = app.hwnd;
            let job = app.pm().session.as_mut().unwrap().job.take().unwrap();
            let dir = std::path::Path::new(arg);
            let (job, landing, folder, r) =
                super::dnd::probe_shell_drop(hwnd, job, sel.clone(), dest, pw, dir, cmd == "probe_explorer");
            app.pm().session.as_mut().unwrap().job = job;
            match r {
                Ok(s) => eprintln!("shell drop: {s}"),
                Err(e) => eprintln!("shell drop error: {e}"),
            }
            if let Some(l) = landing {
                app.drop_locked(sel, l);
            } else if let Some(dir) = folder {
                app.drop_own(sel, dir, ctx);
            }
        }
        // Куда распаковал бы EasyZip: «landing:окно|имя из подсказки Проводника».
        "landing" => {
            let (window, name) = arg.split_once('|').unwrap();
            eprintln!("landing: {name:?} -> {:?}", super::landing::probe(window.parse().unwrap(), name));
        }
        "password_cancel" => app.cancel_password(ctx),
        // Настоящий DoDragDrop: кнопка мыши не нажата, так что «бросок» происходит сразу. Только для
        // архива под неизвестным паролем — тогда файлы никому не отдаются, где бы ни была мышь.
        "real_drag" => {
            assert!(app.drag_password().needed && app.drag_password().known.is_none());
            app.start_drag(app.active, ctx);
            eprintln!("real drag: returned, password asked={}", app.password.is_some());
        }
        "wait" => std::thread::sleep(Duration::from_millis(arg.parse().unwrap_or(500))),
        // Правый (rclick) или левый (lclick) щелчок через ввод egui: «bg» — пустое место внизу
        // списка активной панели, число — строка с этим номером.
        "rclick" | "lclick" => {
            let r = LIST_RECT.lock().unwrap()[app.active];
            if !r.is_positive() {
                // Список ещё ни разу не нарисован — повторить шаг в следующем кадре.
                steps.lock().unwrap().push_front(step.clone());
                ctx.request_repaint();
                return;
            }
            let pos = match arg.parse::<usize>() {
                Ok(n) => egui::pos2(r.left() + 60.0, r.top() + 31.0 + (n as f32 + 0.5) * super::ROW_HEIGHT),
                Err(_) => egui::pos2(r.center().x, r.bottom() - 20.0),
            };
            let button = if cmd == "rclick" { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE };
            let mut q = SYNTH.lock().unwrap();
            q.push_back(vec![egui::Event::PointerMoved(pos)]);
            q.push_back(vec![press(true)]);
            q.push_back(vec![press(false)]);
            q.push_back(vec![]);
            eprintln!("click: {cmd} at {pos:?}");
            ctx.request_repaint();
        }
        "dump" => {
            for (i, p) in app.panes.iter().enumerate() {
                if i == app.active {
                    for r in &p.rows {
                        eprintln!("row: {} | {:?} | {:?}{}", r.name, r.kind, r.size, if r.encrypted { " | encrypted" } else { "" });
                    }
                }
                eprintln!("pane{i}: {}{}", p.loc.address(), if i == app.active { " *" } else { "" });
            }
            eprintln!("loc: {}", app.p().loc.address());
            eprintln!("list from x={}", app.panes[0].rect.left());
            for d in &app.drives {
                eprintln!("drive: {} | {}", d.name, drives::space_text(d.free, d.total));
            }
            eprintln!("tabs: {} current={}", app.tabs.len(), app.tab);
            if let Some((_, t, _, _)) = &app.toast {
                eprintln!("toast: {t}");
            }
            if let Some(p) = &app.password {
                eprintln!("password prompt: wrong={} {} note={:?}", p.wrong, p.title, p.note);
            }
            for e in &app.exists {
                eprintln!("exists: {}", e.names.join(", "));
            }
            if let Some(d) = &app.pack {
                eprintln!("pack: {} problem={:?}", d.target().display(), d.problem());
            }
            let blocked = app.cannot_add(app.active);
            eprintln!("can add: {}", blocked.as_deref().unwrap_or("yes"));
        }
        // Добавление в открытый архив (пути через «|») и «бросок» файлов из Проводника.
        "add_here" => app.add_here(arg.split('|').map(PathBuf::from).collect(), ctx),
        "drop_files" => app.drop_external(arg.split('|').map(PathBuf::from).collect(), ctx),
        "exists" => {
            use easyzip::add::Existing;
            let answer = match arg {
                "replace" => Existing::Replace,
                "skip" => Existing::Skip,
                _ => Existing::Ask,
            };
            app.answer_exists(answer, ctx);
        }
        // Окно «Добавить в архив»; «pack_set:имя|номер формата|пароль», затем «pack_ok».
        "pack" => app.act(Action::Pack, ctx),
        "pack_set" => {
            let v: Vec<&str> = arg.split('|').collect();
            if let Some(d) = &mut app.pack {
                d.name = v[0].into();
                d.format = v[1].parse().unwrap();
                d.password = v[2].into();
            }
        }
        "pack_ok" => app.submit_pack(ctx),
        "stop_tasks" => app.tasks.iter().for_each(|t| t.ctx.cancel.store(true, Ordering::Relaxed)),
        // Щёлкнуть по кнопке обновления; напечатать, что с обновлением; проверить из меню.
        "update_click" => {
            let pos = app.updater.button.center();
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            SYNTH.lock().unwrap().extend([vec![egui::Event::PointerMoved(pos)], vec![press(true)], vec![press(false)], vec![]]);
        }
        "update_dump" => eprintln!("update: {}", app.updater.debug_state()),
        "update_check" => app.updater.check_now(ctx),
        "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        _ => eprintln!("script: неизвестный шаг {step}"),
    }
    for d in pending_release {
        app.temps.release(&d);
    }
    for (d, used, effect) in pending_after {
        app.after_archive_drag(&d, used, effect);
    }
}

#[cfg(debug_assertions)]
static PAUSE: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
#[cfg(debug_assertions)]
static SYNTH: std::sync::Mutex<std::collections::VecDeque<Vec<egui::Event>>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
#[cfg(debug_assertions)]
static LIST_RECT: std::sync::Mutex<[egui::Rect; 2]> = std::sync::Mutex::new([egui::Rect::NOTHING; 2]);
