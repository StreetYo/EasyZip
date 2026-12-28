//! RAR 4 и 5, в том числе многотомные (`.part1.rar` или `.rar` + `.r00`, `.r01`, …).
//!
//! Распаковывает библиотека UnRAR, одним проходом. Заранее мы сами читаем заголовки всех
//! томов (данные не трогаем), чтобы знать, где лежат сжатые данные каждого файла, и после
//! каждой порции готовых файлов «выбиваем» эти данные из томов (разреженные файлы NTFS).
//! UnRAR открывает тома с разрешением на совместную запись, поэтому это можно делать прямо
//! во время распаковки. Заголовки остаются на месте, и архив продолжает открываться.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unrar::error::{Code, UnrarError};

use crate::util::{self, Unit};
use crate::{Analysis, Ctx, EzError, Job, Mode, Plan, RunOptions, Settings, finish_analysis, remove_archive, space, state, workers};

const MAGIC: &str = "EASYZIP-RAR 1";
const RAR5_SIG: &[u8] = b"Rar!\x1a\x07\x01\x00";
const RAR4_SIG: &[u8] = b"Rar!\x1a\x07\x00";
/// Где искать подпись RAR в самораспаковывающемся архиве.
const SFX_SCAN: u64 = 4 << 20;
/// Освобождаем место и записываем состояние не реже, чем после стольких байт…
const FLUSH_BYTES: u64 = 64 << 20;
/// …или стольких файлов.
const FLUSH_FILES: usize = 256;
/// За распаковкой файла больше этого следим по ходу дела; меньший готов почти сразу.
const WATCH_FROM: u64 = 8 << 20;
const SPARSE_UNIT: u64 = 64 << 10;

/// Запись архива по нашему разбору заголовков.
#[derive(Clone, Debug)]
struct Item {
    name: String,
    size: u64,
    is_dir: bool,
    encrypted: bool,
    /// (том, смещение данных, длина)
    segs: Vec<(usize, u64, u64)>,
    continues: bool,
    mtime: Option<std::time::SystemTime>,
}

impl Item {
    fn packed(&self) -> u64 {
        self.segs.iter().map(|s| s.2).sum()
    }
}

#[derive(Default)]
struct Parsed {
    items: Vec<Item>,
    version: u8,
    solid: bool,
    headers_encrypted: bool,
    /// Самый большой словарь: столько памяти нужно распаковщику.
    dict: u64,
}

/// Смещение и версия (4 или 5) подписи RAR в начале файла (с учётом SFX-заглушки).
pub fn find_signature(path: &Path) -> Result<Option<(u64, u8)>> {
    let mut buf = Vec::new();
    File::open(path)?.take(SFX_SCAN).read_to_end(&mut buf)?;
    let mut i = 0;
    while let Some(p) = buf[i..].windows(6).position(|w| w == &RAR5_SIG[..6]) {
        let at = i + p;
        if buf[at..].starts_with(RAR5_SIG) {
            return Ok(Some((at as u64, 5)));
        }
        if buf[at..].starts_with(RAR4_SIG) {
            return Ok(Some((at as u64, 4)));
        }
        i = at + 1;
    }
    Ok(None)
}

fn vint(buf: &[u8], i: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let b = *buf.get(*i).context(t!("повреждён заголовок RAR", "the RAR header is damaged"))?;
        *i += 1;
        value |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift > 63 {
            bail!(t!("повреждён заголовок RAR", "the RAR header is damaged"));
        }
    }
}

fn extra_types(extra: &[u8]) -> Result<HashSet<u64>> {
    let mut types = HashSet::new();
    let mut i = 0;
    while i < extra.len() {
        let size = vint(extra, &mut i)? as usize;
        let mut j = i;
        types.insert(vint(extra, &mut j)?);
        i += size;
    }
    Ok(types)
}

fn add_item(items: &mut Vec<Item>, item: Item, split_before: bool, split_after: bool, vol: &str) -> Result<()> {
    if split_before {
        let Some(last) = items.last_mut() else {
            bail!(tf!(
                "{vol}: первый том отсутствует или тома перепутаны",
                "{vol}: the first volume is missing or the volumes are mixed up"
            ))
        };
        if !last.continues || last.name != item.name {
            bail!(tf!("{vol}: нарушена последовательность томов у «{}»", "{vol}: volume sequence is broken at “{}”", item.name));
        }
        last.segs.extend(item.segs);
        last.continues = split_after;
    } else {
        let mut item = item;
        item.continues = split_after;
        items.push(item);
    }
    Ok(())
}

