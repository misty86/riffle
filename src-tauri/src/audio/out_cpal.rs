//! Output through cpal: WASAPI shared mode on Windows, CoreAudio on macOS.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

use super::Feeder;

pub struct Pick {
    device: cpal::Device,
    pub config: StreamConfig,
    format: SampleFormat,
    /// Output runs at the file's own rate (no resampling anywhere).
    pub native: bool,
}

/// `want = Some((rate, channels))` asks for the file's native format
/// (on macOS CoreAudio then switches the device rate); `None` takes the
/// device's current format.
pub fn pick(want: Option<(u32, usize)>) -> Result<Pick, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("Не найдено устройство вывода звука")?;
    let def = device
        .default_output_config()
        .map_err(|e| format!("Устройство вывода недоступно: {e}"))?;

    match want {
        None => Ok(Pick {
            device,
            config: def.config(),
            format: def.sample_format(),
            native: false,
        }),
        Some((rate, ch)) => {
            let supported = device
                .supported_output_configs()
                .map_err(|e| e.to_string())?
                .filter(|c| c.channels() as usize == ch)
                .filter(|c| c.min_sample_rate().0 <= rate && rate <= c.max_sample_rate().0)
                .max_by_key(|c| match c.sample_format() {
                    SampleFormat::F32 => 3,
                    SampleFormat::I32 => 2,
                    SampleFormat::I16 => 1,
                    _ => 0,
                })
                .ok_or_else(|| format!("{rate} Hz / {ch} ch не поддерживается"))?;
            let format = supported.sample_format();
            let config = supported.with_sample_rate(cpal::SampleRate(rate)).config();
            Ok(Pick { device, config, format, native: true })
        }
    }
}

pub fn build(pick: &Pick, feeder: Feeder) -> Result<cpal::Stream, String> {
    let stream = match pick.format {
        SampleFormat::I16 => build_typed::<i16>(pick, feeder),
        SampleFormat::U16 => build_typed::<u16>(pick, feeder),
        SampleFormat::I32 => build_typed::<i32>(pick, feeder),
        SampleFormat::F64 => build_typed::<f64>(pick, feeder),
        _ => build_typed::<f32>(pick, feeder),
    }?;
    stream.play().map_err(|e| format!("Не удалось запустить вывод: {e}"))?;
    Ok(stream)
}

fn build_typed<T>(pick: &Pick, mut feeder: Feeder) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut tmp: Vec<f32> = vec![0.0; 16384];
    pick.device
        .build_output_stream(
            &pick.config,
            move |data: &mut [T], _| {
                if tmp.len() < data.len() {
                    tmp.resize(data.len(), 0.0);
                }
                let buf = &mut tmp[..data.len()];
                feeder.fill(buf);
                for (d, s) in data.iter_mut().zip(buf.iter()) {
                    *d = T::from_sample(*s);
                }
            },
            |e| eprintln!("audio output error: {e}"),
            None,
        )
        .map_err(|e| format!("Не удалось открыть вывод: {e}"))
}
