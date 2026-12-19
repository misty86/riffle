//! Optional ffmpeg backend for formats symphonia can't decode (APE, WavPack).
//! ffmpeg is not bundled: it is looked up on the system (PATH, winget,
//! Homebrew...). It only decodes to raw PCM, so playback and splitting stay
//! bit-exact: 16-bit becomes s32 by a plain shift, 24-bit arrives as s32
//! already, and both fit losslessly in f32.

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Mutex;

/// Extensions that go through ffmpeg.
pub const EXTS: &[&str] = &["ape", "wv"];

pub fn handles(path: &Path) -> bool {
    path.extension()
        .map(|e| EXTS.contains(&e.to_string_lossy().to_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Для APE и WavPack нужен ffmpeg: brew install ffmpeg, затем ⟳ (R)"
    } else {
        "Для APE и WavPack нужен ffmpeg: winget install Gyan.FFmpeg, затем ⟳ (R)"
    }
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn candidates() -> Vec<PathBuf> {
    let ff = exe("ffmpeg");
    let mut v: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join(&ff)).collect())
        .unwrap_or_default();
    #[cfg(windows)]
    {
        // A running app doesn't see PATH changes made by winget after it started.
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            v.push(local.join(r"Microsoft\WinGet\Links").join(&ff));
            if let Ok(rd) = std::fs::read_dir(local.join(r"Microsoft\WinGet\Packages")) {
                for pkg in rd.flatten().filter(|e| e.file_name().to_string_lossy().to_lowercase().contains("ffmpeg")) {
                    for e in walkdir::WalkDir::new(pkg.path()).max_depth(3).into_iter().flatten() {
                        if e.file_name().to_string_lossy().eq_ignore_ascii_case(&ff) {
                            v.push(e.into_path());
                        }
                    }
                }
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            v.push(home.join(r"scoop\shims").join(&ff));
        }
        v.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin").join(&ff));
        v.push(PathBuf::from(r"C:\ffmpeg\bin").join(&ff));
    }
    #[cfg(not(windows))]
    {
        // Apps started from Finder don't get the shell's PATH.
        for d in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
            v.push(Path::new(d).join(&ff));
        }
    }
    v
}

static FOUND: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Path to ffmpeg, searched again while it is missing (so installing it
/// doesn't need a restart).
pub fn locate() -> Option<PathBuf> {
    let mut found = FOUND.lock().unwrap();
    if let Some(p) = found.as_ref().filter(|p| p.is_file()) {
        return Some(p.clone());
    }
    *found = candidates().into_iter().find(|p| p.is_file());
    found.clone()
}

fn ffprobe() -> Option<PathBuf> {
    let p = locate()?.with_file_name(exe("ffprobe"));
    p.is_file().then_some(p)
}

pub fn command(program: &Path) -> Command {
    let mut c = Command::new(program);
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashing up
    }
    c
}

#[derive(Default, Debug)]
pub struct Probe {
    pub rate: u32,
    pub channels: usize,
    /// Real bit depth; None if unknown.
    pub bits: Option<u32>,
    pub float: bool,
    pub duration: f64,
    pub codec: String,
    /// Lower-cased tag names.
    pub tags: HashMap<String, String>,
    pub has_cover: bool,
}