fn parse_rar5_volume(path: &Path, vi: usize, start: u64, p: &mut Parsed) -> Result<bool> {
    let vol = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let size = fs::metadata(path)?.len();
    let mut f = File::open(path)?;
    let mut pos = start + RAR5_SIG.len() as u64;
    while pos < size {
        f.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 14];
        let got = f.read(&mut head)?;
        let mut j = 4;
        let hsize = vint(&head[..got], &mut j).with_context(|| tf!("{vol}: повреждён заголовок", "{vol}: damaged header"))? as usize;
        let mut hdr = vec![0u8; hsize];
        f.seek(SeekFrom::Start(pos + j as u64))?;
        f.read_exact(&mut hdr).with_context(|| tf!("{vol}: том обрезан", "{vol}: the volume is truncated"))?;
        let mut crc = crc32(&head[4..j]);
        crc.update(&hdr);
        if crc.finalize() != u32::from_le_bytes(head[..4].try_into().unwrap()) {
            bail!(tf!("{vol}: повреждён заголовок (смещение {pos})", "{vol}: damaged header (offset {pos})"));
        }
        let mut k = 0;
        let htype = vint(&hdr, &mut k)?;
        let hflags = vint(&hdr, &mut k)?;
        let extra_size = if hflags & 1 != 0 { vint(&hdr, &mut k)? as usize } else { 0 };
        let data_size = if hflags & 2 != 0 { vint(&hdr, &mut k)? } else { 0 };
        let data_off = pos + j as u64 + hsize as u64;
        match htype {
            4 => {
                p.headers_encrypted = true;
                return Ok(false);
            }
            1 => {
                let aflags = vint(&hdr, &mut k)?;
                p.solid |= aflags & 0x4 != 0;
            }
            2 => {
                let fflags = vint(&hdr, &mut k)?;
                let unp = vint(&hdr, &mut k)?;
                let _attr = vint(&hdr, &mut k)?;
                k += if fflags & 2 != 0 { 4 } else { 0 } + if fflags & 4 != 0 { 4 } else { 0 };
                let comp = vint(&hdr, &mut k)?;
                let _host = vint(&hdr, &mut k)?;
                let nlen = vint(&hdr, &mut k)? as usize;
                let name =
                    String::from_utf8_lossy(hdr.get(k..k + nlen).context(t!("повреждён заголовок RAR", "the RAR header is damaged"))?)
                        .into_owned();
                p.solid |= comp & 0x40 != 0;
                p.dict = p.dict.max(0x20000 << ((comp >> 10) & 0x1f));
                let encrypted = extra_size > 0 && extra_types(&hdr[hsize - extra_size..])?.contains(&1);
                let item = Item {
                    name,
                    size: unp,
                    is_dir: fflags & 1 != 0,
                    encrypted,
                    segs: vec![(vi, data_off, data_size)],
                    continues: false,
                    mtime: None,
                };
                add_item(&mut p.items, item, hflags & 0x8 != 0, hflags & 0x10 != 0, &vol)?;
            }
            5 => {
                let eflags = vint(&hdr, &mut k)?;
                return Ok(eflags & 1 != 0);
            }
            _ => {}
        }
        pos = data_off + data_size;
    }
    bail!(tf!(
        "{vol}: нет конца тома — файл недокачан или повреждён",
        "{vol}: end of volume not found: the file is incomplete or damaged"
    ))
}

fn parse_rar4_volume(path: &Path, vi: usize, start: u64, p: &mut Parsed) -> Result<bool> {
    let vol = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let size = fs::metadata(path)?.len();
    let mut f = File::open(path)?;
    let mut pos = start + RAR4_SIG.len() as u64;
    while pos + 7 <= size {
        f.seek(SeekFrom::Start(pos))?;
        let mut base = [0u8; 7];
        f.read_exact(&mut base)?;
        let crc16 = u16::from_le_bytes([base[0], base[1]]);
        let htype = base[2];
        let flags = u16::from_le_bytes([base[3], base[4]]);
        let head_size = u16::from_le_bytes([base[5], base[6]]) as u64;
        if head_size < 7 {
            bail!(tf!("{vol}: повреждён заголовок (смещение {pos})", "{vol}: damaged header (offset {pos})"));
        }
        let mut hdr = vec![0u8; head_size as usize];
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut hdr).with_context(|| tf!("{vol}: том обрезан", "{vol}: the volume is truncated"))?;
        let le32 = |o: usize| u32::from_le_bytes(hdr[o..o + 4].try_into().unwrap()) as u64;
        let mut add_size = if flags & 0x8000 != 0 && head_size >= 11 { le32(7) } else { 0 };
        match htype {
            0x73 => {
                p.solid |= flags & 0x0008 != 0;
                if flags & 0x0080 != 0 {
                    p.headers_encrypted = true;
                    return Ok(false);
                }
            }
            0x74 => {
                if (crc32_all(&hdr[2..]) & 0xffff) as u16 != crc16 {
                    bail!(tf!("{vol}: повреждён заголовок файла (смещение {pos})", "{vol}: damaged file header (offset {pos})"));
                }
                let mut pack = le32(7);
                let mut unp = le32(11);
                let name_size = u16::from_le_bytes([hdr[26], hdr[27]]) as usize;
                let mut name_at = 32;
                if flags & 0x100 != 0 {
                    pack |= le32(32) << 32;
                    unp |= le32(36) << 32;
                    name_at = 40;
                }
                add_size = pack;
                let raw = hdr.get(name_at..name_at + name_size).context(t!("повреждён заголовок RAR", "the RAR header is damaged"))?;
                let raw = raw.split(|&b| b == 0).next().unwrap_or(raw);
                let name = util::decode_legacy(raw, space::oem_codepage()).replace('\\', "/");
                p.solid |= flags & 0x10 != 0;
                let item = Item {
                    name,
                    size: unp,
                    is_dir: flags & 0xe0 == 0xe0,
                    encrypted: flags & 0x04 != 0,
                    segs: vec![(vi, pos + head_size, pack)],
                    continues: false,
                    mtime: None,
                };
                add_item(&mut p.items, item, flags & 0x01 != 0, flags & 0x02 != 0, &vol)?;
            }
            0x7b => return Ok(flags & 0x0001 != 0),
            _ => {}
        }
        pos += head_size + add_size;
    }
    // В старых томах может не быть блока конца архива.
    Ok(p.items.last().is_some_and(|it| it.continues))
}

struct Crc(u32);
impl Crc {
    fn update(&mut self, data: &[u8]) {
        let mut c = !self.0;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            }
        }
        self.0 = !c;
    }
    fn finalize(self) -> u32 {
        self.0
    }
}
fn crc32(data: &[u8]) -> Crc {
    let mut c = Crc(0);
    c.update(data);
    c
}
fn crc32_all(data: &[u8]) -> u32 {
    crc32(data).finalize()
}

