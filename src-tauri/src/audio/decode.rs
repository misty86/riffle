//! Decoding thread: file -> symphonia -> (optional channel map / resample) -> ring buffer.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rtrb::Producer;
use rubato::{FftFixedIn, Resampler};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymErr;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use super::Shared;

pub struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    pub rate: u32,
    pub channels: usize,
    pub bits: Option<u32>,
    pub duration: f64,
}

pub fn open(path: &Path) -> Result<Source, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "ape" {
        return Err("APE пока не воспроизводится (будет через ffmpeg). Сортировать его можно.".into());
    }
    let file = File::open(path).map_err(|e| format!("Не удалось открыть файл: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(&ext);
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions { enable_gapless: true, ..Default::default() },
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("Формат не поддерживается: {e}"))?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("В файле нет аудиодорожки")?;
    let params = track.codec_params.clone();
    let track_id = track.id;
    let decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|e| format!("Кодек не поддерживается: {e}"))?;
    let rate = params.sample_rate.ok_or("Неизвестная частота дискретизации")?;
    let channels = params.channels.map(|c| c.count()).unwrap_or(2).max(1);
    let duration = match (params.n_frames, params.time_base) {
        (Some(n), Some(tb)) => {
            let t = tb.calc_time(n);
            t.seconds as f64 + t.frac
        }
        (Some(n), None) => n as f64 / rate as f64,
        _ => 0.0,
    };
    Ok(Source {
        format,
        decoder,
        track_id,
        time_base: params.time_base,
        rate,
        channels,
        bits: params.bits_per_sample,
        duration,
    })
}

/// Fixed-ratio, high quality resampler (only used in shared mode when the
/// device runs at a different rate than the file).
struct Resamp {
    inner: FftFixedIn<f32>,
    channels: usize,
    pending: Vec<Vec<f32>>,
    skip: usize,
}

impl Resamp {
    fn new(from: u32, to: u32, channels: usize) -> Option<Self> {
        let inner = FftFixedIn::<f32>::new(from as usize, to as usize, 1024, 2, channels).ok()?;
        let skip = inner.output_delay();
        Some(Self { inner, channels, pending: vec![Vec::new(); channels], skip })
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.pending.iter_mut().for_each(Vec::clear);
        self.skip = self.inner.output_delay();
    }

    fn interleave(&mut self, out: Vec<Vec<f32>>, dst: &mut Vec<f32>) {
        let frames = out.first().map(|c| c.len()).unwrap_or(0);
        let start = self.skip.min(frames);
        self.skip -= start;
        for f in start..frames {
            for c in 0..self.channels {
                dst.push(out[c][f]);
            }
        }
    }

    /// Feed interleaved frames, append resampled interleaved frames to `dst`.
    fn process(&mut self, input: &[f32], dst: &mut Vec<f32>) {
        for frame in input.chunks_exact(self.channels) {
            for (c, s) in frame.iter().enumerate() {
                self.pending[c].push(*s);
            }
        }
        loop {
            let need = self.inner.input_frames_next();
            if self.pending[0].len() < need {
                break;
            }
            let chunk: Vec<Vec<f32>> = self.pending.iter_mut().map(|p| p.drain(..need).collect()).collect();
            if let Ok(out) = self.inner.process(&chunk, None) {
                self.interleave(out, dst);
            }
        }
    }

    fn finish(&mut self, dst: &mut Vec<f32>) {
        if self.pending[0].is_empty() {
            return;
        }
        let rest: Vec<Vec<f32>> = self.pending.iter_mut().map(std::mem::take).collect();
        if let Ok(out) = self.inner.process_partial(Some(&rest), None) {
            self.interleave(out, dst);
        }
    }
}

enum Push {
    Done,
    Interrupted,
}

