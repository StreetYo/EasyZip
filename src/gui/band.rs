//! Выделение полем: тянем от свободного места — выделяется всё, что задел прямоугольник.
//!
//! Правила — как в Проводнике: просто поле заменяет выделение, с Ctrl — переключает задетое, с
//! Shift — добавляет. У края список прокручивается сам, Esc возвращает прежнее выделение.

use std::collections::BTreeSet;
use std::ops::Range;

use eframe::egui::{self, Key, PointerButton, Pos2, Rect, Stroke, StrokeKind, pos2};

use super::App;
use super::theme::pal;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Replace,
    Toggle,
    Add,
}

pub struct Band {
    /// Чей это список: вкладка, панель, место и число строк. Изменилось — поле пропадает.
    owner: (u64, usize, String, usize),
    /// Где нажали: x — на экране, y — от начала списка (он прокручивается).
    from: Pos2,
    mode: Mode,
    /// Что было до нажатия: выделение, его начало и текущая строка.
    before: (BTreeSet<usize>, Option<usize>, Option<usize>),
    /// Видимая часть списка, его прокрутка и шаг строк в прошлом кадре.
    view: Rect,
    offset: f32,
    stride: f32,
}

/// Список, каким он нарисован в этом кадре.
pub struct Drawn {
    pub view: Rect,
    pub offset: f32,
    pub stride: f32,
}

/// Строки, которые задевает отрезок `a..b` (от начала списка).
fn hit(a: f32, b: f32, stride: f32, rows: usize) -> Range<usize> {
    let (top, bottom) = (a.min(b).max(0.0), a.max(b).max(0.0));
    let first = (top / stride) as usize;
    let end = (bottom / stride) as usize + 1;
    first.min(rows)..end.min(rows).max(first.min(rows))
}

fn choose(before: &BTreeSet<usize>, hit: Range<usize>, mode: Mode) -> BTreeSet<usize> {
    let hit: BTreeSet<usize> = hit.collect();
    match mode {
        Mode::Replace => hit,
        Mode::Toggle => before ^ &hit,
        Mode::Add => before | &hit,
    }
}

/// На сколько прокрутить список за `dt` секунд, если курсор ушёл за край на `past` точек.
fn creep(past: f32, dt: f32) -> f32 {
    past.signum() * (120.0 + past.abs() * 14.0).min(3500.0) * dt
}

impl App {
    fn band_owner(&self) -> (u64, usize, String, usize) {
        (self.tab_id(), self.active, self.p().loc.address(), self.p().rows.len())
    }

    /// Поле рисуется в списке, который рисуется сейчас.
    pub(super) fn band_here(&self) -> bool {
        self.band.as_ref().is_some_and(|b| b.owner == self.band_owner())
    }

    /// Начать поле с места, где нажали кнопку.
    pub(super) fn band_start(&mut self, list: &Drawn, ctx: &egui::Context) {
        let Some(at) = ctx.input(|i| i.pointer.press_origin()).filter(|p| list.view.y_range().contains(p.y)) else { return };
        let mods = ctx.input(|i| i.modifiers);
        if self.p().rename.is_some() {
            self.commit_rename(ctx);
        }
        let p = self.p();
        self.band = Some(Band {
            owner: self.band_owner(),
            from: pos2(at.x, at.y - list.view.top() + list.offset),
            mode: match () {
                _ if mods.command => Mode::Toggle,
                _ if mods.shift => Mode::Add,
                _ => Mode::Replace,
            },
            before: (p.selected.clone(), p.anchor, p.cursor),
            view: list.view,
            offset: list.offset,
            stride: list.stride,
        });
    }

    /// Куда прокрутить список, пока поле тянут за его край.
    pub(super) fn band_scroll(&self, ctx: &egui::Context) -> Option<f32> {
        let b = self.band.as_ref().filter(|_| self.band_here())?;
        let y = ctx.input(|i| i.pointer.latest_pos())?.y;
        let past = (y - b.view.top()).min(0.0) + (y - b.view.bottom()).max(0.0);
        if past == 0.0 {
            return None;
        }
        let max = (b.owner.3 as f32 * b.stride - b.view.height()).max(0.0);
        let to = (b.offset + creep(past, ctx.input(|i| i.stable_dt).min(0.1))).clamp(0.0, max);
        if to == b.offset {
            return None;
        }
        ctx.request_repaint();
        Some(to)
    }