/// Все тома архива по порядку.
fn volume_paths(path: &Path) -> Result<Vec<PathBuf>> {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_lowercase();
    // имя.partN.rar
    if let Some(stem) = lower.strip_suffix(".rar") {
        if let Some(pos) = stem.rfind(".part") {
            let digits = &stem[pos + 5..];
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                let base = &name[..pos];
                let width = digits.len();
                let mut vols = Vec::new();
                loop {
                    let p = dir.join(format!("{base}.part{:0width$}.rar", vols.len() + 1));
                    if !p.is_file() {
                        break;
                    }
                    vols.push(p);
                }
                if vols.is_empty() {
                    bail!(tf!(
                        "не найден первый том: {base}.part{:0width$}.rar",
                        "first volume not found: {base}.part{:0width$}.rar",
                        1
                    ));
                }
                return Ok(vols);
            }
        }
    }
    // имя.rar + имя.r00, имя.r01, …
    let ext_pos = name.rfind('.').unwrap_or(name.len());
    let ext = lower[ext_pos..].to_string();
    let base = &name[..ext_pos];
    let is_rnn = ext.len() == 4 && (ext.starts_with(".r") || ext.starts_with(".s")) && ext[2..].chars().all(|c| c.is_ascii_digit());
    if ext == ".rar" || is_rnn {
        let first = dir.join(format!("{base}.rar"));
        if dir.join(format!("{base}.r00")).is_file() && first.is_file() {
            let mut vols = vec![first];
            for letter in ['r', 's', 't'] {
                for n in 0..100 {
                    let p = dir.join(format!("{base}.{letter}{n:02}"));
                    if !p.is_file() {
                        return Ok(vols);
                    }
                    vols.push(p);
                }
            }
            return Ok(vols);
        }
    }
    Ok(vec![path.to_path_buf()])
}

fn parse_all(vols: &[PathBuf]) -> Result<Parsed> {
    let mut p = Parsed::default();
    let mut not_last = false;
    for (vi, v) in vols.iter().enumerate() {
        let Some((start, version)) = find_signature(v)? else {
            bail!(tf!("{}: не похоже на том RAR", "{}: does not look like a RAR volume", v.display()));
        };
        if vi == 0 {
            p.version = version;
        } else if version != p.version {
            bail!(tf!("{}: том другой версии RAR", "{}: volume of a different RAR version", v.display()));
        }
        not_last = if version == 5 { parse_rar5_volume(v, vi, start, &mut p)? } else { parse_rar4_volume(v, vi, start, &mut p)? };
        if p.headers_encrypted {
            return Ok(p);
        }
    }
    if not_last {
        bail!(tf!(
            "не хватает томов: после {} должен быть следующий",
            "volumes are missing: there should be another one after {}",
            vols.last().and_then(|v| v.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        ));
    }
    Ok(p)
}

fn rar_err(e: UnrarError) -> anyhow::Error {
    match e.code {
        Code::MissingPassword => EzError::NeedPassword.into(),
        Code::BadPassword => EzError::WrongPassword.into(),
        Code::BadData => anyhow!(t!("данные повреждены (или неверный пароль)", "the data is damaged (or the password is wrong)")),
        Code::EOpen => anyhow!(t!(
            "не удалось открыть том архива — все тома на месте?",
            "could not open an archive volume: are all volumes present?"
        )),
        Code::ECreate => {
            anyhow!(t!("не удалось создать файл в папке назначения", "could not create a file in the destination folder"))
        }
        Code::EWrite => anyhow!(t!("ошибка записи — закончилось место на диске?", "write error: is the disk full?")),
        Code::BadArchive => anyhow!(t!("архив повреждён", "the archive is damaged")),
        Code::UnknownFormat => anyhow!(t!("неизвестный формат RAR", "unknown RAR format")),
        _ => anyhow!("RAR: {e}"),
    }
}

/// Путь для UnRAR: длинные пути (≥ 240 символов) — с префиксом `\\?\`, иначе Windows их не откроет.
fn ffi_path(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let len = p.as_os_str().encode_wide().count();
        let s = p.to_string_lossy();
        if len >= 240 && !s.starts_with(r"\\?\") {
            return match s.strip_prefix(r"\\") {
                Some(unc) => PathBuf::from(format!(r"\\?\UNC\{unc}")),
                None => PathBuf::from(format!(r"\\?\{s}")),
            };
        }
    }
    p.to_path_buf()
}

fn open_archive<'a>(first: &'a Path, pw: &'a Option<Vec<u8>>) -> unrar::Archive<'a> {
    match pw {
        Some(p) => unrar::Archive::with_password(first, p),
        None => unrar::Archive::new(first),
    }
}

/// Список записей, как его видит UnRAR (имена, папки, размеры).
type Listed = (String, bool, u64, bool, Option<std::time::SystemTime>);

fn dos_time(t: u32) -> Option<std::time::SystemTime> {
    util::local_time(
        ((t >> 25) & 0x7f) as i32 + 1980,
        (t >> 21) & 0xf,
        (t >> 16) & 0x1f,
        (t >> 11) & 0x1f,
        (t >> 5) & 0x3f,
        (t & 0x1f) * 2,
    )
}

fn unrar_list(first: &Path, password: Option<&str>) -> Result<Vec<Listed>> {
    let pw = password.map(space::ansi_bytes);
    let first = ffi_path(first);
    let list = open_archive(&first, &pw).open_for_listing().map_err(rar_err)?;
    let mut out = Vec::new();
    for h in list {
        let h = h.map_err(rar_err)?;
        out.push((
            h.filename.to_string_lossy().replace('\\', "/"),
            h.is_directory(),
            h.unpacked_size,
            h.is_encrypted(),
            dos_time(h.file_time),
        ));
    }
    Ok(out)
}