/// Push whole frames into the ring, waiting for space. Interrupted on stop/seek.
fn push_frames(prod: &mut Producer<f32>, mut data: &[f32], channels: usize, shared: &Shared) -> Push {
    while !data.is_empty() {
        if shared.stop.load(Ordering::Relaxed) || shared.seek_pending() {
            return Push::Interrupted;
        }
        let room = prod.slots() / channels * channels;
        let n = room.min(data.len());
        if n == 0 {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let _ = prod.push_entire_slice(&data[..n]);
        data = &data[n..];
    }
    Push::Done
}

fn map_channels(input: &[f32], from: usize, to: usize, dst: &mut Vec<f32>) {
    dst.clear();
    if from == to {
        dst.extend_from_slice(input);
        return;
    }
    for frame in input.chunks_exact(from) {
        for c in 0..to {
            dst.push(frame[c.min(from - 1)]);
        }
    }
}

pub fn run(mut src: Source, mut prod: Producer<f32>, shared: Arc<Shared>, out_rate: u32, out_ch: usize) {
    let mut resamp = if src.rate != out_rate { Resamp::new(src.rate, out_rate, out_ch) } else { None };
    let mut sbuf: Option<SampleBuffer<f32>> = None;
    let mut mapped: Vec<f32> = Vec::new();
    let mut resampled: Vec<f32> = Vec::new();
    // Frames (at the source rate) to drop after an accurate seek.
    let mut skip_frames: usize = 0;

    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }

        if let Some(target) = shared.take_seek() {
            let target = target.max(0.0);
            let res = src.format.seek(
                SeekMode::Accurate,
                SeekTo::Time { time: Time::from(target), track_id: Some(src.track_id) },
            );
            src.decoder.reset();
            if let Some(r) = resamp.as_mut() {
                r.reset();
            }
            let base = match res {
                Ok(s) => {
                    let to_secs = |ts: u64| match src.time_base {
                        Some(tb) => {
                            let t = tb.calc_time(ts);
                            t.seconds as f64 + t.frac
                        }
                        None => ts as f64 / src.rate as f64,
                    };
                    let req = to_secs(s.required_ts);
                    let act = to_secs(s.actual_ts);
                    skip_frames = ((req - act).max(0.0) * src.rate as f64).round() as usize;
                    req
                }
                Err(_) => {
                    skip_frames = 0;
                    0.0
                }
            };
            shared.flush(base);
            continue;
        }

        if shared.decoder_done.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(15));
            continue;
        }

        let packet = match src.format.next_packet() {
            Ok(p) => p,
            Err(SymErr::ResetRequired) => {
                src.decoder.reset();
                continue;
            }
            Err(e) => {
                // EOF (or a broken tail): flush the resampler and finish.
                if !matches!(&e, SymErr::IoError(io) if io.kind() == std::io::ErrorKind::UnexpectedEof) {
                    shared.set_error(format!("Ошибка чтения: {e}"));
                }
                if let Some(r) = resamp.as_mut() {
                    resampled.clear();
                    r.finish(&mut resampled);
                    let tail = std::mem::take(&mut resampled);
                    push_frames(&mut prod, &tail, out_ch, &shared);
                    resampled = tail;
                }
                shared.decoder_done.store(true, Ordering::Release);
                continue;
            }
        };
        if packet.track_id() != src.track_id {
            continue;
        }
        let decoded = match src.decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymErr::DecodeError(_)) | Err(SymErr::IoError(_)) => continue,
            Err(e) => {
                shared.set_error(format!("Ошибка декодирования: {e}"));
                shared.decoder_done.store(true, Ordering::Release);
                continue;
            }
        };
        let spec = *decoded.spec();
        let cap = decoded.capacity() as u64;
        let buf = match &mut sbuf {
            Some(b) if b.capacity() >= decoded.capacity() * spec.channels.count() => b,
            _ => sbuf.insert(SampleBuffer::<f32>::new(cap, spec)),
        };
        buf.copy_interleaved_ref(decoded);
        let src_ch = spec.channels.count().max(1);
        let mut samples = buf.samples();
        if skip_frames > 0 {
            let frames = samples.len() / src_ch;
            let k = skip_frames.min(frames);
            skip_frames -= k;
            samples = &samples[k * src_ch..];
        }
        map_channels(samples, src_ch, out_ch, &mut mapped);

        let result = if let Some(r) = resamp.as_mut() {
            resampled.clear();
            r.process(&mapped, &mut resampled);
            push_frames(&mut prod, &resampled, out_ch, &shared)
        } else {
            push_frames(&mut prod, &mapped, out_ch, &shared)
        };
        if let Push::Interrupted = result {
            continue;
        }
    }
}

/// Wait (bounded) until `cond` is true.
pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !cond() {
        if start.elapsed() > timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
    true
}
