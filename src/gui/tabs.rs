//! Вкладки: у каждой свои одна или две панели. На экране — одна, состояние остальных отложено.
//! Здесь же полоса вкладок, которая заменяет заголовок окна.

use std::path::PathBuf;

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Stroke, pos2, vec2};

use super::model::{Kind, Location, Row};
use super::theme::{self, Look, ic, menu_item, menu_line, paint_icon, paint_text, pal};
use super::{AMBER, App, Pane, chrome, update};

pub const TITLE_H: f32 = 40.0;
const TAB_W: f32 = 190.0;
const TAB_MIN: f32 = 84.0;
const CAPTION_W: f32 = 46.0;

/// Панели вкладки, которая сейчас не на экране.
pub struct TabState {
    pub panes: [Pane; 2],
    pub active: usize,
    pub dual: bool,
}

pub struct Tab {
    pub id: u64,
    /// `None` — вкладка на экране: её панели лежат прямо в `App`.
    pub parked: Option<TabState>,
}

/// Значок и цвет места, открытого во вкладке.
fn place_icon(loc: &Location, p: &theme::Palette) -> (&'static str, Color32) {
    match loc {
        Location::Computer => (ic::COMPUTER, p.blue),
        Location::Folder(_) => (ic::FOLDER, p.yellow),
        Location::Archive { .. } => (ic::ARCHIVE, p.accent),
    }
}

/// Все панели всех вкладок.
pub fn all_panes<'a>(panes: &'a mut [Pane; 2], tabs: &'a mut [Tab]) -> impl Iterator<Item = &'a mut Pane> {
    panes.iter_mut().chain(tabs.iter_mut().filter_map(|t| t.parked.as_mut()).flat_map(|s| s.panes.iter_mut()))
}

impl App {
    pub(super) fn tab_id(&self) -> u64 {
        self.tabs[self.tab].id
    }

    fn tab_loc(&self, i: usize) -> &Location {
        match &self.tabs[i].parked {
            Some(s) => &s.panes[s.active].loc,
            None => &self.p().loc,
        }
    }

    /// Поменять вкладку на экране, не трогая её содержимое.
    fn swap_tab(&mut self, i: usize) {
        let Some(s) = self.tabs[i].parked.take() else { return };
        let old = TabState {
            panes: std::mem::replace(&mut self.panes, s.panes),
            active: std::mem::replace(&mut self.active, s.active),
            dual: std::mem::replace(&mut self.dual, s.dual),
        };
        self.tabs[self.tab].parked = Some(old);
        self.tab = i;
    }

    /// Выполнить действие во вкладке, как будто она на экране. `None` — такой вкладки уже нет.
    pub(super) fn in_tab<R>(&mut self, id: u64, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        let i = self.tabs.iter().position(|t| t.id == id)?;
        let shown = self.tab;
        self.swap_tab(i);
        let r = f(self);
        self.swap_tab(shown);
        Some(r)
    }

