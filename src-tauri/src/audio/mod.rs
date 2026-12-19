//! Audio engine.
//!
//! One "session" per playing track: a decoder thread fills a lock-free ring
//! buffer, an output (cpal stream, or a WASAPI exclusive thread on Windows)
//! drains it. Samples travel as f32, which represents 16- and 24-bit PCM
//! exactly, so with volume at 100% and a native-rate output the signal
//! reaches the DAC bit-for-bit.

mod decode;
mod out_cpal;
pub mod viz;
#[cfg(windows)]
mod out_wasapi;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rtrb::{Consumer, RingBuffer};
use serde::Serialize;

pub struct Shared {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    volume: AtomicU32,
    flush_gen: AtomicU64,
    flush_ack: AtomicU64,
    frames_out: AtomicU64,
    seek_base: AtomicU64,
    pub decoder_done: AtomicBool,
    drained: AtomicBool,
    seek_req: Mutex<Option<f64>>,
    seek_flag: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Shared {
    fn new(volume: f32) -> Self {
        Self {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(volume.to_bits()),
            flush_gen: AtomicU64::new(0),
            flush_ack: AtomicU64::new(0),
            frames_out: AtomicU64::new(0),
            seek_base: AtomicU64::new(0f64.to_bits()),
            decoder_done: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            seek_req: Mutex::new(None),
            seek_flag: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    pub fn seek_pending(&self) -> bool {
        self.seek_flag.load(Ordering::Relaxed)
    }

    fn request_seek(&self, t: f64) {
        *self.seek_req.lock().unwrap() = Some(t);
        self.seek_flag.store(true, Ordering::Release);
    }

    pub fn take_seek(&self) -> Option<f64> {
        if !self.seek_pending() {
            return None;
        }
        self.seek_flag.store(false, Ordering::Release);
        self.seek_req.lock().unwrap().take()
    }

    /// Called by the decoder after seeking: drop everything buffered and
    /// wait for the output to acknowledge, so no stale audio leaks through.
    pub fn flush(&self, new_base: f64) {
        self.decoder_done.store(false, Ordering::Release);
        self.drained.store(false, Ordering::Release);
        self.seek_base.store(new_base.to_bits(), Ordering::Release);
        let gen = self.flush_gen.fetch_add(1, Ordering::AcqRel) + 1;
        decode::wait_until(Duration::from_millis(500), || {
            self.flush_ack.load(Ordering::Acquire) >= gen || self.stop.load(Ordering::Relaxed)
        });
    }

    pub fn set_error(&self, e: String) {
        *self.error.lock().unwrap() = Some(e);
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }
}

/// Output-side reader of the ring buffer. Lives inside the audio callback.
pub struct Feeder {
    cons: Consumer<f32>,
    shared: Arc<Shared>,
    ack: u64,
    channels: usize,
}

impl Feeder {
    pub fn fill(&mut self, out: &mut [f32]) {
        let gen = self.shared.flush_gen.load(Ordering::Acquire);
        if gen != self.ack {
            let n = self.cons.slots();
            if let Ok(chunk) = self.cons.read_chunk(n) {
                chunk.commit_all();
            }
            self.shared.frames_out.store(0, Ordering::Release);
            self.ack = gen;
            self.shared.flush_ack.store(gen, Ordering::Release);
            out.fill(0.0);
            return;
        }
        if self.shared.paused.load(Ordering::Relaxed) {
            out.fill(0.0);
            return;
        }
        let got = self.cons.pop_partial_slice(out).0.len();
        out[got..].fill(0.0);
        if got > 0 {
            viz::push(&out[..got], self.channels);
            let vol = self.shared.volume();
            if vol != 1.0 {
                out[..got].iter_mut().for_each(|s| *s *= vol);
            }
            self.shared.frames_out.fetch_add((got / self.channels) as u64, Ordering::AcqRel);
        } else if self.shared.decoder_done.load(Ordering::Acquire) {
            self.shared.drained.store(true, Ordering::Release);
        }
    }
}

/// Held only to keep the output alive; dropping it stops the sound.
#[allow(dead_code)]
enum Output {
    Cpal(cpal::Stream),
    #[cfg(windows)]
    Wasapi(out_wasapi::WasapiOut),
}

struct Session {
    shared: Arc<Shared>,
    decoder: Option<JoinHandle<()>>,
    output: Option<Output>,
    out_rate: u32,
    duration: f64,
    path: PathBuf,
    key: String,
    output_desc: String,
    source_desc: String,
    native: bool,
    notice: Option<String>,
}

impl Session {
    fn position(&self) -> f64 {
        let base = f64::from_bits(self.shared.seek_base.load(Ordering::Acquire));
        base + self.shared.frames_out.load(Ordering::Acquire) as f64 / self.out_rate as f64
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.decoder.take() {
            let _ = h.join();
        }
        self.output.take();
    }
}

#[derive(Serialize, Clone, Default)]
pub struct Status {
    pub key: Option<String>,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub ended: bool,
    pub output: String,
    pub source: String,
    pub bit_perfect: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
}

enum Cmd {
    Play { path: PathBuf, key: String, start: f64, reply: Sender<Result<(), String>> },
    Toggle,
    Seek(f64),
    Volume(f32),
    Exclusive(bool),
    StopIf { path: Option<PathBuf>, reply: Sender<()> },
    Status(Sender<Status>),
}

#[derive(Clone)]
pub struct Player {
    tx: Sender<Cmd>,
}

impl Player {
    pub fn new(exclusive: bool, volume: f32) -> Self {
        let (tx, rx) = channel();
        thread::Builder::new()
            .name("riffle-player".into())
            .spawn(move || player_thread(rx, exclusive, volume))
            .expect("player thread");
        Self { tx }
    }

    pub fn play(&self, path: PathBuf, key: String, start: f64) -> Result<(), String> {
        let (reply, rx) = channel();
        self.tx.send(Cmd::Play { path, key, start, reply }).map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    pub fn toggle(&self) {
        let _ = self.tx.send(Cmd::Toggle);
    }

    pub fn seek(&self, t: f64) {
        let _ = self.tx.send(Cmd::Seek(t));
    }

    pub fn set_volume(&self, v: f32) {
        let _ = self.tx.send(Cmd::Volume(v));
    }

    pub fn set_exclusive(&self, on: bool) {
        let _ = self.tx.send(Cmd::Exclusive(on));
    }

    /// Stop playback (only if the given file is the one playing, when given)
    /// and wait until the file handle is closed.
    pub fn stop_if(&self, path: Option<PathBuf>) {
        let (reply, rx) = channel();
        if self.tx.send(Cmd::StopIf { path, reply }).is_ok() {
            let _ = rx.recv();
        }
    }

    pub fn status(&self) -> Status {
        let (reply, rx) = channel();
        if self.tx.send(Cmd::Status(reply)).is_err() {
            return Status::default();
        }
        rx.recv().unwrap_or_default()
    }
}

fn player_thread(rx: Receiver<Cmd>, mut exclusive: bool, mut volume: f32) {
    let mut session: Option<Session> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Play { path, key, start, reply } => {
                session = None; // close the previous output first
                match start_session(&path, key, start, exclusive, volume, false) {
                    Ok(s) => {
                        session = Some(s);
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Cmd::Toggle => {
                if let Some(s) = &session {
                    let ended = s.shared.drained.load(Ordering::Acquire);
                    if ended {
                        s.shared.request_seek(0.0);
                        s.shared.paused.store(false, Ordering::Release);
                    } else {
                        let p = s.shared.paused.load(Ordering::Acquire);
                        s.shared.paused.store(!p, Ordering::Release);
                    }
                }
            }
            Cmd::Seek(t) => {
                if let Some(s) = &session {
                    s.shared.request_seek(t);
                }
            }
            Cmd::Volume(v) => {
                volume = v.clamp(0.0, 1.0);
                if let Some(s) = &session {
                    s.shared.volume.store(volume.to_bits(), Ordering::Relaxed);
                }
            }
            Cmd::Exclusive(on) => {
                if on != exclusive {
                    exclusive = on;
                    // Re-open the current track in the new mode at the same spot.
                    if let Some(s) = session.take() {
                        let (path, key, pos) = (s.path.clone(), s.key.clone(), s.position());
                        let paused = s.shared.paused.load(Ordering::Acquire);
                        drop(s);
                        session = start_session(&path, key, pos, exclusive, volume, paused).ok();
                    }
                }
            }
            Cmd::StopIf { path, reply } => {
                let hit = match (&session, &path) {
                    (Some(s), Some(p)) => &s.path == p,
                    (Some(_), None) => true,
                    _ => false,
                };
                if hit {
                    session = None;
                }
                let _ = reply.send(());
            }
            Cmd::Status(reply) => {
                let st = match &session {
                    None => Status::default(),
                    Some(s) => {
                        let ended = s.shared.drained.load(Ordering::Acquire)
                            && s.shared.decoder_done.load(Ordering::Acquire);
                        Status {
                            key: Some(s.key.clone()),
                            playing: !s.shared.paused.load(Ordering::Acquire) && !ended,
                            position: s.position().min(if s.duration > 0.0 { s.duration } else { f64::MAX }),
                            duration: s.duration,
                            ended,
                            output: s.output_desc.clone(),
                            source: s.source_desc.clone(),
                            bit_perfect: s.native && volume == 1.0,
                            error: s.shared.error.lock().unwrap().clone(),
                            notice: s.notice.clone(),
                        }
                    }
                };
                let _ = reply.send(st);
            }
        }
    }
}

fn khz(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f64 / 1000.0)
    }
}

fn start_session(
    path: &PathBuf,
    key: String,
    start: f64,
    exclusive: bool,
    volume: f32,
    paused: bool,
) -> Result<Session, String> {
    let src = decode::open(path)?;
    let shared = Arc::new(Shared::new(volume));
    shared.paused.store(paused, Ordering::Release);

    let source_desc = match src.bits {
        Some(b) => format!("{}-bit / {}", b, khz(src.rate)),
        None => khz(src.rate),
    };
    // Native outputs need at least stereo; mono is duplicated (still bit-exact).
    let native_ch = if src.channels == 1 { 2 } else { src.channels };

    let mut notice = None;

    // Windows bit-perfect path: a WASAPI exclusive thread.
    #[cfg(windows)]
    let wasapi = if exclusive {
        match out_wasapi::open(src.rate, native_ch, src.bits) {
            Ok(w) => Some(w),
            Err(e) => {
                notice = Some(format!("Эксклюзивный режим недоступен: {e}. Играю в общем режиме."));
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(windows))]
    let wasapi: Option<()> = None;

    // macOS bit-perfect path: cpal at the file's rate (CoreAudio switches the
    // device's nominal rate). Otherwise: device's own rate + resampling.
    let mut cpal_pick = None;
    if wasapi.is_none() {
        let native_pick = if exclusive && cfg!(not(windows)) {
            match out_cpal::pick(Some((src.rate, native_ch))) {
                Ok(p) => Some(p),
                Err(_) => {
                    notice = Some(format!(
                        "Устройство не поддерживает {}. Играю в общем режиме с ресэмплингом.",
                        khz(src.rate)
                    ));
                    None
                }
            }
        } else {
            None
        };
        cpal_pick = Some(match native_pick {
            Some(p) => p,
            None => out_cpal::pick(None)?,
        });
    }

    let (out_rate, out_ch) = match &cpal_pick {
        Some(p) => (p.config.sample_rate.0, p.config.channels as usize),
        None => (src.rate, native_ch),
    };

    let cap = (out_rate as usize * out_ch / 2).max(8192) / out_ch * out_ch;
    let (prod, cons) = RingBuffer::<f32>::new(cap);
    let feeder = Feeder { cons, shared: shared.clone(), ack: 0, channels: out_ch };
    viz::set_rate(out_rate);

    let (output, output_desc, native) = match cpal_pick {
        #[cfg(windows)]
        None => {
            let (out, feeder_tx, desc) = wasapi.expect("wasapi output");
            feeder_tx.send(feeder).map_err(|_| "Поток вывода завершился".to_string())?;
            (Output::Wasapi(out), desc, true)
        }
        #[cfg(not(windows))]
        None => unreachable!(),
        Some(p) => {
            let stream = out_cpal::build(&p, feeder)?;
            let native = p.native;
            let desc = if native {
                format!("CoreAudio · {} нативно", khz(out_rate))
            } else if out_rate != src.rate {
                format!("Общий режим · {} → {}", khz(src.rate), khz(out_rate))
            } else {
                format!("Общий режим · {}", khz(out_rate))
            };
            (Output::Cpal(stream), desc, native)
        }
    };

    if start > 0.0 {
        shared.request_seek(start);
    }
    let duration = src.duration;
    let dec_shared = shared.clone();
    let decoder = thread::Builder::new()
        .name("riffle-decoder".into())
        .spawn(move || decode::run(src, prod, dec_shared, out_rate, out_ch))
        .map_err(|e| e.to_string())?;

    Ok(Session {
        shared,
        decoder: Some(decoder),
        output: Some(output),
        out_rate,
        duration,
        path: path.clone(),
        key,
        output_desc,
        source_desc,
        native,
        notice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Quiet (-30 dBFS) stereo sine WAV of the given format.
    fn write_wav(path: &std::path::Path, rate: u32, bits: u16, secs: f32) {
        let frames = (rate as f32 * secs) as u32;
        let bps = (bits / 8) as u32;
        let data_len = frames * 2 * bps;
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&2u16.to_le_bytes()).unwrap();
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 2 * bps).to_le_bytes()).unwrap();
        f.write_all(&((2 * bps) as u16).to_le_bytes()).unwrap();
        f.write_all(&bits.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        let full = ((1u32 << (bits - 1)) - 1) as f32;
        for i in 0..frames {
            let v = ((i as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.03 * full) as i32;
            for _ in 0..2 {
                f.write_all(&v.to_le_bytes()[..bps as usize]).unwrap();
            }
        }
    }

    /// Plays real audio on the default device. Run with:
    /// cargo test smoke -- --ignored --nocapture
    #[test]
    #[ignore]
    fn smoke_playback() {
        let dir = std::env::temp_dir();
        for (rate, bits) in [(44_100u32, 16u16), (96_000, 24)] {
            let path = dir.join(format!("riffle-smoke-{rate}-{bits}.wav"));
            write_wav(&path, rate, bits, 6.0);
            for exclusive in [false, true] {
                let p = Player::new(exclusive, 1.0);
                p.play(path.clone(), "t".into(), 0.0).expect("play");
                thread::sleep(Duration::from_millis(1000));
                let s = p.status();
                println!(
                    "{rate}/{bits} excl={exclusive}: out='{}' src='{}' bp={} pos={:.2} dur={:.2} notice={:?} err={:?}",
                    s.output, s.source, s.bit_perfect, s.position, s.duration, s.notice, s.error
                );
                assert!(s.playing && s.position > 0.5, "position should advance");
                assert!((s.duration - 6.0).abs() < 0.01);

                p.seek(4.0);
                thread::sleep(Duration::from_millis(500));
                let s = p.status();
                assert!(s.position >= 4.0 && s.position < 5.0, "seek: {}", s.position);

                p.toggle();
                thread::sleep(Duration::from_millis(200));
                let a = p.status().position;
                thread::sleep(Duration::from_millis(400));
                let b = p.status().position;
                assert!(!p.status().playing && (a - b).abs() < 1e-9, "pause holds position");

                p.toggle();
                thread::sleep(Duration::from_millis(2500));
                let s = p.status();
                assert!(s.ended, "should reach the end, pos {}", s.position);
                p.stop_if(None);
                assert!(p.status().key.is_none());
            }
            let _ = std::fs::remove_file(&path);
        }
    }
}
