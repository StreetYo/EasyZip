//! Данные файлового менеджера: где мы находимся, строки списка, дерево архива, сортировка.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use easyzip::Entry;

/// Где сейчас открыт список.
#[derive(Clone, Debug, PartialEq)]
pub enum Location {
    /// «Этот компьютер»: диски и известные папки.
    Computer,
    Folder(PathBuf),
    /// Папка внутри архива (`inner` — путь через «/», пусто — корень архива).
    Archive {
        file: PathBuf,
        inner: String,
    },
}

impl Location {
    pub fn address(&self) -> String {
        match self {
            Location::Computer => t!("Этот компьютер", "This PC").into(),
            Location::Folder(p) => p.display().to_string(),
            Location::Archive { file, inner } => {
                if inner.is_empty() {
                    file.display().to_string()
                } else {
                    format!("{}\\{}", file.display(), inner.replace('/', "\\"))
                }
            }
        }
    }

    pub fn title(&self) -> String {
        match self {
            Location::Computer => t!("Этот компьютер", "This PC").into(),
            Location::Folder(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()),
            Location::Archive { file, inner } => match inner.rsplit('/').next().filter(|s| !s.is_empty()) {
                Some(last) => last.to_string(),
                None => file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            },
        }
    }

    /// Родительское место и имя элемента, который в нём выделить.
    pub fn parent(&self) -> Option<(Location, String)> {
        match self {
            Location::Computer => None,
            Location::Folder(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match p.parent() {
                    Some(parent) => Some((Location::Folder(parent.to_path_buf()), name)),
                    None => Some((Location::Computer, String::new())),
                }
            }
            Location::Archive { file, inner } => {
                if inner.is_empty() {
                    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
                    Some((Location::Folder(parent), name))
                } else {
                    let (parent, name) = match inner.rsplit_once('/') {
                        Some((p, n)) => (p.to_string(), n.to_string()),
                        None => (String::new(), inner.clone()),
                    };
                    Some((Location::Archive { file: file.clone(), inner: parent }, name))
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Drive,
    Folder,
    File,
    ArcFolder,
    ArcFile,
}

impl Kind {
    pub fn is_dir(self) -> bool {
        matches!(self, Kind::Drive | Kind::Folder | Kind::ArcFolder)
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub kind: Kind,
    /// Путь на диске (для строк архива — сам архив).
    pub path: PathBuf,
    /// Путь внутри архива.
    pub inner: String,
    pub size: Option<u64>,
    pub packed: Option<u64>,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    pub encrypted: bool,
    /// Для дисков: (свободно, всего) и вид диска.
    pub drive: Option<(u64, u64, &'static str)>,
}

impl Row {
    pub fn ext(&self) -> Option<String> {
        if self.kind.is_dir() {
            return None;
        }
        let n = &self.name;
        n.rfind('.').filter(|&i| i > 0 && i + 1 < n.len()).map(|i| n[i + 1..].to_lowercase())
    }

    pub fn is_archive(&self) -> bool {
        !self.kind.is_dir() && is_archive_name(&self.name)
    }
}

/// Похоже ли имя на архив, который EasyZip умеет открывать.
pub fn is_archive_name(name: &str) -> bool {
    let n = name.to_lowercase();
    const EXT: &[&str] = &[".zip", ".7z", ".rar", ".tar", ".tgz", ".tbz", ".tbz2", ".txz", ".tzst", ".gz", ".bz2", ".xz", ".zst"];
    if EXT.iter().any(|e| n.ends_with(e)) {
        return true;
    }
    // Старые тома RAR: .r00, .r01, …
    n.len() > 4 && n[n.len() - 4..].starts_with(".r") && n[n.len() - 2..].chars().all(|c| c.is_ascii_digit())
}

#[cfg(windows)]
fn attrs_hidden(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & (0x2 | 0x4) != 0
}

#[cfg(not(windows))]
fn attrs_hidden(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Содержимое папки на диске.
pub fn read_folder(dir: &Path, show_hidden: bool) -> std::io::Result<Vec<Row>> {
    let mut rows = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let Ok(e) = e else { continue };
        let Ok(meta) = e.metadata() else { continue };
        let hidden = attrs_hidden(&meta) || e.file_name().to_string_lossy().starts_with('$');
        if hidden && !show_hidden {
            continue;
        }
        let is_dir = meta.is_dir();
        rows.push(Row {
            name: e.file_name().to_string_lossy().into_owned(),
            kind: if is_dir { Kind::Folder } else { Kind::File },
            path: e.path(),
            inner: String::new(),
            size: (!is_dir).then(|| meta.len()),
            packed: None,
            modified: meta.modified().ok(),
            hidden,
            encrypted: false,
            drive: None,
        });
    }
    Ok(rows)
}

/// Дерево содержимого архива: путь папки внутри архива → её строки.
#[derive(Default)]
pub struct ArchiveTree {
    pub dirs: HashMap<String, Vec<Row>>,
    pub files: u64,
    pub folders: u64,
}

impl ArchiveTree {
    pub fn build(file: &Path, entries: &[Entry]) -> Self {
        let mut t = ArchiveTree::default();
        t.dirs.insert(String::new(), Vec::new());
        // Индекс строки папки в родителе — чтобы дополнять размер и дату.
        let mut dir_rows: HashMap<String, (String, usize)> = HashMap::new();
        let mut ensure_dir = |t: &mut ArchiveTree, path: &str, mtime: Option<SystemTime>| {
            let mut cur = String::new();
            for part in path.split('/') {
                let parent = cur.clone();
                if !cur.is_empty() {
                    cur.push('/');
                }
                cur.push_str(part);
                if let Some((p, i)) = dir_rows.get(&cur) {
                    if cur == path && mtime.is_some() {
                        t.dirs.get_mut(p).unwrap()[*i].modified = mtime;
                    }
                    continue;
                }
                let row = Row {
                    name: part.to_string(),
                    kind: Kind::ArcFolder,
                    path: file.to_path_buf(),
                    inner: cur.clone(),
                    size: Some(0),
                    packed: None,
                    modified: if cur == path { mtime } else { None },
                    hidden: false,
                    encrypted: false,
                    drive: None,
                };
                let list = t.dirs.entry(parent.clone()).or_default();
                list.push(row);
                dir_rows.insert(cur.clone(), (parent, list.len() - 1));
                t.dirs.entry(cur.clone()).or_default();
                t.folders += 1;
            }
        };
        // Папки, где лежат зашифрованные файлы: их отметим, когда все строки папок будут созданы.
        let mut encrypted_in: Vec<String> = Vec::new();
        for e in entries {
            if e.path.is_empty() {
                continue;
            }
            if e.is_dir {
                ensure_dir(&mut t, &e.path, e.mtime);
                continue;
            }
            let (parent, name) = match e.path.rsplit_once('/') {
                Some((p, n)) => (p.to_string(), n.to_string()),
                None => (String::new(), e.path.clone()),
            };
            if !parent.is_empty() {
                ensure_dir(&mut t, &parent, None);
                if e.encrypted {
                    encrypted_in.push(parent.clone());
                }
            }
            t.files += 1;
            t.dirs.entry(parent).or_default().push(Row {
                name,
                kind: Kind::ArcFile,
                path: file.to_path_buf(),
                inner: e.path.clone(),
                size: Some(e.size),
                packed: e.packed,
                modified: e.mtime,
                hidden: false,
                encrypted: e.encrypted,
                drive: None,
            });
        }
        // Папка «зашифрована», если внутри (на любой глубине) есть зашифрованный файл: перед
        // перетаскиванием такой папки нужно спросить пароль.
        for dir in encrypted_in {
            let mut cur = dir.as_str();
            loop {
                if let Some((p, i)) = dir_rows.get(cur) {
                    let row = &mut t.dirs.get_mut(p).unwrap()[*i];
                    if row.encrypted {
                        break;
                    }
                    row.encrypted = true;
                }
                match cur.rsplit_once('/') {
                    Some((up, _)) => cur = up,
                    None => break,
                }
            }
        }
        // Размеры папок — сумма содержимого, как в 7-Zip.
        let mut keys: Vec<String> = t.dirs.keys().cloned().collect();
        keys.sort_by_key(|k| std::cmp::Reverse(k.matches('/').count() + usize::from(!k.is_empty())));
        for k in keys {
            if k.is_empty() {
                continue;
            }
            let (sum, psum, any_packed) = t.dirs[&k].iter().fold((0u64, 0u64, false), |acc, r| {
                (acc.0 + r.size.unwrap_or(0), acc.1 + r.packed.unwrap_or(0), acc.2 || r.packed.is_some())
            });
            if let Some((p, i)) = dir_rows.get(&k) {
                let row = &mut t.dirs.get_mut(p).unwrap()[*i];
                row.size = Some(sum);
                row.packed = any_packed.then_some(psum);
            }
        }
        t
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortBy {
    Name,
    Size,
    Packed,
    Modified,
    Type,
}

/// Сравнение имён «по-человечески»: «Урок 2» раньше «Урок 10».
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

pub fn sort_rows(rows: &mut [Row], by: SortBy, asc: bool, type_of: &mut impl FnMut(&Row) -> String) {
    let keys: Vec<String> = if by == SortBy::Type { rows.iter().map(|r| type_of(r)).collect() } else { Vec::new() };
    let mut idx: Vec<usize> = (0..rows.len()).collect();
    idx.sort_by(|&i, &j| {
        let (a, b) = (&rows[i], &rows[j]);
        let dirs = b.kind.is_dir().cmp(&a.kind.is_dir());
        if dirs != Ordering::Equal {
            return dirs;
        }
        let o = match by {
            SortBy::Name => Ordering::Equal,
            SortBy::Size => a.size.cmp(&b.size),
            SortBy::Packed => a.packed.cmp(&b.packed),
            SortBy::Modified => a.modified.cmp(&b.modified),
            SortBy::Type => keys[i].to_lowercase().cmp(&keys[j].to_lowercase()),
        }
        .then_with(|| natural_cmp(&a.name, &b.name));
        if asc { o } else { o.reverse() }
    });
    let sorted: Vec<Row> = idx.into_iter().map(|i| rows[i].clone()).collect();
    rows.clone_from_slice(&sorted);
}
