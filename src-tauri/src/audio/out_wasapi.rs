//! Windows bit-perfect output: WASAPI exclusive mode, integer PCM at the
//! file's own sample rate. Polling timing is used because event-driven
//! exclusive mode stutters with the stock Windows USB audio driver.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wasapi::{
    calculate_period_100ns, get_default_device, initialize_mta, AudioClient, Direction, SampleType, StreamMode,
    WaveFormat,
};

use super::Feeder;

pub struct WasapiOut {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for WasapiOut {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Layout {
    store: usize,
    valid: usize,
}

/// Container layouts to try, best first. Never fewer valid bits than the
/// source has: that would not be bit-perfect, so we'd rather fall back.
fn candidates(bits: Option<u32>) -> Vec<Layout> {
    let l = |store, valid| Layout { store, valid };
    match bits {
        Some(16) => vec![l(16, 16), l(32, 24), l(24, 24), l(32, 32)],
        Some(b) if b <= 24 => vec![l(24, 24), l(32, 24), l(32, 32)],
        _ => vec![l(32, 32), l(32, 24), l(24, 24)],
    }
}

fn hz(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f64 / 1000.0)
    }
}

/// Opens the device on a dedicated thread (COM objects stay there).
/// Returns once the device is initialized; the thread then waits for the
/// feeder and starts streaming.
pub fn open(rate: u32, channels: usize, bits: Option<u32>) -> Result<(WasapiOut, Sender<Feeder>, String), String> {
    let (ready_tx, ready_rx) = channel::<Result<String, String>>();
    let (feeder_tx, feeder_rx) = channel::<Feeder>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();

    let handle = thread::Builder::new()
        .name("riffle-wasapi".into())
        .spawn(move || {
            let _ = initialize_mta();
            let setup = (|| -> Result<(AudioClient, wasapi::AudioRenderClient, Layout, i64), String> {
                let device = get_default_device(&Direction::Render).map_err(|e| e.to_string())?;
                let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;

                let mut found = None;
                for lay in candidates(bits) {
                    let fmt = WaveFormat::new(lay.store, lay.valid, &SampleType::Int, rate as usize, channels, None);
                    if let Ok(f) = client.is_supported_exclusive_with_quirks(&fmt) {
                        found = Some((lay, f));
                        break;
                    }
                }
                let (lay, fmt) = found.ok_or_else(|| {
                    format!("устройство не принимает {} / {} каналов", hz(rate), channels)
                })?;

                let (def_period, _min) = client.get_device_period().map_err(|e| e.to_string())?;
                let period = client
                    .calculate_aligned_period_near(def_period, Some(128), &fmt)
                    .map_err(|e| e.to_string())?;
                let mode = StreamMode::PollingExclusive { period_hns: period, buffer_duration_hns: 16 * period };
                let mut used_period = period;
                if let Err(e) = client.initialize_client(&fmt, &Direction::Render, &mode) {
                    // Most likely AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: retry with the size the driver wants.
                    let frames = client.get_buffer_size().map_err(|_| e.to_string())?;
                    used_period = calculate_period_100ns(frames as i64, rate as i64);
                    client = device.get_iaudioclient().map_err(|e| e.to_string())?;
                    let mode = StreamMode::PollingExclusive {
                        period_hns: used_period,
                        buffer_duration_hns: 16 * used_period,
                    };
                    client
                        .initialize_client(&fmt, &Direction::Render, &mode)
                        .map_err(|e2| format!("{e2} (первая попытка: {e})"))?;
                }
                let render = client.get_audiorenderclient().map_err(|e| e.to_string())?;
                Ok((client, render, lay, used_period))
            })();

            let (client, render, lay, period) = match setup {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(format!("WASAPI Exclusive · {}-bit / {}", lay.valid, hz(rate))));

            let Ok(mut feeder) = feeder_rx.recv() else { return };
            let bytes_per_sample = lay.store / 8;
            let block = bytes_per_sample * channels;
            let mut fbuf: Vec<f32> = Vec::new();
            let mut bytes: Vec<u8> = Vec::new();
            let sleep = Duration::from_micros((period as u64 / 10 / 2).clamp(1000, 20000));

            // Pre-fill the device buffer with silence before starting.
            if let Ok(n) = client.get_available_space_in_frames() {
                let _ = render.write_to_device(n as usize, &vec![0u8; n as usize * block], None);
            }
            if client.start_stream().is_err() {
                return;
            }
            while !stop_t.load(Ordering::Acquire) {
                let frames = match client.get_available_space_in_frames() {
                    Ok(n) => n as usize,
                    Err(e) => {
                        feeder.shared.set_error(format!("Устройство вывода отключено: {e}"));
                        break;
                    }
                };
                if frames > 0 {
                    fbuf.resize(frames * channels, 0.0);
                    feeder.fill(&mut fbuf);
                    to_pcm(&fbuf, lay, &mut bytes);
                    if render.write_to_device(frames, &bytes, None).is_err() {
                        break;
                    }
                }
                thread::sleep(sleep);
            }
            let _ = client.stop_stream();
        })
        .map_err(|e| e.to_string())?;

    match ready_rx.recv() {
        Ok(Ok(desc)) => Ok((WasapiOut { stop, handle: Some(handle) }, feeder_tx, desc)),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => Err("поток WASAPI завершился".into()),
    }
}

/// f32 -> little-endian integer PCM. Exact for 16/24-bit sources at volume 1.0.
fn to_pcm(input: &[f32], lay: Layout, out: &mut Vec<u8>) {
    out.clear();
    let scale = (1u64 << (lay.valid - 1)) as f64;
    let max = scale - 1.0;
    for &s in input {
        let v = (s as f64 * scale).round().clamp(-scale, max) as i64;
        match lay.store {
            16 => out.extend_from_slice(&(v as i16).to_le_bytes()),
            24 => out.extend_from_slice(&(v as i32).to_le_bytes()[..3]),
            _ => {
                let shifted = (v << (32 - lay.valid)) as i32;
                out.extend_from_slice(&shifted.to_le_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_roundtrip_is_exact() {
        // 24-bit sample values must survive int -> f32 -> int unchanged.
        let samples: Vec<i32> = vec![0, 1, -1, 8_388_607, -8_388_608, 1_234_567, -7_654_321];
        let floats: Vec<f32> = samples.iter().map(|&v| v as f32 / 8_388_608.0).collect();
        let mut out = Vec::new();
        to_pcm(&floats, Layout { store: 32, valid: 24 }, &mut out);
        let back: Vec<i32> = out.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) >> 8).collect();
        assert_eq!(samples, back);
    }
}
