//! Установщик EasyZip.
//!
//! Один и тот же файл работает тремя способами:
//! - с приложенными файлами программы (EasyZip-Setup-*.exe) — ставит EasyZip или
//!   обновляет уже установленный, сохраняя его папку и параметры;
//! - без них (uninstall.exe в папке программы) — удаляет EasyZip;
//! - с ключом /S — то же самое без окна (для скриптов и ИИ-агентов).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
extern crate easyzip;

mod install;
mod payload;
mod sys;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use eframe::egui;

fn help() -> &'static str {
    t!(
        "Установка EasyZip

EasyZip-Setup.exe [параметры]   — установить или обновить
uninstall.exe [/S]               — удалить (лежит в папке программы)

Без параметров открывается окно установки. Если EasyZip уже установлен,
установщик обновляет его на месте: папка, ярлыки и связи с архивами сохраняются.

/S, --silent        без окна: установить (или обновить) с параметрами по умолчанию
                    либо с теми, что были выбраны при прошлой установке
--dir ПАПКА         папка установки (по умолчанию %LOCALAPPDATA%\\Programs\\EasyZip)
--desktop / --no-desktop        ярлык на рабочем столе
--start-menu / --no-start-menu  ярлык в меню «Пуск»
--default / --no-default        открывать архивы в EasyZip по умолчанию
--path / --no-path              команды easyzip и easyzip-cli в PATH
--allow-downgrade   разрешить поставить эту версию поверх более новой (с /S)
--uninstall         удалить EasyZip

Коды выхода (с /S): 0 — готово, 1 — ошибка, 2 — неверные параметры,
3 — EasyZip запущен (закройте его), 4 — EasyZip не установлен (при удалении),
5 — установлена более новая версия.
В PowerShell дождаться конца: Start-Process .\\EasyZip-Setup.exe -ArgumentList '/S' -Wait",
        "EasyZip Setup

EasyZip-Setup.exe [options]     — install or update
uninstall.exe [/S]              — remove (located in the program folder)

Without options a setup window opens. If EasyZip is already installed, it is updated
in place: the folder, shortcuts and archive associations are kept.

/S, --silent        no window: install (or update) with default options
                    or with the ones chosen during the previous installation
--dir FOLDER        install folder (default: %LOCALAPPDATA%\\Programs\\EasyZip)
--desktop / --no-desktop        desktop shortcut
--start-menu / --no-start-menu  Start menu shortcut
--default / --no-default        open archives in EasyZip by default
--path / --no-path              easyzip and easyzip-cli commands in PATH
--allow-downgrade   allow installing this version over a newer one (with /S)
--uninstall         remove EasyZip

Exit codes (with /S): 0 — done, 1 — error, 2 — wrong options,
3 — EasyZip is running (close it), 4 — EasyZip is not installed (on removal),
5 — a newer version is installed.
To wait for the end in PowerShell: Start-Process .\\EasyZip-Setup.exe -ArgumentList '/S' -Wait"
    )
}

