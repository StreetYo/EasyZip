//! EasyZip — файловый менеджер с распаковкой архивов «на месте».
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
extern crate easyzip;

mod gui;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use eframe::{egui, wgpu};

/// Видеокарта и вывод в окно. Сквозь окно виден размытый рабочий стол, а прозрачность в Windows
/// умеет только DirectX 12 — поэтому он первый, остальное — если его нет (фон тогда непрозрачный).
fn graphics() -> WgpuConfiguration {
    let mut new = WgpuSetupCreateNew::without_display_handle();
    new.instance_descriptor.backend_options.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
    new.native_adapter_selector = Some(Arc::new(|all, surface| {
        let fits = |a: &&wgpu::Adapter| surface.is_none_or(|s| a.is_surface_supported(s));
        let rank = |a: &&wgpu::Adapter| {
            let i = a.get_info();
            (i.device_type == wgpu::DeviceType::Cpu, i.backend != wgpu::Backend::Dx12, i.backend == wgpu::Backend::Gl)
        };
        all.iter()
            .filter(fits)
            .min_by_key(rank)
            .cloned()
            .ok_or_else(|| t!("нет подходящей видеокарты", "no suitable graphics adapter").to_string())
    }));
    WgpuConfiguration { wgpu_setup: WgpuSetup::CreateNew(new), ..Default::default() }
}

fn main() -> eframe::Result {
    let start = std::env::args_os().nth(1).map(PathBuf::from);
    easyzip::journal::init("gui");
    easyzip::journal::info(tf!(
        "──── EasyZip {} запущен{}",
        "──── EasyZip {} started{}",
        env!("CARGO_PKG_VERSION"),
        start.as_ref().map(|p| tf!(", открыть: {}", ", open: {}", p.display())).unwrap_or_default()
    ));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("EasyZip")
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([640.0, 420.0])
            .with_drag_and_drop(true)
            .with_transparent(true)
            // Свой значок окну даёт App::new; здесь — чтобы не появился значок egui.
            .with_icon(egui::IconData::default()),
        wgpu_options: graphics(),
        ..Default::default()
    };
    let r = eframe::run_native("EasyZip", options, Box::new(move |cc| Ok(Box::new(gui::App::new(cc, start)))));
    match &r {
        Ok(()) => easyzip::journal::info(t!("EasyZip закрыт", "EasyZip closed")),
        Err(e) => easyzip::journal::error(tf!("Не удалось открыть окно: {e}", "Could not open the window: {e}")),
    }
    r
}
