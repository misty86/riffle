mod audio;
mod config;
mod cue;
mod ffmpeg;
mod library;
mod media;
mod split;
mod update;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

/// Where ffmpeg was found (for APE/WavPack), or how to install it.
#[tauri::command]
fn ffmpeg_status() -> (Option<String>, String) {
    (ffmpeg::locate().map(|p| p.display().to_string()), ffmpeg::install_hint().to_string())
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

#[derive(Serialize, Clone)]
struct SplitProgress {
    name: String,
    done: usize,
    total: usize,
    album: usize,
    albums: usize,
}

/// Split one image into tracks next to it, then move the image (and its
/// .cue once nothing else references it) to Trash.
fn split_one(app: &AppHandle, kind: &str, path: &Path, img: &cue::Image, album: usize, albums: usize) -> Result<usize, String> {
    let state = app.state::<AppState>();
    let cfg = state.cfg();
    if kind == "trash" {
        return Err("Образы в «Мусоре» не режутся".into());
    }
    let root = PathBuf::from(cfg.root(kind)?);
    let trash = PathBuf::from(cfg.root("trash").map_err(|_| "Сначала выбери папку «Мусор» в настройках".to_string())?);
    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();

    let written = split::split(path, img, |done, total| {
        let _ = app.emit("split-progress", SplitProgress { name: name.clone(), done, total, album, albums });
    })?;

    state.player.stop_if(Some(path.to_path_buf()));
    let rel = library::rel_of(&root, path).ok_or("образ вне папки")?;
    library::move_track(&root, &rel, &trash)
        .map_err(|e| format!("Треки созданы, но оригинал не перенесён в «Мусор»: {e}"))?;
    if cue::images_in(&img.cue_path).is_empty() {
        if let Some(cue_rel) = library::rel_of(&root, &img.cue_path) {
            let _ = library::move_track(&root, &cue_rel, &trash);
        }
    }
    Ok(written.len())
}

#[tauri::command]
async fn split_image(app: AppHandle, kind: String, rel: String) -> Result<usize, String> {
    let state = app.state::<AppState>();
    let path = state.path_of(&kind, &rel)?;
    let dir = path.parent().ok_or("нет папки")?.to_path_buf();
    let img = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x.eq_ignore_ascii_case("cue")).unwrap_or(false))
        .flat_map(|c| cue::images_in(&c))
        .find(|(p, _)| *p == path)
        .map(|(_, img)| img)
        .ok_or("Для этого файла не найден .cue с разметкой треков")?;
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || split_one(&app2, &kind, &path, &img, 1, 1))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
struct SplitSummary {
    albums: usize,
    tracks: usize,
    errors: Vec<String>,
    unsupported: usize,
}

/// Split every splittable image in Inbox and Favorites.
#[tauri::command]
async fn split_all(app: AppHandle) -> Result<SplitSummary, String> {
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = app2.state::<AppState>().cfg();
        let roots: Vec<PathBuf> =
            [&cfg.inbox, &cfg.fav, &cfg.trash].iter().filter(|s| !s.is_empty()).map(PathBuf::from).collect();
        let mut todo = Vec::new();
        let mut unsupported = 0;
        for kind in ["inbox", "fav"] {
            let Ok(root) = cfg.root(kind).map(PathBuf::from) else { continue };
            let others: Vec<PathBuf> = roots.iter().filter(|r| **r != root).cloned().collect();
            for (path, img) in library::images(&root, &others) {
                let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                if cue::SPLITTABLE_EXTS.contains(&ext.as_str())
                    && (!ffmpeg::handles(&path) || ffmpeg::locate().is_some())
                {
                    todo.push((kind, path, img));
                } else {
                    unsupported += 1;
                }
            }
        }
        let albums = todo.len();
        let mut summary = SplitSummary { albums: 0, tracks: 0, errors: Vec::new(), unsupported };
        for (i, (kind, path, img)) in todo.into_iter().enumerate() {
            match split_one(&app2, kind, &path, &img, i + 1, albums) {
                Ok(n) => {
                    summary.albums += 1;
                    summary.tracks += n;
                }
                Err(e) => summary
                    .errors
                    .push(format!("{}: {e}", path.file_name().unwrap_or_default().to_string_lossy())),
            }
        }
        summary
    })
    .await
    .map_err(|e| e.to_string())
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
        .plugin(tauri_plugin_updater::Builder::new().build())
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
            app.manage(update::Pending::default());
            media::init(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            audio::viz::viz_enable,
            audio::viz::viz_frame,
            update::check_update,
            update::download_update,
            update::restart_to_update,
            update::changelog,
            media::media_update,
            get_config,
            ffmpeg_status,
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
            apply_hotkeys,
            split_image,
            split_all
        ])
        .build(tauri::generate_context!())
        .expect("error while running Riffle")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                update::install_on_exit(app);
            }
        });
}