#[derive(Default)]
struct Args {
    silent: bool,
    uninstall: bool,
    help: bool,
    allow_downgrade: bool,
    dir: Option<PathBuf>,
    desktop: Option<bool>,
    start_menu: Option<bool>,
    default_apps: Option<bool>,
    add_path: Option<bool>,
    /// Обновление из самой программы: дождаться, пока она закроется, …
    after_exit: Option<u32>,
    /// … и открыть её снова, чем бы ни кончилось.
    start: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        let s = arg.to_string_lossy().into_owned();
        let lower = s.to_lowercase();
        match lower.as_str() {
            "/s" | "-s" | "--silent" | "/silent" | "/verysilent" | "/quiet" => a.silent = true,
            "--uninstall" | "/uninstall" => a.uninstall = true,
            "/?" | "-h" | "--help" | "/help" => a.help = true,
            "--allow-downgrade" => a.allow_downgrade = true,
            "--desktop" => a.desktop = Some(true),
            "--no-desktop" => a.desktop = Some(false),
            "--start-menu" => a.start_menu = Some(true),
            "--no-start-menu" => a.start_menu = Some(false),
            "--default" => a.default_apps = Some(true),
            "--no-default" => a.default_apps = Some(false),
            "--path" => a.add_path = Some(true),
            "--no-path" => a.add_path = Some(false),
            "--start" => a.start = true,
            "--after-exit" => a.after_exit = it.next().and_then(|v| v.to_string_lossy().parse().ok()),
            "--dir" => a.dir = Some(PathBuf::from(it.next().ok_or(t!("после --dir нужна папка", "--dir needs a folder"))?)),
            _ if lower.starts_with("--dir=") => a.dir = Some(PathBuf::from(&s[6..])),
            _ if lower.starts_with("/d=") => a.dir = Some(PathBuf::from(&s[3..])),
            _ => return Err(tf!("неизвестный параметр: {s}", "unknown option: {s}")),
        }
    }
    Ok(a)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            report(&tf!("Ошибка: {e}\n\n{}", "Error: {e}\n\n{}", help()), true);
            return ExitCode::from(2);
        }
    };
    if args.help {
        report(help(), false);
        return ExitCode::SUCCESS;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            report(&tf!("Не удалось определить путь к программе установки: {e}", "Could not determine the installer path: {e}"), true);
            return ExitCode::from(1);
        }
    };
    let payload = match payload::Payload::find(&exe) {
        Ok(p) => p,
        Err(e) => {
            report(&tf!("{e}. Скачайте программу установки заново.", "{e}. Download the installer again."), true);
            return ExitCode::from(1);
        }
    };
    let uninstall = args.uninstall || payload.is_none();
    // В песочнице проверок журнал тоже в песочнице: удаление не должно тронуть настоящий.
    if let Some(root) = sys::test_root() {
        if std::env::var_os("EASYZIP_LOG_DIR").is_none() {
            unsafe { std::env::set_var("EASYZIP_LOG_DIR", root.join("logs")) };
        }
    }
    easyzip::journal::init("setup");
    easyzip::journal::info(tf!(
        "──── программа установки {}: {}{}",
        "──── installer {}: {}{}",
        install::version(),
        if uninstall { t!("удаление", "uninstall") } else { t!("установка", "install") },
        if args.silent { t!(", без окна (/S)", ", silent (/S)") } else { "" }
    ));

    let code = if args.silent {
        console();
        if let Some(pid) = args.after_exit {
            sys::wait_exit(pid);
        }
        let code = if uninstall { silent_uninstall() } else { silent_install(payload.as_ref().unwrap(), &args) };
        if args.start && !uninstall {
            if let Some(i) = install::installed() {
                sys::launch(&i.dir.join(install::MAIN_EXE), &["--after-update"]);
            }
        }
        code
    } else {
        let kind = match payload {
            Some(p) if !uninstall => ui::Kind::Install(p),
            _ => ui::Kind::Uninstall,
        };
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title(if matches!(kind, ui::Kind::Uninstall) {
                    t!("Удаление EasyZip", "Uninstall EasyZip")
                } else {
                    t!("Установка EasyZip", "EasyZip Setup")
                })
                .with_inner_size([640.0, 500.0])
                .with_resizable(false)
                .with_maximize_button(false)
                .with_icon({
                    let (w, h, rgba) = ui::icon_rgba();
                    egui::IconData { rgba, width: w as u32, height: h as u32 }
                }),
            centered: true,
            ..Default::default()
        };
        let r = eframe::run_native("EasyZip Setup", options, Box::new(move |cc| Ok(Box::new(ui::SetupApp::new(cc, kind)))));
        if let Err(e) = r {
            report(&tf!("Не удалось открыть окно установки: {e}", "Could not open the setup window: {e}"), true);
            return ExitCode::from(1);
        }
        0
    };
    // uninstall.exe не может удалить сам себя, пока работает: это сделает команда после выхода.
    if let Some(dir) = ui::CLEANUP.lock().unwrap().take() {
        sys::delete_after_exit(&exe, Some(&dir));
    }
    ExitCode::from(code)
}

