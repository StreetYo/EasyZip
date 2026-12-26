//! Дерево слева: быстрый доступ и «Этот компьютер» с дисками. Папки раскрываются, их подпапки
//! читаются в фоне.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Color32, FontId, Rect, Sense, pos2, vec2};

use easyzip::util::human;

use super::App;
use super::drives;
use super::model::{Kind, Location, natural_cmp, read_folder};
use super::theme::{self, ic, paint_icon, paint_text, pal};

const TREE_ROW: f32 = 28.0;
/// Где у диска начинаются имя и полоска: отступ ветки, стрелка и значок.
const DRIVE_TEXT: f32 = 4.0 + 15.0 + 46.0;

type Children = Vec<(String, PathBuf)>;

pub struct Tree {
    /// Раскрытые папки. Корень — номер ветки: одна папка может встретиться и в быстром доступе, и на диске.
    open: HashSet<(usize, PathBuf)>,
    computer_open: bool,
    children: HashMap<PathBuf, Children>,
    tx: Sender<(PathBuf, Children)>,
    rx: Receiver<(PathBuf, Children)>,
}

impl Tree {
    pub fn new() -> Tree {
        let (tx, rx) = channel();
        Tree { open: HashSet::new(), computer_open: true, children: HashMap::new(), tx, rx }
    }

    /// Прочитать подпапки в фоне.
    fn read(&self, dirs: Vec<PathBuf>, show_hidden: bool, ctx: &egui::Context) {
        if dirs.is_empty() {
            return;
        }
        let (tx, repaint) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            for dir in dirs {
                let mut list: Children = read_folder(&dir, show_hidden)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| r.kind == Kind::Folder)
                    .map(|r| (r.name, r.path))
                    .collect();
                list.sort_by(|a, b| natural_cmp(&a.0, &b.0));
                let _ = tx.send((dir, list));
                repaint.request_repaint();
            }
        });
    }

    /// Перечитать всё раскрытое: папки могли появиться, исчезнуть или сменить имя.
    pub fn reload(&self, show_hidden: bool, ctx: &egui::Context) {
        let dirs: HashSet<PathBuf> = self.open.iter().map(|(_, p)| p.clone()).collect();
        self.read(dirs.into_iter().collect(), show_hidden, ctx);
    }
}

/// Строка дерева для отрисовки.
struct Node {
    root: usize,
    depth: usize,
    name: String,
    /// `None` — «Этот компьютер».
    path: Option<PathBuf>,
    glyph: &'static str,
    color: Color32,
    /// Для диска — свободно и всего, байт.
    space: Option<(u64, u64)>,
}

impl App {
    fn tree_nodes(&self, p: &theme::Palette) -> Vec<Node> {
        let mut out = Vec::new();
        for (root, (name, path)) in self.quick.iter().enumerate() {
            let known = [
                (t!("Рабочий стол", "Desktop"), ic::DESKTOP, p.sky),
                (t!("Загрузки", "Downloads"), ic::DOWNLOAD, p.green),
                (t!("Документы", "Documents"), ic::DOCUMENT, p.blue),
                (t!("Изображения", "Pictures"), ic::PICTURE, p.violet),
                (t!("Видео", "Videos"), ic::VIDEO, p.rose),
                (t!("Музыка", "Music"), ic::MUSIC, p.orange),
            ];
            let (_, glyph, color) = known.into_iter().find(|k| k.0 == *name).unwrap_or(("", ic::FOLDER, p.yellow));
            self.push_node(
                &mut out,
                Node { root, depth: 0, name: name.to_string(), path: Some(path.clone()), glyph, color, space: None },
                p,
            );
        }
        let computer = self.quick.len();
        out.push(Node {
            root: computer,
            depth: 0,
            name: t!("Этот компьютер", "This PC").into(),
            path: None,
            glyph: ic::COMPUTER,
            color: p.blue,
            space: None,
        });
        if self.tree.computer_open {
            for (i, d) in self.drives.iter().enumerate() {
                let special = [
                    (t!("Съёмный диск", "Removable drive"), ic::USB, p.green),
                    (t!("Сетевой диск", "Network drive"), ic::NETWORK, p.violet),
                    (t!("Дисковод", "Disc drive"), ic::DISC, p.rose),
                ];
                let (_, glyph, color) = special.into_iter().find(|k| k.0 == d.kind).unwrap_or(("", ic::DRIVE, p.sky));
                // Пустой дисковод и диск, который не отвечает, — без полоски.
                let space = (d.total > 0).then_some((d.free, d.total));
                let node =
                    Node { root: computer + 1 + i, depth: 1, name: d.name.clone(), path: Some(d.root.clone()), glyph, color, space };
                self.push_node(&mut out, node, p);
            }
        }
        out
    }