/// Отпечаток архива — тот же, что у Python-версии EasyZip.
fn fingerprint(items: &[Item]) -> String {
    let text = items
        .iter()
        .map(|it| {
            let segs = it.segs.iter().map(|(v, o, l)| format!("({v}, {o}, {l})")).collect::<Vec<_>>().join(", ");
            format!("{}|{}|[{segs}]", it.name, it.size)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

struct FileRec {
    name: String,
    size: u64,
    packed: u64,
    item: usize,
    path: Option<PathBuf>,
    skip: bool,
}

pub struct RarJob {
    a: Analysis,
    vols: Vec<PathBuf>,
    state_path: PathBuf,
    state: Option<Value>,
    /// Записи в порядке архива (как их перечисляет UnRAR).
    items: Vec<Item>,
    /// Только файлы (без папок), индексы «done» — по этому списку.
    files: Vec<FileRec>,
    dir_paths: Vec<PathBuf>,
    done: HashSet<usize>,
    solid: bool,
    /// Читать архив можно только одному читателю.
    one_reader: bool,
    dict: u64,
    /// Смещения данных известны и совпадают с UnRAR — можно освобождать место.
    offsets_ok: bool,
}

pub fn analyze(path: &Path, settings: &Settings, _ctx: &Ctx) -> Result<Box<dyn Job>> {
    let vols = volume_paths(path)?;
    let first = vols[0].clone();
    let state_path = state::state_path(&first);
    let parsed = parse_all(&vols)?;
    let listed = unrar_list(&first, settings.password.as_deref())?;

    let mut notes = Vec::new();
    let offsets_ok = !parsed.headers_encrypted
        && parsed.items.len() == listed.len()
        && parsed.items.iter().zip(&listed).all(|(p, l)| p.is_dir == l.1 && (p.is_dir || p.size == l.2));
    if !offsets_ok && !parsed.headers_encrypted {
        notes.push(
            t!(
                "Не удалось сопоставить заголовки томов с UnRAR — доступна только обычная распаковка.",
                "Could not match the volume headers with UnRAR: only normal unpacking is available."
            )
            .into(),
        );
    }
    // Для работы берём список UnRAR (имена декодированы правильно), смещения — из разбора.
    let items: Vec<Item> = if offsets_ok {
        parsed.items.iter().zip(&listed).map(|(p, l)| Item { name: l.0.clone(), mtime: l.4, ..p.clone() }).collect()
    } else {
        listed
            .iter()
            .map(|l| Item { name: l.0.clone(), size: l.2, is_dir: l.1, encrypted: l.3, segs: vec![], continues: false, mtime: l.4 })
            .collect()
    };
    let vol_info: Vec<Value> = vols
        .iter()
        .map(|v| {
            json!([
                v.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                fs::metadata(v).map(|m| m.len()).unwrap_or(0)
            ])
        })
        .collect();
    let fp = fingerprint(&parsed.items);

    let saved = state::read(&state_path)?;
    let (dest, strip_saved, done, saved_meta) = match saved {
        Some(st) => {
            if st.magic != MAGIC {
                bail!(tf!(
                    "рядом с архивом лежит чужой файл состояния: {}",
                    "there is a foreign state file next to the archive: {}",
                    state_path.display()
                ));
            }
            if st.meta.get("fingerprint").and_then(Value::as_str) != Some(fp.as_str())
                || st.meta.get("volumes") != Some(&Value::Array(vol_info.clone()))
            {
                bail!(tf!(
                    "файл состояния {} относится к другому архиву",
                    "state file {} belongs to another archive",
                    state_path.display()
                ));
            }
            if st.meta.get("stream").and_then(Value::as_bool) == Some(true) {
                bail!(tf!(
                    "этот архив уже частично израсходован потоковой распаковкой, продолжить её нельзя. \
                     Всё, что успело распаковаться, лежит в {}. Если архив больше не нужен, удалите тома и {}",
                    "this archive was already partly consumed by streaming and cannot be continued. \
                     Everything that was unpacked is in {}. If you no longer need the archive, delete the volumes and {}",
                    state::get_str(&st.meta, "dest").unwrap_or_default(),
                    state_path.display()
                ));
            }
            let done: HashSet<usize> = st.meta["done"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_u64()).map(|v| v as usize).collect())
                .unwrap_or_default();
            let dest = PathBuf::from(state::get_str(&st.meta, "dest")?);
            let strip = st.meta.get("strip_root").and_then(Value::as_bool).unwrap_or(false);
            (dest, Some(strip), done, Some(st.meta))
        }
        None => (settings.dest.clone().unwrap_or_else(|| util::default_dest(&first)), None, HashSet::new(), None),
    };
    let resumed = saved_meta.is_some();
    let parts: Vec<Vec<String>> = items.iter().map(|it| util::safe_parts(&it.name)).collect();
    let strip_root = strip_saved
        .unwrap_or_else(|| util::strip_root_applies(parts.iter().zip(&items).map(|(p, it)| (p.as_slice(), it.is_dir)), &dest));

    let mut files = Vec::new();
    let mut dir_paths = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let path = util::final_path(&dest, &parts[i], strip_root);
        if it.is_dir {
            dir_paths.extend(path);
        } else {
            files.push(FileRec { name: it.name.clone(), size: it.size, packed: it.packed(), item: i, path, skip: false });
        }
    }
    let mut seen = HashSet::new();
    for f in files.iter_mut().rev() {
        if let Some(p) = &f.path {
            f.skip = !seen.insert(util::path_key(p));
        }
    }

    let mut a = Analysis {
        solid: parsed.solid,
        archive: first.clone(),
        parts: vols.clone(),
        format: format!(
            "RAR{}{}{}",
            parsed.version,
            if vols.len() > 1 {
                format!(", {}", util::plural(vols.len() as u64, t!("том", "volume"), t!("тома", "volumes"), t!("томов", "volumes")))
            } else {
                String::new()
            },
            if parsed.solid { t!(", сплошной", ", solid") } else { "" }
        ),
        dest: dest.clone(),
        strip_root,
        add_blocked: Some(
            t!(
                "в RAR добавлять нельзя: этот формат закрыт, его создаёт только WinRAR",
                "files cannot be added to RAR: the format is closed, only WinRAR creates it"
            )
            .into(),
        ),
        parts_size: vols.iter().map(|v| fs::metadata(v).map(|m| m.len()).unwrap_or(0)).sum(),
        notes,
        ..Default::default()
    };
    a.dirs = dir_paths.len() as u64;
    let mut units = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if done.contains(&i) {
            continue;
        }
        let write = if f.skip || f.path.is_none() { 0 } else { util::disk_cost(f.size) };
        if write > 0 {
            a.files += 1;
            a.unpacked += f.size;
            a.packed += f.packed;
            a.encrypted |= items[f.item].encrypted;
            if a.biggest.as_ref().is_none_or(|(_, s)| f.size > *s) {
                a.biggest = Some((f.name.clone(), f.size));
            }
        }
        let free = items[f.item].segs.iter().map(|s| s.2.saturating_sub(2 * SPARSE_UNIT)).sum();
        units.push(Unit { write, free });
    }
    units.push(Unit { write: a.dirs * util::CLUSTER, free: 0 });
    if resumed {
        a.resumed = Some((done.len() as u64, files.len() as u64));
    } else {
        let ps: Vec<&Path> = files.iter().filter(|f| !f.skip).filter_map(|f| f.path.as_deref()).collect();
        (a.conflicts, a.leftovers) = util::find_conflicts(ps);
    }
    let sparse = space::supports_sparse(&first);
    let (peak, total) = util::peak(units);
    let partial = |solid_needed: bool| -> Option<std::result::Result<u64, String>> {
        if parsed.solid != solid_needed {
            return None;
        }
        Some(if parsed.headers_encrypted {
            Err(t!(
                "в архиве зашифрованы даже заголовки (rar -hp) — неизвестно, где лежат данные файлов",
                "even the headers are encrypted (rar -hp), so the location of file data is unknown"
            )
            .into())
        } else if !offsets_ok {
            Err(t!("не удалось сопоставить заголовки томов", "could not match the volume headers").into())
        } else if !sparse {
            Err(t!(
                "диск с архивом не поддерживает разреженные файлы (нужна NTFS)",
                "the archive's drive does not support sparse files (NTFS is required)"
            )
            .into())
        } else {
            Ok(peak)
        })
    };
    let inplace = if parsed.solid {
        Some(Err(t!(
            "архив «сплошной»: файлы нельзя извлекать по отдельности — подходит потоковый режим",
            "solid archive: files cannot be extracted separately, streaming mode is suitable"
        )
        .into()))
    } else {
        partial(false)
    };
    finish_analysis(
        &mut a,
        Plan {
            inplace,
            streaming: partial(true),
            total,
            state_size: util::CLUSTER + files.len() as u64 * 8,
            normal_unavailable: resumed.then(|| {
                t!(
                    "распаковка на месте уже начата — её можно только продолжить",
                    "in-place unpacking was already started and can only be continued"
                )
                .into()
            }),
        },
    );
    Ok(Box::new(RarJob {
        a,
        vols,
        state_path,
        state: saved_meta.or_else(|| {
            Some(json!({
                "kind": format!("rar{}", parsed.version),
                "volumes": vol_info,
                "fingerprint": fp,
                "dest": dest.to_string_lossy(),
                "strip_root": strip_root,
                "done": [],
            }))
        }),
        items,
        files,
        dir_paths,
        done,
        solid: parsed.solid,
        // Заголовки зашифрованы — словарь неизвестен: считаем с запасом.
        dict: if parsed.headers_encrypted { 1 << 30 } else { parsed.dict },
        // Таблицы распаковщика RAR4 в библиотеке UnRAR общие и заполняются при первом
        // использовании: двум читателям сразу нельзя.
        one_reader: parsed.solid || parsed.version != 5,
        offsets_ok,
    }))
}

