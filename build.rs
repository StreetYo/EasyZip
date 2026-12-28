//! Сборка под Windows: библиотека реестра для UnRAR и ресурсы программ — значки, сведения
//! о версии и манифест (без манифеста Windows считает программу установки «старым
//! установщиком» и требует для неё права администратора).

use std::path::{Path, PathBuf};

#[path = "build/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/icon.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Значок в окне установщика: 44 точки при масштабе 200 %.
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("icon.rgba"), icon::rgba(icon::Kind::App, 88)).unwrap();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // UnRAR использует реестр и криптографию Windows, а unrar_sys не подключает advapi32 сам.
    println!("cargo:rustc-link-lib=advapi32");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        if let Err(e) = resources(&out) {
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

fn resources(out: &Path) -> Result<(), String> {
    let rc = find_rc().ok_or("не найден rc.exe из Windows SDK")?;
    let app_ico = out.join("easyzip.ico");
    let doc_ico = out.join("archive.ico");
    std::fs::write(&app_ico, icon::ico(icon::Kind::App)).map_err(|e| e.to_string())?;
    std::fs::write(&doc_ico, icon::ico(icon::Kind::Archive)).map_err(|e| e.to_string())?;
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