    pub(super) fn show_tab(&mut self, i: usize, ctx: &egui::Context) {
        if i == self.tab || i >= self.tabs.len() {
            return;
        }
        self.pm().rename = None;
        self.swap_tab(i);
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        // Пока вкладка была в стороне, папки могли измениться, а архив — закрыться.
        for k in 0..if self.dual { 2 } else { 1 } {
            let p = &self.panes[k];
            match &p.loc {
                Location::Folder(_) => self.in_pane(k, |app| {
                    let keep = app.p().selection().iter().map(|r| r.name.clone()).collect();
                    app.pm().pending_select = keep;
                    app.load(ctx);
                }),
                Location::Archive { file, .. } if p.session.as_ref().is_none_or(|s| &s.file != file) => {
                    let opening = self.tasks.iter().any(|t| t.tab == self.tabs[self.tab].id && t.opening);
                    if !opening {
                        self.in_pane(k, |app| app.load(ctx));
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn show_tab_id(&mut self, id: u64, ctx: &egui::Context) {
        if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
            self.show_tab(i, ctx);
        }
    }

    /// Новая вкладка (в конце или сразу за текущей) — и перейти в неё.
    pub(super) fn new_tab(&mut self, loc: Location, next: bool, ctx: &egui::Context) {
        let at = if next { self.tab + 1 } else { self.tabs.len() };
        self.next_tab += 1;
        let parked = Some(TabState { panes: [Pane::new(), Pane::new()], active: 0, dual: false });
        self.tabs.insert(at, Tab { id: self.next_tab, parked });
        self.show_tab(at, ctx);
        self.in_pane(1, |app| app.navigate(Location::Computer, false, ctx));
        self.navigate(loc, false, ctx);
    }

    /// Открыть папку, диск или архив из строки списка в новой вкладке.
    pub(super) fn open_in_tab(&mut self, row: &Row, ctx: &egui::Context) {
        match row.kind {
            Kind::Folder | Kind::Drive => self.new_tab(Location::Folder(row.path.clone()), true, ctx),
            Kind::File | Kind::ArcFolder => {
                let password = self.p().session.as_ref().filter(|s| s.file == row.path).and_then(|s| s.password.clone());
                // «Назад» из архива ведёт в его папку; временная папка вложенного архива не показывается.
                let near = row.path.parent().filter(|_| !self.temps.contains(&row.path)).map(PathBuf::from);
                self.new_tab(near.map_or(Location::Computer, Location::Folder), true, ctx);
                self.open_archive(row.path.clone(), row.inner.clone(), password, ctx);
            }
            Kind::ArcFile => {}
        }
    }

    pub(super) fn close_tab(&mut self, i: usize, ctx: &egui::Context) {
        if self.tabs.len() < 2 || i >= self.tabs.len() {
            return;
        }
        let id = self.tabs[i].id;
        if self.tasks.iter().any(|t| t.tab == id && !t.title.is_empty() && !t.opening) {
            self.toast(
                AMBER,
                t!(
                    "Во вкладке идёт операция — дождитесь её окончания или отмените",
                    "An operation is running in this tab: wait for it to finish or cancel it"
                ),
                None,
            );
            return;
        }
        for t in self.tasks.iter().filter(|t| t.tab == id) {
            t.ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if i == self.tab {
            self.show_tab(if i + 1 < self.tabs.len() { i + 1 } else { i - 1 }, ctx);
        }
        self.tabs.remove(i);
        if self.tab > i {
            self.tab -= 1;
        }
    }

    pub(super) fn cycle_tab(&mut self, back: bool, ctx: &egui::Context) {
        let n = self.tabs.len();
        self.show_tab((self.tab + if back { n - 1 } else { 1 }) % n, ctx);
    }

    // ----------------------------------------------------------------------------- полоса вкладок

    pub(super) fn ui_titlebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = pal(ui);
        let bar = ui.max_rect();
        // Без своей рамки (не удалось поставить) кнопки окна остаются системными.
        let caption_w = if self.own_frame { CAPTION_W * 3.0 } else { 0.0 };
        let mut holes = Vec::new();

        let menu_rect = Rect::from_min_size(bar.min + vec2(6.0, 7.0), vec2(30.0, 28.0));
        self.ui_main_menu(ui, menu_rect, ctx);
        holes.push(menu_rect);

        // Вкладки: сжимаются, пока помещаются; лишние не рисуются, но есть в меню «⌄».
        let left = menu_rect.right() + 6.0;
        let update_w = self.update_button_width(ui);
        let room = (bar.right() - caption_w - update_w - 90.0 - left).max(TAB_MIN);
        let n = self.tabs.len();
        let fit = ((room / TAB_MIN) as usize).clamp(1, n);
        let first = (self.tab + 1).saturating_sub(fit);
        let w = (room / fit as f32).min(TAB_W);
        let (mut show, mut close) = (None, None);
        // На стекле вкладка — отдельная плашка, в других видах — продолжение окна под ней.
        let foot = if theme::look() == Look::Glass { 8 } else { 0 };
        for (k, i) in (first..first + fit).enumerate() {
            let r = Rect::from_min_max(pos2(left + k as f32 * w, bar.top() + 7.0), pos2(left + (k + 1) as f32 * w, bar.bottom()));
            holes.push(r);
            let on = i == self.tab;
            let title = self.tab_loc(i).title();
            let resp = ui.interact(r, ui.scope_id().with(("tab", self.tabs[i].id)), Sense::click());
            resp.widget_info(|| egui::WidgetInfo::selected(egui::accesskit::Role::Tab, true, on, &title));
            let fill = if on {
                p.tab_active
            } else if resp.hovered() {
                p.tab_hover
            } else {
                p.tab_idle
            };
            let round =
                |first: bool, last: bool| CornerRadius { nw: if first { 8 } else { 0 }, ne: if last { 8 } else { 0 }, sw: 0, se: 0 };
            ui.painter().rect_filled(
                r,
                if on { CornerRadius { nw: 8, ne: 8, sw: foot, se: foot } } else { round(k == 0, k + 1 == fit) },
                fill,
            );
            // Между двумя неактивными вкладками — тонкая черта.
            if k > 0 && !on && i != self.tab + 1 {
                ui.painter().vline(r.left(), r.center().y - 8.0..=r.center().y + 8.0, Stroke::new(1.0, p.line));
            }
            let (glyph, color) = place_icon(self.tab_loc(i), p);
            paint_icon(ui.painter(), pos2(r.left() + 19.0, r.center().y), glyph, 15.0, if on { color } else { p.weak });
            let closable = n > 1;
            let text_w = r.width() - 34.0 - if closable { 34.0 } else { 10.0 };
            let (font, color) = if on { (theme::semibold(13.0), p.text) } else { (egui::FontId::proportional(13.0), p.weak) };
            paint_text(ui.painter(), pos2(r.left() + 34.0, r.center().y), text_w, &title, font, color);
            // Крестик — после самой вкладки, чтобы щелчок доставался ему.
            let resp = resp.on_hover_text(self.tab_loc(i).address());
            if closable {
                let x = Rect::from_center_size(pos2(r.right() - 18.0, r.center().y), vec2(22.0, 22.0));
                let xr = ui.interact(x, ui.scope_id().with(("tab-close", self.tabs[i].id)), Sense::click());
                xr.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, t!("Закрыть вкладку", "Close tab")));
                if xr.hovered() {
                    ui.painter().rect_filled(x, 5.0, p.track);
                }
                paint_icon(ui.painter(), x.center(), ic::CLOSE, 9.0, if xr.hovered() { p.text } else { p.weak });
                if xr.on_hover_text(t!("Закрыть вкладку (Ctrl+W)", "Close tab (Ctrl+W)")).clicked() {
                    close = Some(i);
                }
            }
            if resp.clicked() {
                show = Some(i);
            } else if resp.middle_clicked() {
                close = Some(i);
            }
        }

        let plus = Rect::from_min_size(pos2(left + fit as f32 * w + 6.0, bar.top() + 8.0), vec2(28.0, 26.0));
        holes.push(plus);
        let add = ui.interact(plus, ui.scope_id().with("tab-add"), Sense::click());
        add.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, t!("Новая вкладка", "New tab")));
        ui.painter().rect_filled(plus, 6.0, if add.hovered() { p.tab_active } else { p.tab_active.gamma_multiply(0.6) });
        paint_icon(ui.painter(), plus.center(), ic::ADD, 11.0, p.text);
        if add.on_hover_text(t!("Новая вкладка (Ctrl+T)", "New tab (Ctrl+T)")).clicked() {
            self.new_tab(Location::Computer, false, ctx);
        } else if let Some(i) = close {
            self.close_tab(i, ctx);
        } else if let Some(i) = show {
            self.show_tab(i, ctx);
        }

        if update_w > 0.0 {
            let r = Rect::from_min_size(pos2(bar.right() - caption_w - update_w, bar.top() + 7.0), vec2(update_w - 10.0, 26.0));
            self.ui_update_button(ui, r, ctx);
            holes.push(r);
        }

        let buttons = if self.own_frame { Self::ui_caption_buttons(ui, bar, ctx) } else { [Rect::ZERO; 3] };
        // Поверх полосы открыто меню — щелчки по ней нужны egui, чтобы его закрыть.
        if ctx.any_popup_open() {
            holes.push(bar);
        }
        chrome::layout(ctx.pixels_per_point(), bar.height(), &holes, buttons);
    }

