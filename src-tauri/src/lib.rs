mod audio;
mod config;
mod library;

use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{Manager, State};
use tauri_plugin_dialog::DialogExt;

use audio::{Player, Status};
use config::Config;

struct AppState {
    cfg: Mutex<Config>,
    cfg_path: PathBuf,
    player: Player,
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
fn save_config(state: State<'_, AppState>, cfg: Config) -> Result<(), String> {
    cfg.save(&state.cfg_path)?;
    state.player.set_exclusive(cfg.exclusive);
    state.player.set_volume(cfg.volume);
    *state.cfg.lock().unwrap() = cfg;
    Ok(())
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
        .setup(|app| {
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let cfg = Config::load(&cfg_path);
            let player = Player::new(cfg.exclusive, cfg.volume);
            app.manage(AppState { cfg: Mutex::new(cfg), cfg_path, player });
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
            status
        ])
        .run(tauri::generate_context!())
        .expect("error while running Riffle");
}