    /// Выделить задетое и нарисовать поле; отпустили кнопку — закончить.
    pub(super) fn band_update(&mut self, list: Drawn, ui: &egui::Ui) {
        if !self.band_here() {
            return;
        }
        let Some(b) = &mut self.band else { return };
        let Drawn { view, offset, stride } = list;
        (b.view, b.offset, b.stride) = (view, offset, stride);
        let Some(pos) = ui.ctx().input(|i| i.pointer.latest_pos()) else { return };
        let pos = view.clamp(pos);
        let to = pos.y - view.top() + offset;
        let rows = hit(b.from.y, to, stride, b.owner.3);
        let selected = choose(&b.before.0, rows.clone(), b.mode);
        let (down, from) = (to >= b.from.y, b.from);
        // Дальше Shift со стрелками и щелчком продолжает от начала поля.
        let ends = (!rows.is_empty()).then(|| if down { (rows.start, rows.end - 1) } else { (rows.end - 1, rows.start) });
        let released = !ui.input(|i| i.pointer.button_down(PointerButton::Primary));
        if released {
            self.band = None;
        } else {
            let p = pal(ui);
            let rect = Rect::from_two_pos(pos2(from.x, from.y - offset + view.top()), pos);
            let painter = ui.painter().with_clip_rect(view.intersect(ui.clip_rect()));
            painter.rect(
                rect,
                2.0,
                p.primary.gamma_multiply(0.16),
                Stroke::new(1.0, p.primary.gamma_multiply(0.85)),
                StrokeKind::Inside,
            );
        }
        let p = self.pm();
        if let Some((start, end)) = ends {
            (p.anchor, p.cursor) = (Some(start), Some(end));
        }
        if p.selected != selected {
            p.selected = selected;
            // Строки этого кадра уже нарисованы с прежним выделением.
            ui.ctx().request_repaint();
        }
    }

    /// Клавиши, пока тянут поле: работает только Esc. `true` — остальное сейчас не обрабатывать.
    pub(super) fn band_keys(&mut self, ctx: &egui::Context) -> bool {
        // Отпустили там, где список уже не рисуется (открылась другая папка).
        if !ctx.input(|i| i.pointer.button_down(PointerButton::Primary) || i.pointer.any_released()) {
            self.band = None;
        }
        if self.band.is_some() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            let same = self.band_here();
            if let Some(b) = self.band.take().filter(|_| same) {
                let p = self.pm();
                (p.selected, p.anchor, p.cursor) = b.before;
            }
            return true;
        }
        self.band.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_under_the_band() {
        // Строки по 28 точек, их 10.
        assert_eq!(hit(5.0, 20.0, 28.0, 10), 0..1);
        assert_eq!(hit(60.0, 5.0, 28.0, 10), 0..3);
        assert_eq!(hit(30.0, 90.0, 28.0, 10), 1..4);
        assert_eq!(hit(270.0, 900.0, 28.0, 10), 9..10);
        assert!(hit(300.0, 900.0, 28.0, 10).is_empty());
        assert!(hit(0.0, 90.0, 28.0, 0).is_empty());
        assert_eq!(hit(-50.0, 30.0, 28.0, 10), 0..2);
    }

    #[test]
    fn ctrl_toggles_shift_adds() {
        let before = BTreeSet::from([1, 2, 7]);
        assert_eq!(choose(&before, 2..4, Mode::Replace), BTreeSet::from([2, 3]));
        assert_eq!(choose(&before, 2..4, Mode::Toggle), BTreeSet::from([1, 3, 7]));
        assert_eq!(choose(&before, 2..4, Mode::Add), BTreeSet::from([1, 2, 3, 7]));
        assert_eq!(choose(&before, 0..0, Mode::Toggle), before);
        assert!(choose(&before, 0..0, Mode::Replace).is_empty());
    }

    #[test]
    fn scrolls_faster_further_from_the_edge() {
        assert!(creep(-5.0, 0.016) < 0.0 && creep(5.0, 0.016) > 0.0);
        assert!(creep(80.0, 0.016) > creep(10.0, 0.016) * 3.0);
        assert!(creep(10_000.0, 0.1) <= 350.0);
    }
}
