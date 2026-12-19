//! Feed for the light show. The output callback copies what it is about to
//! play (mono, before volume) into a small lock-free ring, so the analysis
//! follows the sound the listener hears; the UI then asks, once per animation
//! frame, for the spectrum of the latest samples. Nothing here touches the
//! audio itself, and with the light show off the callback skips it entirely.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde::Serialize;

const RING: usize = 8192;
const FFT: usize = 2048;
pub const BANDS: usize = 32;
const LOW_HZ: f32 = 35.0;
const HIGH_HZ: f32 = 16_000.0;

struct Scope {
    buf: [AtomicU32; RING],
    /// Total frames written; the newest is at `(pos - 1) % RING`.
    pos: AtomicUsize,
    rate: AtomicU32,
    on: AtomicBool,
}

static SCOPE: Scope = Scope {
    buf: [const { AtomicU32::new(0) }; RING],
    pos: AtomicUsize::new(0),
    rate: AtomicU32::new(44_100),
    on: AtomicBool::new(false),
};

pub fn set_rate(rate: u32) {
    SCOPE.rate.store(rate, Ordering::Relaxed);
}

/// Called from the audio callback with interleaved samples.
pub fn push(samples: &[f32], channels: usize) {
    if channels == 0 || !SCOPE.on.load(Ordering::Relaxed) {
        return;
    }
    let mut p = SCOPE.pos.load(Ordering::Relaxed);
    let k = 1.0 / channels as f32;
    for frame in samples.chunks_exact(channels) {
        let m = frame.iter().sum::<f32>() * k;
        SCOPE.buf[p % RING].store(m.to_bits(), Ordering::Relaxed);
        p = p.wrapping_add(1);
    }
    SCOPE.pos.store(p, Ordering::Release);
}

#[derive(Serialize)]
pub struct Frame {
    /// Log-spaced from ~35 Hz to 16 kHz, each 0..1 (-70..-10 dBFS).
    bands: Vec<f32>,
    /// Overall loudness, 0..1 on the same scale.
    level: f32,
    /// False when nothing new has been played for a moment (pause, stop).
    fresh: bool,
}

struct Analyzer {
    window: Vec<f32>,
    window_sum: f32,
    re: Vec<f32>,
    im: Vec<f32>,
    last_pos: usize,
    last_new: Instant,
}

impl Analyzer {
    fn new() -> Self {
        let window: Vec<f32> = (0..FFT)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos())
            .collect();
        let window_sum = window.iter().sum();
        Self { window, window_sum, re: vec![0.0; FFT], im: vec![0.0; FFT], last_pos: 0, last_new: Instant::now() }
    }

    fn frame(&mut self) -> Frame {
        let pos = SCOPE.pos.load(Ordering::Acquire);
        if pos != self.last_pos {
            self.last_pos = pos;
            self.last_new = Instant::now();
        }
        let fresh = self.last_new.elapsed().as_millis() < 150;
        let rate = SCOPE.rate.load(Ordering::Relaxed) as f32;

        let mut power = 0.0f32;
        for i in 0..FFT {
            let s = if pos + i >= FFT {
                f32::from_bits(SCOPE.buf[(pos + i - FFT) % RING].load(Ordering::Relaxed))
            } else {
                0.0
            };
            if i >= FFT / 2 {
                power += s * s;
            }
            self.re[i] = s * self.window[i];
            self.im[i] = 0.0;
        }
        fft(&mut self.re, &mut self.im);

        // Amplitude spectrum scaled so a full-scale sine reads 1.0 (0 dBFS).
        let scale = 2.0 / self.window_sum;
        let amp = |k: usize| (self.re[k] * self.re[k] + self.im[k] * self.im[k]).sqrt() * scale;
        let bin_hz = rate / FFT as f32;
        let top = HIGH_HZ.min(rate / 2.0 - bin_hz);
        let mut bands = Vec::with_capacity(BANDS);
        for b in 0..BANDS {
            let f0 = LOW_HZ * (top / LOW_HZ).powf(b as f32 / BANDS as f32);
            let f1 = LOW_HZ * (top / LOW_HZ).powf((b + 1) as f32 / BANDS as f32);
            let (k0, k1) = ((f0 / bin_hz) as usize, (f1 / bin_hz) as usize);
            let a = if k1 > k0 {
                // The strongest bin: a note reads the same in a narrow or wide band.
                (k0..k1).map(amp).fold(0.0, f32::max)
            } else {
                amp(k0.max(1))
            };
            bands.push(to_unit(a));
        }
        let level = to_unit((power / (FFT / 2) as f32).sqrt() * std::f32::consts::SQRT_2);
        Frame { bands, level, fresh }
    }
}

fn to_unit(amplitude: f32) -> f32 {
    let db = 20.0 * (amplitude + 1e-9).log10();
    ((db + 70.0) / 60.0).clamp(0.0, 1.0)
}

/// In-place iterative radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -std::f32::consts::TAU / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let nr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = nr;
            }
        }
        len <<= 1;
    }
}

static ANALYZER: Mutex<Option<Analyzer>> = Mutex::new(None);

#[tauri::command]
pub fn viz_enable(on: bool) {
    SCOPE.on.store(on, Ordering::Relaxed);
}

#[tauri::command]
pub fn viz_frame() -> Frame {
    let mut a = ANALYZER.lock().unwrap();
    a.get_or_insert_with(Analyzer::new).frame()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_lands_in_its_band() {
        SCOPE.on.store(true, Ordering::Relaxed);
        set_rate(48_000);
        // 1 kHz at -20 dBFS, stereo.
        let s: Vec<f32> = (0..FFT * 2)
            .flat_map(|i| {
                let v = 0.1 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin();
                [v, v]
            })
            .collect();
        push(&s, 2);
        let f = Analyzer::new().frame();
        let (peak, &v) = f.bands.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
        let lo = LOW_HZ * (HIGH_HZ / LOW_HZ).powf(peak as f32 / BANDS as f32);
        let hi = LOW_HZ * (HIGH_HZ / LOW_HZ).powf((peak + 1) as f32 / BANDS as f32);
        assert!((lo..hi).contains(&1000.0), "peak band {lo}..{hi}");
        // -20 dBFS -> (70 - 20) / 60, give or take window leakage.
        assert!((v - 50.0 / 60.0).abs() < 0.05, "band value {v}");
        assert!((f.level - 50.0 / 60.0).abs() < 0.02, "level {}", f.level);
        assert!(f.bands[0] < 0.2 && f.bands[BANDS - 1] < 0.2);
    }
}