    /// Нарисовать «свернуть, развернуть, закрыть» и вернуть их места: нажатия ведёт Windows (`chrome`).
    fn ui_caption_buttons(ui: &egui::Ui, bar: Rect, ctx: &egui::Context) -> [Rect; 3] {
        let p = pal(ui);
        let rects = [3.0, 2.0, 1.0].map(|k| Rect::from_min_size(pos2(bar.right() - CAPTION_W * k, bar.top()), vec2(CAPTION_W, 32.0)));
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let state = chrome::hovered_button();
        let soft = if ui.visuals().dark_mode { Color32::from_white_alpha(20) } else { Color32::from_black_alpha(14) };
        for (i, r) in rects.iter().enumerate() {
            let mut color = p.text;
            if let Some((_, down)) = state.filter(|(k, _)| *k == i) {
                let fill = match (i, down) {
                    (2, true) => Color32::from_rgb(178, 42, 30),
                    (2, false) => Color32::from_rgb(196, 43, 28),
                    (_, true) => soft.gamma_multiply(0.6),
                    (_, false) => soft,
                };
                if i == 2 {
                    color = Color32::WHITE;
                }
                ui.painter().rect_filled(*r, 0.0, fill);
            }
            let glyph = [ic::WIN_MIN, if maximized { ic::WIN_RESTORE } else { ic::WIN_MAX }, ic::WIN_CLOSE][i];
            paint_icon(ui.painter(), r.center(), glyph, 10.0, color);
        }
        rects
    }