    fn push_node(&self, out: &mut Vec<Node>, node: Node, p: &theme::Palette) {
        let (root, depth, path) = (node.root, node.depth, node.path.clone());
        out.push(node);
        let Some(path) = path else { return };
        if !self.tree.open.contains(&(root, path.clone())) {
            return;
        }
        for (name, child) in self.tree.children.get(&path).into_iter().flatten() {
            let n = Node {
                root,
                depth: depth + 1,
                name: name.clone(),
                path: Some(child.clone()),
                glyph: ic::FOLDER,
                color: p.yellow,
                space: None,
            };
            self.push_node(out, n, p);
        }
    }

    pub(super) fn toggle_node(&mut self, root: usize, path: &Path, ctx: &egui::Context) {
        let key = (root, path.to_path_buf());
        if !self.tree.open.remove(&key) {
            self.tree.read(vec![key.1.clone()], self.show_hidden, ctx);
            self.tree.open.insert(key);
        }
    }

    pub(super) fn ui_places(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        while let Ok((dir, list)) = self.tree.rx.try_recv() {
            self.tree.children.insert(dir, list);
        }
        let p = pal(ui);
        let nodes = self.tree_nodes(p);
        let here = self.p().loc.clone();
        let (mut go, mut toggle) = (None, None);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, TREE_ROW, nodes.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // Сколько места справа занимает «28,03 ГБ»: у всех дисков одинаково. В узком меню остаётся одна полоска.
            let small = FontId::proportional(11.0);
            let painter = ui.painter().clone();
            let width = |free: u64| painter.layout_no_wrap(human(free), small.clone(), p.weak).size().x;
            let widest = nodes.iter().filter_map(|n| n.space).map(|(free, _)| width(free)).fold(0.0, f32::max);
            let with_free = ui.available_width() - DRIVE_TEXT - widest > 75.0;
            for n in &nodes[range] {
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), TREE_ROW), Sense::click());
                let active = match &n.path {
                    Some(path) => matches!(&here, Location::Folder(f) if f == path),
                    None => here == Location::Computer,
                };
                let space = n.space.map(|(free, total)| drives::space_text(free, total));
                let label = space.as_ref().map_or(n.name.clone(), |s| format!("{}, {s}", n.name));
                resp.widget_info(|| egui::WidgetInfo::selected(egui::accesskit::Role::TreeItem, true, active, &label));
                let back = rect.shrink2(vec2(0.0, 1.0));
                if active {
                    ui.painter().rect_filled(back, 6.0, p.select);
                } else if resp.hovered() {
                    ui.painter().rect_filled(back, 6.0, p.hover);
                }
                // У диска содержимое чуть выше середины: под ним ещё полоска заполненности.
                let lift = if n.space.is_some() { 2.0 } else { 0.0 };
                let (x, y) = (rect.left() + 4.0 + n.depth as f32 * 15.0, rect.center().y - lift);
                let open = match &n.path {
                    Some(path) => self.tree.open.contains(&(n.root, path.clone())),
                    None => self.tree.computer_open,
                };
                // Известно, что подпапок нет, — раскрывать нечего.
                let empty = n.path.as_ref().is_some_and(|path| self.tree.children.get(path).is_some_and(Vec::is_empty));
                let arrow = Rect::from_min_max(pos2(x, rect.top()), pos2(x + 20.0, rect.bottom()));
                let on_arrow = !empty && resp.interact_pointer_pos().is_some_and(|m| arrow.contains(m));
                if !empty {
                    paint_icon(
                        ui.painter(),
                        pos2(arrow.center().x, y),
                        if open { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT },
                        8.0,
                        p.weak,
                    );
                }
                paint_icon(ui.painter(), pos2(x + 30.0, y), n.glyph, 15.0, n.color);
                let mut room = rect.right() - x - 52.0;
                // Диск: справа — сколько свободно, под именем в той же строке — тонкая полоска заполненности.
                if let Some((free, total)) = n.space {
                    let bar = Rect::from_min_max(pos2(x + 46.0, y + 11.5), pos2(rect.right() - 8.0, y + 14.0));
                    drives::paint_bar(ui.painter(), bar, free, total, p);
                    if with_free {
                        let at = pos2(bar.right(), y);
                        ui.painter().text(at, egui::Align2::RIGHT_CENTER, human(free), small.clone(), p.weak);
                        room = bar.width() - width(free) - 6.0;
                    }
                }
                paint_text(ui.painter(), pos2(x + 46.0, y), room, &n.name, FontId::proportional(13.0), p.text);
                if (resp.clicked() && on_arrow) || (resp.double_clicked() && !empty) {
                    toggle = Some((n.root, n.path.clone()));
                } else if resp.clicked() {
                    go = Some(n.path.clone().map_or(Location::Computer, Location::Folder));
                }
                if let Some(path) = &n.path {
                    let path = path.display().to_string();
                    resp.on_hover_text(space.map_or(path.clone(), |s| format!("{path}\n{s}")));
                }
            }
        });
        match toggle {
            Some((root, Some(path))) => self.toggle_node(root, &path, ctx),
            Some((_, None)) => self.tree.computer_open = !self.tree.computer_open,
            None => {}
        }
        if let Some(loc) = go.filter(|l| *l != here) {
            self.navigate(loc, true, ctx);
        }
    }
}
