//! Library: scanning the three folders, moving tracks between them
//! (keeping the Artist/Album/... structure), reading tags and cover art.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use serde::Serialize;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;
use walkdir::WalkDir;

pub const AUDIO_EXTS: &[&str] = &[
    "flac", "mp3", "m4a", "mp4", "aac", "alac", "wav", "wave", "aif", "aiff", "aifc", "ape", "ogg", "oga",
    "opus", "wv", "caf",
];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];

fn ext_of(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Serialize)]
pub struct Entry {
    pub rel: String,
    pub size: u64,
    /// Album image (whole album in one file + .cue): number of tracks inside.
    #[serde(skip_serializing_if = "is_zero")]
    pub cue_tracks: usize,
    /// The image's format can be split without ffmpeg.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cue_ok: bool,
}

pub fn rel_of(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    Some(rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
}

fn walk(root: &Path, exclude: &[PathBuf]) -> impl Iterator<Item = walkdir::DirEntry> {
    let exclude = exclude.to_vec();
    WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_entry(move |e| {
            let name = e.file_name().to_string_lossy();
            // Hidden files, including macOS "._" AppleDouble junk on external drives.
            if e.depth() > 0 && name.starts_with('.') {
                return false;
            }
            !(e.file_type().is_dir() && e.depth() > 0 && exclude.iter().any(|x| same_dir(e.path(), x)))
        })
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
}

/// All album images under `root`.
pub fn images(root: &Path, exclude: &[PathBuf]) -> Vec<(PathBuf, crate::cue::Image)> {
    if root.as_os_str().is_empty() || !root.is_dir() {
        return Vec::new();
    }
    walk(root, exclude)
        .filter(|e| ext_of(e.path()) == "cue")
        .flat_map(|e| crate::cue::images_in(e.path()))
        .collect()
}

/// All audio files under `root`, as '/'-separated relative paths, sorted.
/// Directories in `exclude` (the other two library folders, if nested) are skipped.
pub fn scan(root: &Path, exclude: &[PathBuf]) -> Vec<Entry> {
    if root.as_os_str().is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let mut cues = Vec::new();
    let mut out: Vec<Entry> = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for e in walk(root, exclude) {
        let ext = ext_of(e.path());
        if ext == "cue" {
            cues.push(e.path().to_path_buf());
        } else if AUDIO_EXTS.contains(&ext.as_str()) {
            if let Some(rel) = rel_of(root, e.path()) {
                out.push(Entry { rel, size: e.metadata().map(|m| m.len()).unwrap_or(0), cue_tracks: 0, cue_ok: false });
                paths.push(e.path().to_path_buf());
            }
        }
    }
    let images: std::collections::HashMap<PathBuf, crate::cue::Image> =
        cues.iter().flat_map(|c| crate::cue::images_in(c)).collect();
    for (entry, path) in out.iter_mut().zip(&paths) {
        if let Some(img) = images.get(path) {
            entry.cue_tracks = img.tracks;
            entry.cue_ok = crate::cue::SPLITTABLE_EXTS.contains(&ext_of(path).as_str())
                && (!crate::ffmpeg::handles(path) || crate::ffmpeg::locate().is_some());
        }
    }
    out.sort_by_cached_key(|e| e.rel.to_lowercase());
    out
}

/// Join a relative path from the UI onto a root, refusing anything that escapes it.
pub fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let relp = Path::new(rel);
    if relp.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err("Недопустимый путь".into());
    }
    Ok(root.join(relp))
}

pub fn unique_target(dst: PathBuf) -> PathBuf {
    if !dst.exists() {
        return dst;
    }
    let stem = dst.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dst.extension().map(|s| s.to_string_lossy().into_owned());
    let parent = dst.parent().map(Path::to_path_buf).unwrap_or_default();
    (2..)
        .map(|i| {
            let name = match &ext {
                Some(e) => format!("{stem} ({i}).{e}"),
                None => format!("{stem} ({i})"),
            };
            parent.join(name)
        })
        .find(|p| !p.exists())
        .unwrap()
}