    /// Кнопка «⌄» слева: вкладки, вид и журнал.
    fn ui_main_menu(&mut self, ui: &mut egui::Ui, rect: Rect, ctx: &egui::Context) {
        let p = pal(ui);
        let resp = ui.interact(rect, ui.scope_id().with("main-menu"), Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, t!("Меню", "Menu")));
        ui.painter().rect(
            rect,
            7.0,
            if resp.hovered() { p.button_hover } else { p.tab_active },
            Stroke::NONE,
            egui::StrokeKind::Inside,
        );
        paint_icon(ui.painter(), rect.center(), ic::CHEVRON_DOWN, 11.0, p.text);
        #[cfg(debug_assertions)]
        if std::mem::take(&mut self.test_menu) {
            egui::Popup::open_id(ctx, egui::Popup::default_response_id(&resp));
        }
        let (dual, hidden) = (self.dual, self.show_hidden);
        let check = |on: bool, glyph: &'static str| if on { ic::CHECK } else { glyph };
        let mut go = None;
        egui::Popup::menu(&resp).gap(4.0).show(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            if menu_item(ui, true, ic::ADD, t!("Новая вкладка", "New tab"), "Ctrl+T") {
                self.new_tab(Location::Computer, false, ctx);
            }
            if self.tabs.len() > 1 {
                if menu_item(ui, true, ic::CLOSE, t!("Закрыть вкладку", "Close tab"), "Ctrl+W") {
                    self.close_tab(self.tab, ctx);
                }
                menu_line(ui);
                for i in 0..self.tabs.len() {
                    let loc = self.tab_loc(i);
                    let glyph = check(i == self.tab, place_icon(loc, p).0);
                    let mut title: String = loc.title().chars().take(40).collect();
                    if title.chars().count() == 40 {
                        title.push('…');
                    }
                    if menu_item(ui, true, glyph, &title, "") {
                        go = Some(i);
                    }
                }
            }
            menu_line(ui);
            if menu_item(ui, true, check(dual, ic::TWO_PANES), t!("Две панели", "Two panes"), "F9") {
                self.toggle_dual(ctx);
            }
            if menu_item(ui, true, check(hidden, ic::HIDDEN), t!("Скрытые файлы", "Hidden files"), "") {
                self.toggle_hidden(ctx);
            }
            menu_line(ui);
            let look = theme::look();
            for ((kind, _), glyph) in Look::ALL.into_iter().zip([ic::GLASS, ic::SUN, ic::MOON]) {
                if menu_item(ui, true, check(kind == look, glyph), kind.title(), "") {
                    theme::set_look(ctx, self.hwnd, self.alpha, kind);
                    theme::save_look(kind);
                }
            }
            menu_line(ui);
            if menu_item(ui, true, ic::JOURNAL, t!("Журнал работы", "Program log"), "") {
                self.open_journal();
            }
            if menu_item(ui, true, ic::UPDATE, t!("Проверить обновления", "Check for updates"), &update::version())
            {
                self.updater.check_now(ctx);
            }
        });
        if let Some(i) = go {
            self.show_tab(i, ctx);
        }
    }
}
