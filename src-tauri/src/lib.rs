mod audio;
mod config;
mod library;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use audio::{Player, Status};
use config::Config;

struct AppState {
    cfg: Mutex<Config>,
    cfg_path: PathBuf,
    player: Player,
    /// Registered global shortcut id -> action name.
    hotkeys: Mutex<HashMap<u32, String>>,
}

/// (Re)register the global shortcuts from the config. Returns problems
/// (bad syntax, combination taken by another app) for the UI to show.
fn register_hotkeys(app: &AppHandle, cfg: &Config) -> Vec<String> {
    let state = app.state::<AppState>();
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let mut map = state.hotkeys.lock().unwrap();
    map.clear();
    if !cfg.hotkeys_enabled {
        return Vec::new();
    }
    let mut errors = Vec::new();
    for (action, accel) in &cfg.hotkeys {
        if accel.trim().is_empty() {
            continue;
        }
        match accel.parse::<Shortcut>() {
            Ok(sc) => match gs.register(sc) {
                Ok(()) => {
                    map.insert(sc.id(), action.clone());
                }
                Err(e) => errors.push(format!("{accel} занят: {e}")),
            },
            Err(e) => errors.push(format!("{accel}: {e}")),
        }
    }
    errors
}

#[tauri::command]
fn apply_hotkeys(app: AppHandle, state: State<'_, AppState>) -> Vec<String> {
    register_hotkeys(&app, &state.cfg())
}

impl AppState {
    fn cfg(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    fn path_of(&self, kind: &str, rel: &str) -> Result<PathBuf, String> {
        let cfg = self.cfg();
        library::resolve(&PathBuf::from(cfg.root(kind)?), rel)
    }
}

#[derive(Serialize)]
struct Lists {
    inbox: Vec<library::Entry>,
    fav: Vec<library::Entry>,
    trash: Vec<library::Entry>,
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Config {
    state.cfg()
}

#[tauri::command]
fn save_config(app: AppHandle, state: State<'_, AppState>, cfg: Config) -> Result<Vec<String>, String> {
    cfg.save(&state.cfg_path)?;
    state.player.set_exclusive(cfg.exclusive);
    state.player.set_volume(cfg.volume);
    *state.cfg.lock().unwrap() = cfg.clone();
    Ok(register_hotkeys(&app, &cfg))
}

#[tauri::command]
async fn pick_folder(app: tauri::AppHandle) -> Option<String> {
    app.dialog().file().blocking_pick_folder().map(|p| p.to_string())
}

#[tauri::command]
async fn scan_all(state: State<'_, AppState>) -> Result<Lists, String> {
    let cfg = state.cfg();
    let roots: Vec<PathBuf> = [&cfg.inbox, &cfg.fav, &cfg.trash]
        .iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    let scan = |dir: &str| {
        let root = PathBuf::from(dir);
        let others: Vec<PathBuf> = roots.iter().filter(|r| **r != root).cloned().collect();
        library::scan(&root, &others)
    };
    Ok(Lists { inbox: scan(&cfg.inbox), fav: scan(&cfg.fav), trash: scan(&cfg.trash) })
}

#[tauri::command]
async fn track_info(state: State<'_, AppState>, kind: String, rel: String) -> Result<library::TrackInfo, String> {
    let path = state.path_of(&kind, &rel)?;
    Ok(library::track_info(&path))
}

#[tauri::command]
async fn move_track(state: State<'_, AppState>, from: String, rel: String, to: String) -> Result<String, String> {
    let cfg = state.cfg();
    let from_root = PathBuf::from(cfg.root(&from)?);
    let to_root = PathBuf::from(cfg.root(&to)?);
    // A playing file is held open by the decoder; release it first.
    state.player.stop_if(Some(library::resolve(&from_root, &rel)?));
    library::move_track(&from_root, &rel, &to_root)
}

#[tauri::command]
async fn play(state: State<'_, AppState>, kind: String, rel: String, start: Option<f64>) -> Result<(), String> {
    let path = state.path_of(&kind, &rel)?;
    state.player.play(path, format!("{kind}:{rel}"), start.unwrap_or(0.0))
}

#[tauri::command]
fn toggle(state: State<'_, AppState>) {
    state.player.toggle();
}

#[tauri::command]
fn stop(state: State<'_, AppState>) {
    state.player.stop_if(None);
}

#[tauri::command]
fn seek(state: State<'_, AppState>, secs: f64) {
    state.player.seek(secs);
}

#[tauri::command]
fn set_volume(state: State<'_, AppState>, volume: f32) {
    state.player.set_volume(volume);
    let mut cfg = state.cfg.lock().unwrap();
    cfg.volume = volume;
    let _ = cfg.save(&state.cfg_path);
}

#[tauri::command]
fn set_exclusive(state: State<'_, AppState>, on: bool) {
    state.player.set_exclusive(on);
    let mut cfg = state.cfg.lock().unwrap();
    cfg.exclusive = on;
    let _ = cfg.save(&state.cfg_path);
}

#[tauri::command]
fn status(state: State<'_, AppState>) -> Status {
    state.player.status()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let action = app.state::<AppState>().hotkeys.lock().unwrap().get(&shortcut.id()).cloned();
                    if let Some(action) = action {
                        let _ = app.emit("global-action", action);
                    }
                })
                .build(),
        )
        .setup(|app| {
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let cfg = Config::load(&cfg_path);
            let player = Player::new(cfg.exclusive, cfg.volume);
            app.manage(AppState { cfg: Mutex::new(cfg), cfg_path, player, hotkeys: Mutex::new(HashMap::new()) });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            pick_folder,
            scan_all,
            track_info,
            move_track,
            play,
            toggle,
            stop,
            seek,
            set_volume,
            set_exclusive,
            status,
            apply_hotkeys
        ])
        .run(tauri::generate_context!())
        .expect("error while running Riffle");
}
