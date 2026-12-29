#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod backup;
mod db;
mod dictionary;
mod model;
mod rules;
mod scanner;
mod stretch;
mod studio;
mod theme;
mod ui;

use app::PodVaultApp;
use std::path::PathBuf;

/// Retourne le dossier de données PodVault.
/// Utilise la variable d'environnement `PODVAULT_DATA_DIR` si elle est définie et non vide,
/// sinon le dossier local applicatif standard sans changer le comportement par défaut.
pub fn resolve_data_dir() -> PathBuf {
    resolve_data_dir_with(std::env::var("PODVAULT_DATA_DIR").ok().as_deref())
}

fn resolve_data_dir_with(env_override: Option<&str>) -> PathBuf {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    directories::ProjectDirs::from("com", "podvault", "PodVault")
        .map(|d| d.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("podvault_data"))
}

fn load_window_icon() -> Option<egui::IconData> {
    const ICON_PNG: &[u8] = include_bytes!("../../app/src/main/res/drawable/ic_podvault.png");
    let img = image::load_from_memory(ICON_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let log_dir = resolve_data_dir();
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("crash.log");
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let msg = format!("[{ts}] PANIC: {info}\n");
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn podvault_data_dir_override_uses_custom_path_and_falls_back_when_blank() {
        let custom = resolve_data_dir_with(Some("C:/Temp/podvault_test_data"));
        assert_eq!(custom, PathBuf::from("C:/Temp/podvault_test_data"));

        let default_none = resolve_data_dir_with(None);
        let default_blank = resolve_data_dir_with(Some("   "));
        assert_eq!(default_none, default_blank);
    }
}

fn main() -> eframe::Result<()> {
    install_panic_hook();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("PodVault")
        .with_inner_size([1160.0, 740.0])
        .with_min_inner_size([860.0, 560.0]);

    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "PodVault",
        options,
        Box::new(|cc| Ok(Box::new(PodVaultApp::new(cc)))),
    )
}