/// Сбрасывает файл на диск (временно снимая «только чтение», если UnRAR его выставил).
fn sync_path(p: &Path) -> Result<()> {
    let open = || OpenOptions::new().write(true).open(p);
    match open() {
        Ok(f) => f.sync_all()?,
        Err(_) => {
            let mut perm = fs::metadata(p)?.permissions();
            if perm.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                fs::set_permissions(p, perm.clone())?;
                open()?.sync_all()?;
                perm.set_readonly(true);
                fs::set_permissions(p, perm)?;
            } else {
                open()?.sync_all()?;
            }
        }
    }
    Ok(())
}

impl RarJob {
    fn release(&self, file_idx: usize, ctx: &Ctx) -> Result<()> {
        let it = &self.items[self.files[file_idx].item];
        for (vi, off, len) in &it.segs {
            space::punch_path(&self.vols[*vi], &[(*off, *len)])
                .with_context(|| tf!("не удалось освободить место в {}", "could not free space in {}", self.vols[*vi].display()))?;
            ctx.progress.add_freed(*len);
        }
        Ok(())
    }

    fn save_state(&mut self, stream: bool) -> Result<()> {
        let mut done: Vec<usize> = self.done.iter().copied().collect();
        done.sort_unstable();
        let meta = self.state.as_mut().expect("state");
        meta["done"] = json!(done);
        if stream {
            meta["stream"] = json!(true);
        }
        state::write(&self.state_path, MAGIC, meta, None)
    }