pub fn probe(path: &Path) -> Result<Probe, String> {
    let probe = ffprobe().ok_or_else(|| install_hint().to_string())?;
    let out = command(&probe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .output()
        .map_err(|e| format!("не удалось запустить ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffprobe: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let streams = j["streams"].as_array().cloned().unwrap_or_default();
    let audio = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .ok_or("в файле нет аудиодорожки")?;
    let num = |v: &serde_json::Value| -> Option<f64> {
        v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    };
    let fmt = audio["sample_fmt"].as_str().unwrap_or("");
    let float = fmt.starts_with("flt") || fmt.starts_with("dbl");
    let bits = num(&audio["bits_per_raw_sample"])
        .filter(|b| *b > 0.0)
        .map(|b| b as u32)
        .or(match fmt {
            "u8" | "u8p" => Some(8),
            "s16" | "s16p" => Some(16),
            _ => None,
        });
    let mut tags = HashMap::new();
    for t in [&j["format"]["tags"], &audio["tags"]] {
        if let Some(o) = t.as_object() {
            for (k, v) in o {
                if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    tags.entry(k.to_lowercase()).or_insert_with(|| s.to_string());
                }
            }
        }
    }
    Ok(Probe {
        rate: num(&audio["sample_rate"]).ok_or("неизвестная частота")? as u32,
        channels: num(&audio["channels"]).unwrap_or(2.0) as usize,
        bits,
        float,
        duration: num(&audio["duration"]).or_else(|| num(&j["format"]["duration"])).unwrap_or(0.0),
        codec: match audio["codec_name"].as_str().unwrap_or("") {
            "ape" => "APE".into(),
            "wavpack" => "WavPack".into(),
            c => c.to_uppercase(),
        },
        tags,
        has_cover: streams.iter().any(|s| s["disposition"]["attached_pic"] == 1),
    })
}

/// Embedded cover art as (mime, bytes).
pub fn cover(path: &Path) -> Option<(String, Vec<u8>)> {
    let out = command(&locate()?)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-an", "-map", "0:v:0", "-c:v", "copy", "-frames:v", "1", "-f", "image2pipe", "-"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let b = out.stdout;
    let mime = if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if b.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else {
        return None;
    };
    Some((mime.into(), b))
}

/// Raw PCM from ffmpeg's stdout. The child is killed on drop.
pub struct Pcm {
    child: Child,
    out: ChildStdout,
    bytes: Vec<u8>,
    /// stderr is drained on a thread so a chatty ffmpeg can never block on it.
    err: Option<std::thread::JoinHandle<String>>,
}

#[derive(Clone, Copy)]
pub enum SampleFormat {
    /// For playback: f32, exact for up to 24-bit sources.
    F32,
    /// For splitting: left-justified i32.
    S32,
}

impl Pcm {
    pub fn spawn(path: &Path, start: f64, fmt: SampleFormat) -> Result<Pcm, String> {
        let ff = locate().ok_or_else(|| install_hint().to_string())?;
        let mut c = command(&ff);
        c.args(["-v", "error", "-nostdin"]);
        if start > 0.0 {
            c.args(["-ss", &format!("{start:.6}")]);
        }
        let (f, codec) = match fmt {
            SampleFormat::F32 => ("f32le", "pcm_f32le"),
            SampleFormat::S32 => ("s32le", "pcm_s32le"),
        };
        c.arg("-i").arg(path).args(["-map", "0:a:0", "-vn", "-f", f, "-acodec", codec, "-"]);
        let mut child = c
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("не удалось запустить ffmpeg: {e}"))?;
        let out = child.stdout.take().ok_or("нет вывода ffmpeg")?;
        let err = child.stderr.take().map(|mut e| {
            std::thread::spawn(move || {
                let mut s = String::new();
                let _ = e.read_to_string(&mut s);
                s
            })
        });
        Ok(Pcm { child, out, bytes: Vec::new(), err })
    }

    /// Read up to `max` samples (4-byte) into `dst` (cleared first).
    /// Ok(false) at a clean end; Err with ffmpeg's message if it failed.
    fn read_raw(&mut self, max: usize) -> Result<bool, String> {
        self.bytes.resize(max * 4, 0);
        let mut n = 0;
        while n < self.bytes.len() {
            match self.out.read(&mut self.bytes[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        self.bytes.truncate(n - n % 4);
        if n == 0 {
            let status = self.child.wait().map_err(|e| e.to_string())?;
            if !status.success() {
                let msg = self.err.take().and_then(|h| h.join().ok()).unwrap_or_default();
                return Err(format!("ffmpeg: {}", msg.lines().last().unwrap_or("ошибка декодирования").trim()));
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub fn read_f32(&mut self, dst: &mut Vec<f32>, max: usize) -> Result<bool, String> {
        dst.clear();
        let more = self.read_raw(max)?;
        dst.extend(self.bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        Ok(more)
    }

    pub fn read_i32(&mut self, dst: &mut Vec<i32>, max: usize) -> Result<bool, String> {
        dst.clear();
        let more = self.read_raw(max)?;
        dst.extend(self.bytes.chunks_exact(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        Ok(more)
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
