//! Собрать программу установки: к easyzip-setup.exe приложить easyzip.exe и easyzip-cli.exe.
//!
//! ```text
//! cargo build --release
//! cargo run --release --example make_setup            # → dist\EasyZip-Setup-<версия>.exe
//! cargo run --release --example make_setup -- ПАПКА_СБОРКИ ФАЙЛ_УСТАНОВЩИКА [--fast]
//! ```
//! Строение файла описано в src/bin/easyzip-setup/payload.rs.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const HEAD: &[u8; 8] = b"EZPAYLD1";
const TAIL: &[u8; 8] = b"EZSETUP1";
const FILES: &[&str] = &["easyzip.exe", "easyzip-cli.exe"];

fn main() {
    if let Err(e) = run() {
        eprintln!("Ошибка: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fast = args.iter().any(|a| a == "--fast");
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let build = pos.first().map(PathBuf::from).unwrap_or_else(|| {
        let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));
        target.join("release")
    });
    let out = pos
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("dist").join(format!("EasyZip-Setup-{}.exe", env!("CARGO_PKG_VERSION"))));

    let stub = build.join("easyzip-setup.exe");
    let mut stub_bytes = std::fs::read(&stub).map_err(|e| format!("{}: {e}", stub.display()))?;
    if stub_bytes.len() >= 16 && &stub_bytes[stub_bytes.len() - 8..] == TAIL {
        return Err(format!("{} уже содержит файлы программы", stub.display()));
    }
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = out.with_extension("exe.part");
    let mut w = BufWriter::new(File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?);
    let start = stub_bytes.len() as u64;
    w.write_all(&stub_bytes).map_err(io)?;
    stub_bytes.clear();
    w.write_all(HEAD).map_err(io)?;
    w.write_all(&(FILES.len() as u32).to_le_bytes()).map_err(io)?;
    let level = if fast { 3 } else { 19 };
    for name in FILES {
        let path = build.join(name);
        let data = read(&path)?;
        let packed = zstd::bulk::compress(&data, level).map_err(|e| format!("сжатие {name}: {e}"))?;
        w.write_all(&(name.len() as u16).to_le_bytes()).map_err(io)?;
        w.write_all(name.as_bytes()).map_err(io)?;
        w.write_all(&(data.len() as u64).to_le_bytes()).map_err(io)?;
        w.write_all(&(packed.len() as u64).to_le_bytes()).map_err(io)?;
        w.write_all(&packed).map_err(io)?;
        println!("{name}: {} → {}", mb(data.len() as u64), mb(packed.len() as u64));
    }
    w.write_all(&start.to_le_bytes()).map_err(io)?;
    w.write_all(TAIL).map_err(io)?;
    let mut f = w.into_inner().map_err(|e| e.to_string())?;
    f.flush().map_err(io)?;
    let len = f.seek(SeekFrom::End(0)).map_err(io)?;
    drop(f);
    std::fs::rename(&tmp, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("Готово: {} ({})", out.display(), mb(len));
    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let mut v = Vec::new();
    File::open(path).and_then(|mut f| f.read_to_end(&mut v)).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(v)
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn mb(n: u64) -> String {
    format!("{:.1} МБ", n as f64 / 1048576.0)
}