fn silent_install(payload: &payload::Payload, args: &Args) -> u8 {
    let prev = install::installed();
    if let Some(p) = &prev {
        if install::compare_versions(&p.version, &install::version()).is_gt() && !args.allow_downgrade {
            eprintln!(
                "{}",
                tf!(
                    "Установлена более новая версия {} (здесь {}). Чтобы всё равно поставить эту, добавьте --allow-downgrade.",
                    "A newer version {} is installed (this is {}). To install this one anyway, add --allow-downgrade.",
                    p.version,
                    install::version()
                )
            );
            return 5;
        }
    }
    let mut opts = prev.as_ref().map(|p| p.opts.clone()).unwrap_or_default();
    if let Some(v) = args.desktop {
        opts.desktop = v;
    }
    if let Some(v) = args.start_menu {
        opts.start_menu = v;
    }
    if let Some(v) = args.default_apps {
        opts.default_apps = v;
    }
    if let Some(v) = args.add_path {
        opts.add_path = v;
    }
    let dir = args.dir.clone().or(prev.as_ref().map(|p| p.dir.clone())).unwrap_or_else(install::default_dir);
    let busy = install::busy_files(&dir, &install::file_names(payload));
    if !busy.is_empty() {
        eprintln!("{}", t!("EasyZip сейчас запущен — закройте его и повторите.", "EasyZip is running: close it and try again."));
        return 3;
    }
    match install::install(payload, &dir, &opts, &install::Progress::default()) {
        Ok(r) => {
            let (v, dir) = (&r.version, r.dir.display());
            match &r.previous {
                Some(p) if install::compare_versions(p, v).is_lt() => {
                    println!("{}", tf!("EasyZip обновлён: {p} → {v} ({dir})", "EasyZip updated: {p} → {v} ({dir})"))
                }
                Some(p) if install::compare_versions(p, v).is_eq() => {
                    println!("{}", tf!("EasyZip {v} переустановлен ({dir})", "EasyZip {v} reinstalled ({dir})"))
                }
                Some(p) => println!(
                    "{}",
                    tf!("Вместо EasyZip {p} установлена версия {v} ({dir})", "EasyZip {p} replaced with version {v} ({dir})")
                ),
                None => println!("{}", tf!("EasyZip {v} установлен в {dir}", "EasyZip {v} installed in {dir}")),
            }
            if !r.needs_confirm.is_empty() {
                println!(
                    "{}",
                    tf!(
                        "Для {} уже выбрана другая программа: сменить её можно в «Параметры → Приложения по умолчанию → EasyZip».",
                        "Another program is already chosen for {}: change it in Settings → Default apps → EasyZip.",
                        r.needs_confirm.join(", ")
                    )
                );
            }
            for w in &r.warnings {
                eprintln!("{}", tf!("Предупреждение: {w}", "Warning: {w}"));
            }
            0
        }
        Err(e) => {
            eprintln!("{}", tf!("Ошибка: {e}", "Error: {e}"));
            1
        }
    }
}

fn silent_uninstall() -> u8 {
    let Some(info) = install::installed() else {
        eprintln!("{}", t!("EasyZip не установлен.", "EasyZip is not installed."));
        return 4;
    };
    let busy = install::busy_files(&info.dir, &[install::MAIN_EXE.into(), "easyzip-cli.exe".into()]);
    if !busy.is_empty() {
        eprintln!("{}", t!("EasyZip сейчас запущен — закройте его и повторите.", "EasyZip is running: close it and try again."));
        return 3;
    }
    match install::uninstall(&install::Progress::default()) {
        Ok(left) => {
            *ui::CLEANUP.lock().unwrap() = left;
            println!("{}", t!("EasyZip удалён.", "EasyZip was removed."));
            0
        }
        Err(e) => {
            eprintln!("{}", tf!("Ошибка: {e}", "Error: {e}"));
            1
        }
    }
}

/// Программа без консоли: при запуске из терминала писать сообщения в него.
fn console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE};
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Сообщение: в консоль, если она есть, иначе — окном.
fn report(text: &str, error: bool) {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let has_console = unsafe { !GetStdHandle(STD_ERROR_HANDLE).is_null() || AttachConsole(ATTACH_PARENT_PROCESS) != 0 };
    if has_console {
        if error {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
        return;
    }
    let t = sys::wide(text);
    let c = sys::wide(t!("Установка EasyZip", "EasyZip Setup"));
    let flags = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) };
}