    /// Освобождает место из-под готовых файлов: сначала записываем состояние, потом выбиваем данные.
    fn flush(&mut self, pending: &mut Vec<usize>, stream: bool, ctx: &Ctx) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        self.save_state(stream)?;
        for i in pending.drain(..) {
            self.release(i, ctx)?;
        }
        Ok(())
    }

    fn extract_one(
        &self,
        header: unrar::OpenArchive<unrar::Process, unrar::CursorBeforeFile>,
        name: &str,
        size: u64,
        path: &Path,
        durable: bool,
        ctx: &Ctx,
    ) -> Result<unrar::OpenArchive<unrar::Process, unrar::CursorBeforeHeader>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Новый мелкий файл — сразу под своим именем: он готов почти мгновенно, а при ошибке удаляется.
        let direct = !durable && size <= util::SMALL as u64 && fs::symlink_metadata(path).is_err();
        let part = if direct { path.to_path_buf() } else { util::part_path(path) };
        if !direct {
            let _ = fs::remove_file(&part);
        }
        ctx.progress.set_current(name);
        let stop = AtomicBool::new(false);
        // Сколько байт этого файла уже учтено в общем ходе работы (файлы могут идти параллельно).
        let counted = AtomicU64::new(0);
        let count_to = |now: u64| {
            let before = counted.fetch_max(now, Ordering::Relaxed);
            ctx.progress.add(now.saturating_sub(before));
        };
        let extract = || header.extract_to(ffi_path(&part));
        // За тем, как растёт большой файл, следит отдельный поток: UnRAR пишет его сам.
        let result = if size <= WATCH_FROM {
            extract()
        } else {
            std::thread::scope(|s| {
                let watcher = s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        if let Ok(m) = fs::metadata(&part) {
                            count_to(m.len().min(size));
                        }
                        std::thread::park_timeout(Duration::from_millis(250));
                    }
                });
                let r = extract();
                stop.store(true, Ordering::Relaxed);
                // Разбудить сразу: иначе каждый файл стоил бы четверть секунды.
                watcher.thread().unpark();
                r
            })
        };
        let cursor = match result {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(rar_err(e).context(format!("«{name}»")));
            }
        };
        let got = fs::metadata(&part).map(|m| m.len()).unwrap_or(u64::MAX);
        if got != size {
            let _ = fs::remove_file(&part);
            bail!(tf!("«{name}»: UnRAR извлёк {got} байт вместо {size}", "“{name}”: UnRAR extracted {got} bytes instead of {size}"));
        }
        if durable {
            sync_path(&part)?;
        }
        if !direct && fs::rename(&part, path).is_err() {
            // Целевой файл мог остаться «только для чтения» с прошлой попытки.
            if let Ok(m) = fs::metadata(path) {
                let mut perm = m.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                let _ = fs::set_permissions(path, perm);
            }
            fs::rename(&part, path).with_context(|| tf!("не удалось записать {}", "could not write {}", path.display()))?;
        }
        count_to(size);
        Ok(cursor)
    }
}

