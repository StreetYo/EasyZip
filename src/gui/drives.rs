//! Диски и свободное место на них: сведения для бокового меню, «Этого компьютера» и нижней строки.
//! Обновляются в фоне, чтобы отключённый сетевой диск не подвешивал окно.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use easyzip::util::human;
use eframe::egui::{self, Rect, vec2};

use super::model::{Kind, Location, Row};
use super::shell::{self, Drive};
use super::{App, RED, theme};

const PERIOD: Duration = Duration::from_secs(2);

/// Список дисков, за которым следят два потока: свои диски и сетевые (те могут долго не отвечать).
pub struct Watch(Arc<Mutex<Vec<Drive>>>);

impl Watch {
    pub fn start(list: Vec<Drive>, ctx: &egui::Context) -> Watch {
        let shared = Arc::new(Mutex::new(list));
        for network in [false, true] {
            let (weak, ctx) = (Arc::downgrade(&shared), ctx.clone());
            std::thread::spawn(move || {
                let mut letters = shell::drive_letters();
                loop {
                    std::thread::sleep(PERIOD);
                    let Some(list) = weak.upgrade() else { return };
                    if refresh(&list, network, &mut letters) {
                        ctx.request_repaint();
                    }
                }
            });
        }
        Watch(shared)
    }
}

/// Узнать свежее. `true` — на экране что-то изменится.
fn refresh(list: &Mutex<Vec<Drive>>, network: bool, letters: &mut u32) -> bool {
    let known = list.lock().unwrap().clone();
    // Диск подключили или отключили — перечитать всё, вместе с именами.
    if !network {
        let now = shell::drive_letters();
        if now != *letters {
            *letters = now;
            *list.lock().unwrap() = shell::drives();
            return true;
        }
    }
    let mut changed = false;
    // Дисковод не трогаем: место на диске в нём не меняется, а раскручивать его незачем.
    for d in known.iter().filter(|d| d.is_network() == network && !d.is_disc()) {
        let (free, total) = shell::drive_space(&d.root);
        if (d.total == 0) != (total == 0) {
            // Вставили или вынули карту памяти: у диска теперь и другое имя.
            *list.lock().unwrap() = shell::drives();
            return true;
        }
        if let Some(d) = list.lock().unwrap().iter_mut().find(|x| x.root == d.root) {
            changed |= human(d.free) != human(free) || d.total != total;
            (d.free, d.total) = (free, total);
        }
    }
    changed
}

/// «28,03 ГБ свободно из 500,00 ГБ».
pub fn space_text(free: u64, total: u64) -> String {
    tf!("{} свободно из {}", "{} free of {}", human(free), human(total))
}

/// Полоска заполненности диска; красная, когда свободно меньше десятой части.
pub fn paint_bar(painter: &egui::Painter, bar: Rect, free: u64, total: u64, p: &theme::Palette) {
    let round = bar.height() / 2.0;
    painter.rect_filled(bar, round, p.track);
    if total == 0 {
        return;
    }
    let used = (1.0 - free as f64 / total as f64).clamp(0.0, 1.0) as f32;
    let fill = if (free as f64) < total as f64 * 0.1 { RED } else { p.blue };
    let done = Rect::from_min_size(bar.min, vec2(bar.width() * used, bar.height()));
    painter.with_clip_rect(done.intersect(painter.clip_rect())).rect_filled(bar, round, fill);
}

pub fn drive_row(d: &Drive) -> Row {
    Row {
        name: d.name.clone(),
        kind: Kind::Drive,
        path: d.root.clone(),
        inner: String::new(),
        size: Some(d.total),
        packed: None,
        modified: None,
        hidden: false,
        encrypted: false,
        drive: Some((d.free, d.total, d.kind)),
    }
}

impl App {
    /// Перечитать диски прямо сейчас (открыли или обновили «Этот компьютер»).
    pub(super) fn reload_drives(&mut self) {
        self.drives = shell::drives();
        *self.drive_watch.0.lock().unwrap() = self.drives.clone();
    }

    /// Забрать найденное в фоне (каждый кадр).
    pub(super) fn sync_drives(&mut self) {
        {
            let fresh = self.drive_watch.0.lock().unwrap();
            if *fresh != self.drives {
                self.drives = fresh.clone();
            }
        }
        for pane in self.panes.iter_mut().filter(|p| p.loc == Location::Computer) {
            let same = pane.rows.len() == self.drives.len()
                && pane.rows.iter().zip(&self.drives).all(|(r, d)| r.path == d.root && r.name == d.name);
            if same {
                for (r, d) in pane.rows.iter_mut().zip(&self.drives) {
                    (r.size, r.drive) = (Some(d.total), Some((d.free, d.total, d.kind)));
                }
                continue;
            }
            let keep: Vec<PathBuf> = pane.selection().iter().map(|r| r.path.clone()).collect();
            pane.rows = self.drives.iter().map(drive_row).collect();
            pane.selected = (0..pane.rows.len()).filter(|&i| keep.contains(&pane.rows[i].path)).collect();
            pane.cursor = pane.selected.iter().next().copied();
            pane.anchor = pane.cursor;
        }
    }

    /// Свободное место на диске с таким корнем, если за этим диском следит `Watch`.
    pub(super) fn watched_free(&self, root: &str) -> Option<u64> {
        let d = self.drives.iter().find(|d| d.total > 0 && !d.is_disc() && d.root == Path::new(root))?;
        Some(d.free)
    }
}
