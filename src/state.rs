//! Файл состояния `<архив>.easyzip`: позволяет продолжить прерванную распаковку.
//!
//! Формат (совместим с Python-версией EasyZip): строка-признак, JSON в одну строку,
//! затем, если есть, `\n` и двоичные данные (например, копия оглавления ZIP).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

pub struct State {
    pub magic: String,
    pub meta: Value,
    pub blob: Vec<u8>,
}

pub fn state_path(first_part: &Path) -> PathBuf {
    let mut s = first_part.as_os_str().to_os_string();
    s.push(".easyzip");
    PathBuf::from(s)
}

pub fn read(path: &Path) -> Result<Option<State>> {
    let data = match fs::read(path) {
        Ok(d) => d,
        // Файла нет — или быть не может: имя архива и так предельной длины.
        Err(_) if !path.exists() => return Ok(None),
        Err(e) => return Err(e).with_context(|| tf!("не удалось прочитать {}", "could not read {}", path.display())),
    };
    let Some(nl) = data.iter().position(|&b| b == b'\n') else {
        bail!(tf!("{} — не файл состояния EasyZip", "{} is not an EasyZip state file", path.display()));
    };
    let magic = String::from_utf8_lossy(&data[..nl]).trim().to_string();
    if !magic.starts_with("EASYZIP-") {
        bail!(tf!("{} — не файл состояния EasyZip", "{} is not an EasyZip state file", path.display()));
    }
    let rest = &data[nl + 1..];
    let (json, blob) = match rest.iter().position(|&b| b == b'\n') {
        Some(p) => (&rest[..p], rest[p + 1..].to_vec()),
        None => (rest, Vec::new()),
    };
    let meta: Value = serde_json::from_slice(json)
        .with_context(|| tf!("файл состояния {} повреждён", "state file {} is damaged", path.display()))?;
    Ok(Some(State { magic, meta, blob }))
}

/// Атомарно записывает состояние и сбрасывает его на диск.
pub fn write(path: &Path, magic: &str, meta: &Value, blob: Option<&[u8]>) -> Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp).with_context(|| tf!("не удалось создать {}", "could not create {}", tmp.display()))?;
        f.write_all(magic.as_bytes())?;
        f.write_all(b"\n")?;
        f.write_all(serde_json::to_string(meta)?.as_bytes())?;
        if let Some(b) = blob {
            f.write_all(b"\n")?;
            f.write_all(b)?;
        }
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn get_u64(v: &Value, key: &str) -> Result<u64> {
    v.get(key).and_then(Value::as_u64).with_context(|| tf!("в файле состояния нет поля {key}", "the state file has no field {key}"))
}

pub fn get_str(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| tf!("в файле состояния нет поля {key}", "the state file has no field {key}"))
}
