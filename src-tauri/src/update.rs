//! In-app updates from GitHub releases. The release carries `latest.json`
//! (version, notes, download URL and signature per platform); the updater
//! only installs packages signed with the key whose public half is in
//! tauri.conf.json.
//!
//! Seamless: the UI downloads a new version in the background and it is kept
//! in memory. It gets installed when Riffle closes (no relaunch, the next start
//! is the new version), or right away by `restart_to_update`, after which the
//! app comes back on its own.

use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

/// A downloaded update waiting to be installed.
#[derive(Default)]
pub struct Pending(Mutex<Option<(Update, Vec<u8>)>>);

#[derive(Serialize)]
pub struct Available {
    version: String,
    notes: Option<String>,
}

async fn find(app: &AppHandle) -> Result<Option<Update>, String> {
    app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Option<Available>, String> {
    let update = find(&app).await?;
    Ok(update.map(|u| Available { version: u.version.clone(), notes: u.body.clone() }))
}

/// Downloads the latest version (emitting `update-progress`: percent, or null
/// when the size is unknown) and keeps it for installing. Returns its version.
#[tauri::command]
pub async fn download_update(app: AppHandle) -> Result<String, String> {
    if let Some((u, _)) = app.state::<Pending>().0.lock().unwrap().as_ref() {
        return Ok(u.version.clone());
    }
    let update = find(&app).await?.ok_or("Обновлений нет")?;
    let events = app.clone();
    let mut got = 0u64;
    let mut shown = None;
    let bytes = update
        .download(
            move |chunk, total| {
                got += chunk as u64;
                let pct = total.filter(|&t| t > 0).map(|t| (got * 100 / t).min(100) as u8);
                if pct != shown {
                    shown = pct;
                    let _ = events.emit("update-progress", pct);
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;
    let version = update.version.clone();
    *app.state::<Pending>().0.lock().unwrap() = Some((update, bytes));
    Ok(version)
}

/// Installs the downloaded update now and comes back in the new version
/// (on Windows the installer starts the app again by itself).
#[tauri::command]
pub fn restart_to_update(app: AppHandle) -> Result<(), String> {
    let (update, bytes) = app.state::<Pending>().0.lock().unwrap().take().ok_or("Обновление ещё не скачано")?;
    update.install(&bytes).map_err(|e| e.to_string())?;
    app.restart();
}

/// On exit: install a downloaded update quietly, without starting the app again.
pub fn install_on_exit(app: &AppHandle) {
    let pending = app.try_state::<Pending>().and_then(|p| p.0.lock().unwrap().take());
    if let Some((update, bytes)) = pending {
        let _ = update.restart_after_install(false).install(&bytes);
    }
}

/// What changed, version by version: the UI shows the new version's part
/// once after an update.
#[tauri::command]
pub fn changelog() -> &'static str {
    include_str!("../../CHANGELOG.md")
}