impl RarJob {
    /// Извлечь файлы, не трогая архив: `targets[i]` — куда положить запись `i` (`None` — не нужна).
    ///
    /// В обычном архиве файлы независимы: несколько читателей идут по нему одновременно, и каждый
    /// берёт первый ещё не занятый файл. «Сплошной» и старый (RAR4) читает только один.
    fn extract_all(&self, mut targets: Vec<Option<PathBuf>>, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<()> {
        // Две записи с одним путём: остаётся последняя, как при распаковке по порядку.
        let mut last = HashMap::new();
        for i in 0..targets.len() {
            if let Some(old) = targets[i].as_deref().and_then(|p| last.insert(util::path_key(p), i)) {
                targets[old] = None;
            }
        }
        let Some(end) = targets.iter().rposition(Option::is_some) else { return Ok(()) };
        let left = AtomicUsize::new(last.len());
        let taken: Vec<AtomicBool> = targets.iter().map(|_| AtomicBool::new(false)).collect();
        let first = ffi_path(&self.vols[0]);
        let pw = password.map(space::ansi_bytes);
        let fit = (space::free_memory() / 2 / self.dict.max(1 << 20)).max(1) as usize;
        let readers = if self.one_reader { 1 } else { workers::count(&self.vols[0], dest).min(fit).min(last.len()) };
        workers::each(
            readers,
            readers,
            ctx,
            || Ok(()),
            |_, _, ctx| {
                // UnRAR при открытии трогает общее состояние библиотеки — открываем по одному.
                static OPENING: Mutex<()> = Mutex::new(());
                let opening = OPENING.lock().unwrap();
                let mut cursor = open_archive(&first, &pw).open_for_processing().map_err(rar_err)?;
                let mut next = cursor.read_header().map_err(rar_err)?;
                drop(opening);
                let mut idx = 0usize;
                while let Some(header) = next {
                    // После пропуска файла, разбитого между томами, UnRAR отдаёт заголовок его
                    // продолжения в следующем томе — это не новая запись, пропускаем.
                    if header.entry().is_split_before() {
                        cursor = header.skip().map_err(rar_err)?;
                        next = cursor.read_header().map_err(rar_err)?;
                        continue;
                    }
                    let i = idx;
                    idx += 1;
                    if i > end || left.load(Ordering::Relaxed) == 0 {
                        return Ok(());
                    }
                    ctx.check()?;
                    let it = &self.items[i];
                    if header.entry().filename.to_string_lossy().replace('\\', "/") != it.name {
                        bail!(t!(
                            "архив изменился после открытия — откройте его заново",
                            "the archive changed after it was opened: open it again"
                        ));
                    }
                    cursor = match &targets[i] {
                        Some(p) if !taken[i].swap(true, Ordering::Relaxed) => {
                            left.fetch_sub(1, Ordering::Relaxed);
                            self.extract_one(header, &it.name, it.size, p, false, ctx)?
                        }
                        _ => header.skip().map_err(rar_err)?,
                    };
                    next = cursor.read_header().map_err(rar_err)?;
                }
                Ok(())
            },
        )?;
        // Архив кончился раньше, чем обещал анализ.
        if left.load(Ordering::Relaxed) > 0 {
            bail!(t!(
                "архив изменился после открытия — откройте его заново",
                "the archive changed after it was opened: open it again"
            ));
        }
        Ok(())
    }

    /// Один проход UnRAR по архиву с освобождением места по ходу. Возвращает, сколько файлов встретилось.
    /// Архив закрывается при выходе (в том числе по ошибке).
    fn process(
        &mut self,
        mut cursor: unrar::OpenArchive<unrar::Process, unrar::CursorBeforeHeader>,
        stream: bool,
        pending: &mut Vec<usize>,
        ctx: &Ctx,
    ) -> Result<usize> {
        let mut item_idx = 0usize;
        let mut file_idx = 0usize;
        let mut pending_bytes = 0u64;
        loop {
            let Some(header) = cursor.read_header().map_err(rar_err)? else { break };
            // После пропуска файла, разбитого между томами, UnRAR отдаёт заголовок его
            // продолжения в следующем томе — это не новая запись, пропускаем.
            if header.entry().is_split_before() {
                cursor = header.skip().map_err(rar_err)?;
                continue;
            }
            let Some(item) = self.items.get(item_idx) else {
                bail!(t!("UnRAR показал больше записей, чем при анализе", "UnRAR reported more entries than during analysis"))
            };
            item_idx += 1;
            let entry = header.entry();
            let name = entry.filename.to_string_lossy().replace('\\', "/");
            if entry.is_directory() != item.is_dir || (!item.is_dir && entry.unpacked_size != item.size) || name != item.name {
                bail!(t!("архив изменился после анализа — запустите заново", "the archive changed after analysis: start again"));
            }
            if item.is_dir {
                cursor = header.skip().map_err(rar_err)?;
                continue;
            }
            let fi = file_idx;
            file_idx += 1;
            let rec = &self.files[fi];
            if self.done.contains(&fi) || rec.skip || rec.path.is_none() {
                cursor = header.skip().map_err(rar_err)?;
                if self.done.insert(fi) {
                    pending.push(fi);
                }
                continue;
            }
            if ctx.cancelled() {
                return Err(EzError::Cancelled.into());
            }
            let path = rec.path.clone().expect("path");
            cursor = self.extract_one(header, &rec.name, rec.size, &path, true, ctx)?;
            self.done.insert(fi);
            pending.push(fi);
            pending_bytes += self.files[fi].packed;
            if pending_bytes >= FLUSH_BYTES || pending.len() >= FLUSH_FILES {
                self.flush(pending, stream, ctx)?;
                pending_bytes = 0;
            }
        }
        Ok(file_idx)
    }
}

impl Job for RarJob {
    fn analysis(&self) -> &Analysis {
        &self.a
    }

    fn stream_plan(&self, sel: &crate::Selection) -> Vec<crate::StreamItem> {
        let done: HashSet<usize> = self.done.iter().map(|&fi| self.files[fi].item).collect();
        self.items
            .iter()
            .enumerate()
            .filter(|(i, _)| !done.contains(i))
            .filter_map(|(_, it)| {
                sel.target(&it.name).map(|rel| crate::StreamItem { rel, is_dir: it.is_dir, size: it.size, mtime: it.mtime })
            })
            .collect()
    }

    fn stream_selected(
        &mut self,
        sel: &crate::Selection,
        password: Option<&str>,
        ctx: &Ctx,
        sink: &mut dyn crate::StreamSink,
    ) -> Result<()> {
        let done: HashSet<usize> = self.done.iter().map(|&fi| self.files[fi].item).collect();
        let targets: Vec<Option<String>> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| if done.contains(&i) || it.is_dir { None } else { sel.target(&it.name) })
            .collect();
        let Some(last) = targets.iter().rposition(Option::is_some) else { return Ok(()) };
        if password.is_none() && targets.iter().zip(&self.items).any(|(t, it)| t.is_some() && it.encrypted) {
            return Err(EzError::NeedPassword.into());
        }
        let first = ffi_path(&self.vols[0]);
        let pw = password.map(space::ansi_bytes);
        let mut cursor = open_archive(&first, &pw).open_for_processing().map_err(rar_err)?;
        let mut idx = 0usize;
        while idx <= last {
            let Some(header) = cursor.read_header().map_err(rar_err)? else { break };
            if header.entry().is_split_before() {
                cursor = header.skip().map_err(rar_err)?;
                continue;
            }
            let i = idx;
            idx += 1;
            if header.entry().filename.to_string_lossy().replace('\\', "/") != self.items[i].name {
                bail!(t!(
                    "архив изменился после открытия — откройте его заново",
                    "the archive changed after it was opened: open it again"
                ));
            }
            let Some(rel) = &targets[i] else {
                cursor = header.skip().map_err(rar_err)?;
                continue;
            };
            ctx.check()?;
            ctx.progress.set_current(&self.items[i].name);
            sink.begin(rel)?;
            let mut failure: Option<anyhow::Error> = None;
            let r = header.stream(|chunk| {
                if ctx.cancelled() {
                    failure = Some(EzError::Cancelled.into());
                    return false;
                }
                match sink.data(chunk) {
                    Ok(()) => {
                        ctx.progress.add(chunk.len() as u64);
                        true
                    }
                    Err(e) => {
                        failure = Some(e);
                        false
                    }
                }
            });
            if let Some(e) = failure {
                return Err(e);
            }
            cursor = r.map_err(|e| rar_err(e).context(format!("«{}»", self.items[i].name)))?;
            sink.end()?;
        }
        Ok(())
    }

