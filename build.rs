//! Сборка под Windows: библиотека реестра для UnRAR и ресурсы программ — значки, сведения
//! о версии и манифест (без манифеста Windows считает программу установки «старым
//! установщиком» и требует для неё права администратора).

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // UnRAR использует реестр и криптографию Windows, а unrar_sys не подключает advapi32 сам.
    println!("cargo:rustc-link-lib=advapi32");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        if let Err(e) = resources() {
            println!("cargo:warning=ресурсы Windows (значки, версия) не встроены: {e}");
        }
    }
}

/// Программы пакета: имя, описание файла (по-русски и по-английски) и нужен ли значок архива.
const BINS: &[(&str, [&str; 2], bool)] = &[
    ("easyzip", ["EasyZip — файловый менеджер и распаковка архивов", "EasyZip: file manager and archive unpacker"], true),
    ("easyzip-cli", ["EasyZip — распаковка архивов из командной строки", "EasyZip: command line archive unpacker"], false),
    ("easyzip-setup", ["Установка EasyZip", "EasyZip Setup"], false),
];

fn resources() -> Result<(), String> {
    let out = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| e.to_string())?);
    let rc = find_rc().ok_or("не найден rc.exe из Windows SDK")?;
    let app_ico = out.join("easyzip.ico");
    let doc_ico = out.join("archive.ico");
    std::fs::write(&app_ico, ico(app_pixel)).map_err(|e| e.to_string())?;
    std::fs::write(&doc_ico, ico(doc_pixel)).map_err(|e| e.to_string())?;
    let manifest = out.join("app.manifest");
    std::fs::write(&manifest, MANIFEST).map_err(|e| e.to_string())?;

    let ver = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let (major, minor, patch) = (ver("CARGO_PKG_VERSION_MAJOR"), ver("CARGO_PKG_VERSION_MINOR"), ver("CARGO_PKG_VERSION_PATCH"));
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let fwd = |p: &Path| p.to_string_lossy().replace('\\', "/");

    for &(bin, descriptions, doc_icon) in BINS {
        let mut text = String::from("#pragma code_page(65001)\n");
        text += &format!("1 ICON \"{}\"\n", fwd(&app_ico));
        if doc_icon {
            text += &format!("2 ICON \"{}\"\n", fwd(&doc_ico));
        }
        text += &format!("1 24 \"{}\"\n", fwd(&manifest));
        // Сведения о файле на двух языках: какой показать, Windows выбирает по языку системы.
        for (description, lang, sub) in [(descriptions[0], 0x19, 1), (descriptions[1], 0x09, 1)] {
            let code = sub << 10 | lang;
            text += &format!(
                "LANGUAGE {lang}, {sub}\n1 VERSIONINFO\nFILEVERSION {major},{minor},{patch},0\nPRODUCTVERSION {major},{minor},{patch},0\n\
             FILEFLAGSMASK 0x3F\nFILEFLAGS 0\nFILEOS 0x40004\nFILETYPE 1\nFILESUBTYPE 0\nBEGIN\n\
             BLOCK \"StringFileInfo\"\nBEGIN\nBLOCK \"{code:04X}04B0\"\nBEGIN\n\
             VALUE \"CompanyName\", \"EasyZip\"\n\
             VALUE \"FileDescription\", \"{description}\"\n\
             VALUE \"FileVersion\", \"{version}\"\n\
             VALUE \"InternalName\", \"{bin}\"\n\
             VALUE \"OriginalFilename\", \"{bin}.exe\"\n\
             VALUE \"ProductName\", \"EasyZip\"\n\
             VALUE \"ProductVersion\", \"{version}\"\n\
             END\nEND\nBLOCK \"VarFileInfo\"\nBEGIN\nVALUE \"Translation\", {code}, 1200\nEND\nEND\n"
            );
        }
        let rc_file = out.join(format!("{bin}.rc"));
        let res_file = out.join(format!("{bin}.res"));
        std::fs::write(&rc_file, text).map_err(|e| e.to_string())?;
        let status = std::process::Command::new(&rc)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_file)
            .status()
            .map_err(|e| format!("{}: {e}", rc.display()))?;
        if !status.success() {
            return Err(format!("rc.exe завершился с ошибкой для {bin}"));
        }
        println!("cargo:rustc-link-arg-bin={bin}={}", res_file.display());
    }
    Ok(())
}

/// rc.exe из самого свежего Windows SDK.
fn find_rc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RC").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let roots = [r"C:\Program Files (x86)\Windows Kits\10\bin", r"C:\Program Files\Windows Kits\10\bin"];
    for root in roots {
        let Ok(dir) = std::fs::read_dir(root) else { continue };
        let mut versions: Vec<(Vec<u32>, PathBuf)> = dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let ver: Vec<u32> = name.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
                let rc = e.path().join(arch).join("rc.exe");
                rc.is_file().then_some((ver, rc))
            })
            .collect();
        versions.sort();
        if let Some((_, rc)) = versions.pop() {
            return Some(rc);
        }
        let flat = Path::new(root).join(arch).join("rc.exe");
        if flat.is_file() {
            return Some(flat);
        }
    }
    None
}

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;