fn move_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Different drive: copy, then remove the original only once the copy is complete.
            if dst.exists() || !src.exists() {
                return Err(rename_err);
            }
            fs::copy(src, dst)?;
            if let Err(e) = fs::remove_file(src) {
                let _ = fs::remove_file(dst);
                return Err(e);
            }
            Ok(())
        }
    }
}

/// Move `rel` from one root to another, keeping its sub-path. Album art
/// next to the track is copied along (not moved: other tracks may still use it).
/// Returns the new relative path (it differs if a file with that name existed).
pub fn move_track(from_root: &Path, rel: &str, to_root: &Path) -> Result<String, String> {
    if to_root.as_os_str().is_empty() {
        return Err("Папка назначения не выбрана в настройках".into());
    }
    let src = resolve(from_root, rel)?;
    if !src.is_file() {
        return Err(format!("Файл не найден: {}", src.display()));
    }
    let dst = unique_target(resolve(to_root, rel)?);
    let dst_dir = dst.parent().ok_or("Некорректный путь")?.to_path_buf();
    fs::create_dir_all(&dst_dir).map_err(|e| format!("Не удалось создать папку: {e}"))?;
    move_file(&src, &dst).map_err(|e| format!("Не удалось перенести: {e}"))?;

    if let Some(src_dir) = src.parent() {
        if let Ok(rd) = fs::read_dir(src_dir) {
            for img in rd.filter_map(Result::ok).map(|e| e.path()) {
                if img.is_file() && IMAGE_EXTS.contains(&ext_of(&img).as_str()) {
                    let target = dst_dir.join(img.file_name().unwrap());
                    if !target.exists() {
                        let _ = fs::copy(&img, &target);
                    }
                }
            }
        }
        // Remove directories left completely empty, up to (not including) the root.
        let mut dir = src_dir.to_path_buf();
        while dir != from_root && dir.starts_with(from_root) {
            if fs::remove_dir(&dir).is_err() {
                break;
            }
            match dir.parent() {
                Some(p) => dir = p.to_path_buf(),
                None => break,
            }
        }
    }

    let new_rel = dst
        .strip_prefix(to_root)
        .map_err(|e| e.to_string())?
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(new_rel)
}

#[derive(Serialize, Default)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<usize>,
    pub duration: f64,
    pub cover: Option<String>,
    pub playable: bool,
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn folder_cover(dir: &Path) -> Option<String> {
    let mut imgs: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && IMAGE_EXTS.contains(&ext_of(p).as_str()))
        .collect();
    let rank = |p: &PathBuf| {
        let n = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        ["cover", "folder", "front", "albumart", "album"].iter().position(|k| n.starts_with(k)).unwrap_or(99)
    };
    imgs.sort_by_key(rank);
    let p = imgs.into_iter().next()?;
    if fs::metadata(&p).ok()?.len() > 20 * 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(&p).ok()?;
    let mime = match ext_of(&p).as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "image/jpeg",
    };
    Some(data_url(mime, &bytes))
}

fn apply_rev(info: &mut TrackInfo, rev: &MetadataRevision) {
    for tag in rev.tags() {
        let val = || Some(tag.value.to_string().trim().to_string()).filter(|s| !s.is_empty());
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) if info.title.is_none() => info.title = val(),
            Some(StandardTagKey::Artist) if info.artist.is_none() => info.artist = val(),
            Some(StandardTagKey::AlbumArtist) if info.artist.is_none() => info.artist = val(),
            Some(StandardTagKey::Album) if info.album.is_none() => info.album = val(),
            Some(StandardTagKey::Date) | Some(StandardTagKey::ReleaseDate) if info.year.is_none() => {
                info.year = val().map(|s| s.chars().take(4).collect())
            }
            _ => {}
        }
    }
    if info.cover.is_none() {
        if let Some(v) = rev.visuals().first() {
            info.cover = Some(data_url(&v.media_type, &v.data));
        }
    }
}

