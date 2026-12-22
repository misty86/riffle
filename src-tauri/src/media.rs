//! System media controls: the keyboard's media keys and the OS "now playing"
//! panel (SMTC on Windows, Now Playing / Control Center on macOS), via souvlaki.
//! Presses go to the UI as `media-key` events; the UI reports what plays with
//! `media_update`. The controls live on the main thread, where they were made.

use std::cell::RefCell;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};
use tauri::{AppHandle, Emitter, Manager};

thread_local! {
    static CONTROLS: RefCell<Option<MediaControls>> = const { RefCell::new(None) };
}

/// Called from `setup`, which runs on the main thread.
pub fn init(app: &AppHandle) {
    #[cfg(windows)]
    let hwnd = match app.get_webview_window("main").and_then(|w| w.hwnd().ok()) {
        Some(h) => Some(h.0 as *mut std::ffi::c_void),
        None => return,
    };
    #[cfg(not(windows))]
    let hwnd = None;

    let config = PlatformConfig { display_name: "Riffle", dbus_name: "riffle", hwnd };
    let Ok(mut controls) = MediaControls::new(config) else { return };
    let events = app.clone();
    let attached = controls.attach(move |event| {
        let action = match event {
            MediaControlEvent::Play => "play",
            MediaControlEvent::Pause | MediaControlEvent::Stop => "pause",
            MediaControlEvent::Toggle => "toggle",
            MediaControlEvent::Next => "next",
            MediaControlEvent::Previous => "prev",
            MediaControlEvent::SetPosition(MediaPosition(at)) => {
                let _ = events.emit("media-seek", at.as_secs_f64());
                return;
            }
            _ => return,
        };
        let _ = events.emit("media-key", action);
    });
    if attached.is_ok() {
        CONTROLS.with(|c| *c.borrow_mut() = Some(controls));
    }
}

#[derive(Deserialize)]
pub struct Track {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    /// The cover as a data: URL, the way the UI already has it.
    cover: Option<String>,
    duration: Option<f64>,
}

/// `state` is "playing", "paused" or "stopped"; `track` is sent only when the
/// track changes (the OS keeps the rest).
#[tauri::command]
pub fn media_update(app: AppHandle, state: String, position: Option<f64>, track: Option<Track>) {
    let cover = track.as_ref().and_then(|t| t.cover.as_deref()).and_then(|c| save_cover(&app, c));
    let _ = app.run_on_main_thread(move || {
        CONTROLS.with(|c| {
            let mut c = c.borrow_mut();
            let Some(controls) = c.as_mut() else { return };
            if let Some(t) = &track {
                let _ = controls.set_metadata(MediaMetadata {
                    title: Some(&t.title),
                    artist: t.artist.as_deref(),
                    album: t.album.as_deref(),
                    cover_url: cover.as_deref(),
                    duration: t.duration.filter(|d| d.is_finite() && *d > 0.0).map(Duration::from_secs_f64),
                });
            }
            let progress = position.filter(|p| p.is_finite() && *p >= 0.0).map(|p| MediaPosition(Duration::from_secs_f64(p)));
            let _ = controls.set_playback(match state.as_str() {
                "playing" => MediaPlayback::Playing { progress },
                "paused" => MediaPlayback::Paused { progress },
                _ => MediaPlayback::Stopped,
            });
        })
    });
}

/// The OS panels read the cover from a file. Two names in turn, so a new
/// cover never reuses the path the OS may still have cached.
fn save_cover(app: &AppHandle, data_url: &str) -> Option<String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static TURN: AtomicUsize = AtomicUsize::new(0);
    let (head, b64) = data_url.strip_prefix("data:")?.split_once(";base64,")?;
    let ext = match head {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "jpg",
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let dir = app.path().app_cache_dir().ok()?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("now-playing-{}.{ext}", TURN.fetch_add(1, Ordering::Relaxed) % 2));
    std::fs::write(&path, bytes).ok()?;
    Some(format!("file://{}", path.display()))
}