// ------------------------------------------------------------------------------------- значки

type Rgba = [f32; 4];

/// Значок программы — тот же рисунок, что и значок окна (src/gui/mod.rs, `icon`), в
/// координатах 64×64.
fn app_pixel(x: f32, y: f32) -> Rgba {
    if !(8.0..56.0).contains(&x) || !(6.0..58.0).contains(&y) {
        return [0.0; 4];
    }
    let zip = (29.0..35.0).contains(&x) && ((y / 3.0).floor() as i32) % 2 == 0;
    if zip {
        return rgba([255, 255, 255, 230]);
    }
    let band = (((y - 6.0) / 13.0).floor() as usize).min(3);
    rgba([[52, 120, 246, 255], [74, 140, 250, 255], [110, 165, 252, 255], [160, 196, 253, 160]][band])
}

/// Значок архивов, открываемых в EasyZip: лист с загнутым углом и «молнией».
fn doc_pixel(x: f32, y: f32) -> Rgba {
    let (l, r, t, b, fold) = (11.0, 53.0, 4.0, 60.0, 13.0);
    if !(l..r).contains(&x) || !(t..b).contains(&y) {
        return [0.0; 4];
    }
    let corner_x = r - fold;
    let corner_y = t + fold;
    if x >= corner_x && y < corner_y {
        // Загнутый угол: над диагональю — пусто, под ней — отворот.
        if x - corner_x > y - t {
            return [0.0; 4];
        }
        let edge = (x - corner_x - (y - t)).abs() < 1.5 || x >= r - 1.5 || y >= corner_y - 1.5;
        return if edge { rgba([120, 128, 140, 255]) } else { rgba([214, 220, 230, 255]) };
    }
    let border = x < l + 1.5 || x >= r - 1.5 || y < t + 1.5 || y >= b - 1.5;
    if border || (x >= corner_x && (x - corner_x - (y - t)).abs() < 1.5 && y < corner_y) {
        return rgba([120, 128, 140, 255]);
    }
    if (18.0..46.0).contains(&x) && (26.0..54.0).contains(&y) {
        let zip = (29.0..35.0).contains(&x) && ((y / 3.0).floor() as i32) % 2 == 0;
        if zip {
            return rgba([255, 255, 255, 255]);
        }
        let band = (((y - 26.0) / 10.0).floor() as usize).min(2);
        return rgba([[52, 120, 246, 255], [74, 140, 250, 255], [110, 165, 252, 255]][band]);
    }
    rgba([250, 251, 253, 255])
}

fn rgba(c: [u8; 4]) -> Rgba {
    [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0, c[3] as f32 / 255.0]
}

/// Растр size×size с усреднением по 8×8 точкам на пиксель (сглаживание краёв).
fn render(pixel: fn(f32, f32) -> Rgba, size: u32) -> Vec<[u8; 4]> {
    const SS: u32 = 8;
    let scale = 64.0 / size as f32;
    let mut out = Vec::with_capacity((size * size) as usize);
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) * scale;
                    let c = pixel(x, y);
                    for i in 0..3 {
                        acc[i] += c[i] * c[3];
                    }
                    acc[3] += c[3];
                }
            }
            let n = (SS * SS) as f32;
            let a = acc[3] / n;
            let ch = |i: usize| if acc[3] > 0.0 { (acc[i] / acc[3] * 255.0).round() as u8 } else { 0 };
            out.push([ch(0), ch(1), ch(2), (a * 255.0).round() as u8]);
        }
    }
    out
}

/// Файл .ico с 32-битными точечными рисунками всех обычных размеров.
fn ico(pixel: fn(f32, f32) -> Rgba) -> Vec<u8> {
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 96, 256];
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let px = render(pixel, s);
            let mask_row = s.div_ceil(32) * 4;
            let mut d = Vec::new();
            for v in [40u32, s, s * 2] {
                d.extend_from_slice(&v.to_le_bytes());
            }
            d.extend_from_slice(&1u16.to_le_bytes());
            d.extend_from_slice(&32u16.to_le_bytes());
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&(s * s * 4 + mask_row * s).to_le_bytes());
            d.extend_from_slice(&[0u8; 16]);
            for y in (0..s).rev() {
                for x in 0..s {
                    let [r, g, b, a] = px[(y * s + x) as usize];
                    d.extend_from_slice(&[b, g, r, a]);
                }
            }
            d.extend(std::iter::repeat_n(0u8, (mask_row * s) as usize));
            d
        })
        .collect();
    let mut f = Vec::new();
    f.extend_from_slice(&[0, 0, 1, 0]);
    f.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&s, img) in sizes.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 };
        f.extend_from_slice(&[dim, dim, 0, 0]);
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&(img.len() as u32).to_le_bytes());
        f.extend_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        f.extend(img);
    }
    f
}