pub fn track_info(path: &Path) -> TrackInfo {
    let ext = ext_of(path);
    let mut info = TrackInfo { codec: ext.to_uppercase(), ..Default::default() };

    if crate::ffmpeg::handles(path) {
        if let Ok(p) = crate::ffmpeg::probe(path) {
            let tag = |k: &str| p.tags.get(k).cloned();
            info.title = tag("title");
            info.artist = tag("artist").or_else(|| tag("album_artist")).or_else(|| tag("album artist"));
            info.album = tag("album");
            info.year = tag("date").or_else(|| tag("year")).map(|s| s.chars().take(4).collect());
            info.codec = p.codec.clone();
            info.sample_rate = Some(p.rate);
            info.bits = p.bits;
            info.channels = Some(p.channels);
            info.duration = p.duration;
            info.playable = true;
            if p.has_cover {
                info.cover = crate::ffmpeg::cover(path).map(|(mime, b)| data_url(&mime, &b));
            }
        }
        if info.cover.is_none() {
            info.cover = path.parent().and_then(folder_cover);
        }
        return info;
    }

    let probed = File::open(path).ok().and_then(|f| {
        let mss = MediaSourceStream::new(Box::new(f), Default::default());
        let mut hint = Hint::new();
        hint.with_extension(&ext);
        symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .ok()
    });

    if let Some(mut probed) = probed {
        if let Some(rev) = probed.format.metadata().current() {
            apply_rev(&mut info, rev);
        }
        if let Some(meta) = probed.metadata.get() {
            if let Some(rev) = meta.current() {
                apply_rev(&mut info, rev);
            }
        }
        if let Some(track) = probed.format.default_track() {
            let p = &track.codec_params;
            info.sample_rate = p.sample_rate;
            info.bits = p.bits_per_sample;
            info.channels = p.channels.map(|c| c.count());
            if let (Some(n), Some(tb)) = (p.n_frames, p.time_base) {
                let t = tb.calc_time(n);
                info.duration = t.seconds as f64 + t.frac;
            }
            if let Some(d) = symphonia::default::get_codecs().get_codec(p.codec) {
                let short = d.short_name.to_lowercase();
                info.codec = match short.as_str() {
                    "flac" => "FLAC".into(),
                    "alac" => "ALAC".into(),
                    "mp3" => "MP3".into(),
                    "aac" => "AAC".into(),
                    "vorbis" => "OGG".into(),
                    s if s.starts_with("pcm") => ext.to_uppercase(),
                    s => s.to_uppercase(),
                };
            }
            info.playable = true;
        }
    }
    if info.cover.is_none() {
        if let Some(dir) = path.parent() {
            info.cover = folder_cover(dir);
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_rejects_escapes() {
        let root = Path::new("music");
        assert!(resolve(root, "../secret.flac").is_err());
        assert!(resolve(root, "Artist/Album/01.flac").is_ok());
    }

    #[test]
    fn move_keeps_structure_and_undo_works() {
        let base = std::env::temp_dir().join(format!("riffle-test-{}", std::process::id()));
        let (inbox, fav) = (base.join("inbox"), base.join("fav"));
        let album = inbox.join("Artist").join("Album");
        fs::create_dir_all(&album).unwrap();
        fs::write(album.join("01 Song.flac"), b"x").unwrap();
        fs::write(album.join("cover.jpg"), b"img").unwrap();

        let rel = move_track(&inbox, "Artist/Album/01 Song.flac", &fav).unwrap();
        assert_eq!(rel, "Artist/Album/01 Song.flac");
        assert!(fav.join("Artist/Album/01 Song.flac").is_file());
        assert!(fav.join("Artist/Album/cover.jpg").is_file());
        assert_eq!(scan(&inbox, &[]).len(), 0);

        // Undo back into the inbox.
        move_track(&fav, &rel, &inbox).unwrap();
        assert!(album.join("01 Song.flac").is_file());

        // Name collision gets a suffix instead of overwriting.
        fs::create_dir_all(fav.join("Artist/Album")).unwrap();
        fs::write(fav.join("Artist/Album/01 Song.flac"), b"other").unwrap();
        let rel2 = move_track(&inbox, "Artist/Album/01 Song.flac", &fav).unwrap();
        assert_eq!(rel2, "Artist/Album/01 Song (2).flac");

        let _ = fs::remove_dir_all(&base);
    }
}
