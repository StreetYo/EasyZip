//! Настройки окна: `settings.json` рядом с папкой журнала (в проверках — внутри неё).

use easyzip::journal;
use serde_json::{Map, Value};

fn read() -> Map<String, Value> {
    let text = journal::settings_path().and_then(|p| std::fs::read(p).ok());
    match text.and_then(|b| serde_json::from_slice(&b).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

pub fn get(key: &str) -> Value {
    read().remove(key).unwrap_or(Value::Null)
}

/// Записать одно значение, не трогая остальные (`null` — убрать его).
pub fn set(key: &str, value: Value) {
    let Some(p) = journal::settings_path() else { return };
    let mut all = read();
    if value.is_null() {
        if all.remove(key).is_none() {
            return;
        }
    } else {
        all.insert(key.into(), value);
    }
    let saved = p.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&p, Value::Object(all).to_string()));
    if let Err(e) = saved {
        journal::warn(tf!("Не удалось сохранить настройки {}: {e}", "Could not save the settings {}: {e}", p.display()));
    }
}