    fn entries(&self) -> Vec<crate::Entry> {
        let done: HashSet<usize> = self.done.iter().map(|&fi| self.files[fi].item).collect();
        self.items
            .iter()
            .enumerate()
            .filter(|(i, _)| !done.contains(i))
            .map(|(_, it)| crate::Entry {
                path: crate::entry_path(&it.name),
                is_dir: it.is_dir,
                size: it.size,
                packed: (!it.segs.is_empty() && !it.is_dir).then(|| it.packed()),
                mtime: it.mtime,
                encrypted: it.encrypted,
            })
            .collect()
    }

    fn extract_selected(&mut self, sel: &crate::Selection, dest: &Path, password: Option<&str>, ctx: &Ctx) -> Result<Vec<PathBuf>> {
        let done: HashSet<usize> = self.done.iter().map(|&fi| self.files[fi].item).collect();
        let mut targets: Vec<Option<PathBuf>> = vec![None; self.items.len()];
        let mut total = 0;
        let mut need_password = false;
        for (i, it) in self.items.iter().enumerate() {
            if done.contains(&i) {
                continue;
            }
            let Some(p) = sel.dest_path(&it.name, dest) else { continue };
            if it.is_dir {
                fs::create_dir_all(&p)?;
            } else {
                total += it.size;
                need_password |= it.encrypted;
                targets[i] = Some(p);
            }
        }
        if need_password && password.is_none() {
            return Err(EzError::NeedPassword.into());
        }
        ctx.progress.reset(total);
        let out = targets.iter().flatten().cloned().collect();
        self.extract_all(targets, dest, password, ctx)?;
        Ok(out)
    }

    fn run(&mut self, o: &RunOptions, ctx: &Ctx) -> Result<()> {
        if !o.overwrite && !self.a.conflicts.is_empty() {
            bail!(t!(
                "в папке назначения уже есть файлы из архива — включите замену или выберите другую папку",
                "the destination folder already has files from the archive: allow replacing or choose another folder"
            ));
        }
        let freeing = match o.mode {
            Mode::InPlace if self.solid => {
                bail!(t!("архив «сплошной» — выберите потоковый режим", "solid archive: choose streaming mode"))
            }
            Mode::Streaming if !self.solid => {
                bail!(t!("для этого архива подходит режим «На месте»", "the “In place” mode suits this archive"))
            }
            Mode::InPlace | Mode::Streaming => {
                if !self.offsets_ok {
                    bail!(t!(
                        "для этого архива доступна только обычная распаковка",
                        "only normal unpacking is available for this archive"
                    ));
                }
                true
            }
            Mode::Normal => false,
        };
        let stream = o.mode == Mode::Streaming;
        if self.a.encrypted && o.password.is_none() {
            return Err(EzError::NeedPassword.into());
        }
        ctx.progress.reset(self.a.unpacked);
        fs::create_dir_all(&self.a.dest)?;
        // Временная папка Python-версии EasyZip, если та была прервана: в ней только
        // недоделанная партия, эти файлы не отмечены готовыми и будут распакованы заново.
        let py_staging = self.a.dest.join(".easyzip-staging");
        if py_staging.is_dir() {
            let _ = fs::remove_dir_all(&py_staging);
        }
        if freeing {
            // Состояние записывается перед первым освобождением места (в flush).
            // При продолжении ещё раз освобождаем уже готовое — на случай сбоя
            // между записью состояния и освобождением.
            let already: Vec<usize> = self.done.iter().copied().collect();
            for i in already {
                self.release(i, ctx)?;
            }
            let first = ffi_path(&self.vols[0]);
            let pw = o.password.as_deref().map(space::ansi_bytes);
            let cursor = open_archive(&first, &pw).open_for_processing().map_err(rar_err)?;
            let mut pending: Vec<usize> = Vec::new();
            let outcome = self.process(cursor, stream, &mut pending, ctx);
            self.flush(&mut pending, stream, ctx)?;
            let file_count = outcome?;
            if file_count != self.files.len() {
                bail!(tf!(
                    "UnRAR показал меньше файлов, чем при анализе ({file_count} из {})",
                    "UnRAR reported fewer files than during analysis ({file_count} of {})",
                    self.files.len()
                ));
            }
        } else {
            let mut targets = vec![None; self.items.len()];
            for f in self.files.iter().filter(|f| !f.skip) {
                targets[f.item] = f.path.clone();
            }
            self.extract_all(targets, &self.a.dest, o.password.as_deref(), ctx)?;
        }
        for d in &self.dir_paths {
            let _ = fs::create_dir_all(d);
        }
        if freeing || !o.keep_archive {
            remove_archive(&self.vols, freeing.then_some(self.state_path.as_path()), ctx);
        }
        Ok(())
    }
}
