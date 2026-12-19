//! Splitting an album image (one big file + .cue) into per-track FLAC files.
//! Lossless: samples are decoded to integers and re-encoded unchanged, cut
//! exactly at the cue's INDEX 01 positions (CD frames, 1/75 s).

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use flacenc::component::BitRepr;
use flacenc::error::Verify;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymErr;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;

use crate::cue::{self, CueTrack, Image};
use crate::ffmpeg;
use crate::library;

/// Windows-illegal characters (also unsafe on macOS for '/' and ':').
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let s = s.trim().trim_end_matches('.').trim().to_string();
    if s.is_empty() { "Track".into() } else { s }
}

/// "01. Song" / "3 - Song" / "12) Song" -> "Song": some sheets repeat the
/// number inside TITLE, which would give "01 - 01. Song.flac".
fn strip_number(title: &str) -> &str {
    let t = title.trim_start();
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return title;
    }
    let rest = t[digits..].trim_start();
    for sep in ['.', ')', '-', '–'] {
        if let Some(r) = rest.strip_prefix(sep) {
            let r = r.trim_start();
            if !r.is_empty() {
                return r;
            }
        }
    }
    title
}

/// Insert a VORBIS_COMMENT block after the encoder's STREAMINFO.
fn with_tags(flac: &[u8], tags: &[(&str, String)]) -> Result<Vec<u8>, String> {
    if flac.get(..4) != Some(b"fLaC") {
        return Err("кодировщик вернул не FLAC".into());
    }
    let mut pos = 4;
    let mut blocks: Vec<&[u8]> = Vec::new();
    loop {
        let header = flac.get(pos..pos + 4).ok_or("битый FLAC")?;
        let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        blocks.push(flac.get(pos..pos + 4 + len).ok_or("битый FLAC")?);
        pos += 4 + len;
        if header[0] & 0x80 != 0 {
            break;
        }
    }
    let mut body = Vec::new();
    let vendor = b"Riffle";
    body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    body.extend_from_slice(vendor);
    let entries: Vec<String> = tags.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={v}")).collect();
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in &entries {
        body.extend_from_slice(&(e.len() as u32).to_le_bytes());
        body.extend_from_slice(e.as_bytes());
    }

    let mut out = Vec::with_capacity(flac.len() + body.len() + 8);
    out.extend_from_slice(b"fLaC");
    for b in blocks {
        let start = out.len();
        out.push(b[0] & 0x7f); // no longer the last block
        out.extend_from_slice(&b[1..]);
        if b[0] & 0x7f == 0 && b.len() >= 8 {
            // STREAMINFO: flacenc counts the short final block in "min block size";
            // the spec excludes it, and decoders (symphonia) then misread the stream
            // as variable-blocksize. Fixed-blocksize stream: min = max.
            let (min, max) = (start + 4, start + 6);
            let max_bytes = [out[max], out[max + 1]];
            out[min..min + 2].copy_from_slice(&max_bytes);
        }
    }
    let len = body.len() as u32;
    out.push(0x80 | 4); // last block, type VORBIS_COMMENT
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.extend_from_slice(&body);
    out.extend_from_slice(&flac[pos..]);
    Ok(out)
}

/// flacenc accepts at most 96 kHz, while FLAC itself goes up to 655350 Hz.
const FLACENC_MAX_RATE: usize = 96_000;

fn encode_flac(samples: &[i32], channels: usize, bits: usize, rate: usize) -> Result<Vec<u8>, String> {
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|e| format!("{e:?}"))?;
    // Above 96 kHz encode with 96 kHz as a stand-in (the rate doesn't affect
    // the compressed samples), then write the real rate into the headers.
    let high = rate > FLACENC_MAX_RATE;
    let enc_rate = if high { FLACENC_MAX_RATE } else { rate };
    let source = flacenc::source::MemSource::from_samples(samples, channels, bits, enc_rate);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| format!("ошибка кодирования FLAC: {e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).map_err(|e| format!("{e:?}"))?;
    let mut flac = sink.as_slice().to_vec();
    if high {
        let mut frame_lens = Vec::with_capacity(stream.frame_count());
        for i in 0..stream.frame_count() {
            let mut fs = flacenc::bitsink::ByteSink::new();
            stream.frame(i).unwrap().write(&mut fs).map_err(|e| format!("{e:?}"))?;
            frame_lens.push(fs.as_slice().len());
        }
        set_sample_rate(&mut flac, &frame_lens, rate as u32)?;
    }
    Ok(flac)
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x07 } else { crc << 1 };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
        }
    }
    crc
}

/// Rewrite the sample rate of a FLAC stream encoded with a stand-in 96 kHz:
/// STREAMINFO's 20-bit field and every frame header's rate code (96 kHz has
/// a 4-bit code with no extra bytes; 176.4/192 kHz have their own, any other
/// rate uses "see STREAMINFO"), with both frame CRCs recomputed.
/// `frame_lens` are the byte lengths of the frames, which end the stream.
fn set_sample_rate(flac: &mut [u8], frame_lens: &[usize], rate: u32) -> Result<(), String> {
    if flac.get(..4) != Some(b"fLaC") || flac.len() < 42 || flac[4] & 0x7f != 0 || rate >= 1 << 20 {
        return Err("битый FLAC".into());
    }
    // STREAMINFO data starts at 8; the rate is the 20 bits from byte 18.
    flac[18] = (rate >> 12) as u8;
    flac[19] = (rate >> 4) as u8;
    flac[20] = (flac[20] & 0x0f) | (((rate & 0x0f) as u8) << 4);

    let code = match rate {
        176_400 => 0b0010,
        192_000 => 0b0011,
        _ => 0b0000,
    };
    let total: usize = frame_lens.iter().sum();
    let mut pos = flac.len().checked_sub(total).ok_or("битый FLAC")?;
    for &len in frame_lens {
        let f = &mut flac[pos..pos + len];
        if len < 8 || f[0] != 0xff || f[1] & 0xfe != 0xf8 || f[2] & 0x0f != 0b1011 {
            return Err("неожиданный заголовок фрейма FLAC".into());
        }
        f[2] = (f[2] & 0xf0) | code;
        // Header: 4 bytes, the UTF-8-style frame number, optional block size bytes, then CRC-8.
        let n = match f[4].leading_ones() {
            0 => 1,
            k @ 2..=7 => k as usize,
            _ => return Err("неожиданный заголовок фрейма FLAC".into()),
        };
        let crc_at = 4 + n + match f[2] >> 4 {
            0b0110 => 1,
            0b0111 => 2,
            _ => 0,
        };
        f[crc_at] = crc8(&f[..crc_at]);
        let c = crc16(&f[..len - 2]).to_be_bytes();
        f[len - 2..].copy_from_slice(&c);
        pos += len;
    }
    Ok(())
}

fn image_tags(rev: &MetadataRevision, into: &mut HashMap<&'static str, String>) {
    for tag in rev.tags() {
        let key = match tag.std_key {
            Some(StandardTagKey::Album) => "ALBUM",
            Some(StandardTagKey::AlbumArtist) => "ALBUMARTIST",
            Some(StandardTagKey::Artist) => "ARTIST",
            Some(StandardTagKey::Date) => "DATE",
            Some(StandardTagKey::Genre) => "GENRE",
            _ => continue,
        };
        into.entry(key).or_insert_with(|| tag.value.to_string());
    }
}

struct Writer<'a> {
    dir: &'a Path,
    tracks: Vec<&'a CueTrack>,
    album: HashMap<&'static str, String>,
    total: usize,
    disc: Option<String>,
    channels: usize,
    bits: usize,
    rate: usize,
    written: Vec<PathBuf>,
}

impl Writer<'_> {
    /// Title and tags of track `idx`, from the sheet plus the image's own tags.
    fn meta(&self, idx: usize) -> (String, [(&'static str, String); 9]) {
        let t = self.tracks[idx];
        let title = t
            .title
            .as_deref()
            .map(|s| strip_number(s).to_string())
            .unwrap_or_else(|| format!("Track {:02}", t.number));
        let album_artist = self.album.get("ALBUMARTIST").or(self.album.get("ARTIST")).cloned().unwrap_or_default();
        let tags = [
            ("TITLE", title.clone()),
            ("ARTIST", t.performer.clone().unwrap_or_else(|| album_artist.clone())),
            ("ALBUMARTIST", album_artist),
            ("ALBUM", self.album.get("ALBUM").cloned().unwrap_or_default()),
            ("TRACKNUMBER", t.number.to_string()),
            ("TRACKTOTAL", self.total.to_string()),
            ("DISCNUMBER", self.disc.clone().unwrap_or_default()),
            ("DATE", self.album.get("DATE").cloned().unwrap_or_default()),
            ("GENRE", self.album.get("GENRE").cloned().unwrap_or_default()),
        ];
        (title, tags)
    }

    fn target(&self, idx: usize, title: &str, ext: &str) -> PathBuf {
        let n = self.tracks[idx].number;
        library::unique_target(self.dir.join(format!("{n:02} - {}.{ext}", sanitize(title))))
    }

    fn write(&mut self, idx: usize, samples: &[i32]) -> Result<(), String> {
        if samples.is_empty() {
            return Err(format!("трек {} пустой: разметка не совпадает с файлом", self.tracks[idx].number));
        }
        let (title, tags) = self.meta(idx);
        let flac = encode_flac(samples, self.channels, self.bits, self.rate)?;
        let bytes = with_tags(&flac, &tags)?;
        let path = self.target(idx, &title, "flac");
        fs::write(&path, bytes).map_err(|e| format!("не удалось записать {}: {e}", path.display()))?;
        self.written.push(path);
        Ok(())
    }
}

/// Float images can't go into FLAC losslessly: cut them into WavPack tracks
/// (lossless float) with ffmpeg. One decode feeds every output; `atrim`
/// cuts at exact sample positions.
fn split_wavpack(
    image: &Path,
    w: &mut Writer,
    starts: &[u64],
    progress: &mut impl FnMut(usize, usize),
) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read};
    let ff = ffmpeg::locate().ok_or_else(|| ffmpeg::install_hint().to_string())?;
    let n = w.tracks.len();
    let mut cmd = ffmpeg::command(&ff);
    cmd.args(["-v", "error", "-nostdin", "-nostats", "-progress", "pipe:1", "-i"]).arg(image);
    for i in 0..n {
        let (title, tags) = w.meta(i);
        let path = w.target(i, &title, "wv");
        let trim = match starts.get(i + 1) {
            Some(end) => format!("atrim=start_sample={}:end_sample={end},asetpts=PTS-STARTPTS", starts[i]),
            None => format!("atrim=start_sample={},asetpts=PTS-STARTPTS", starts[i]),
        };
        cmd.args(["-map", "0:a:0", "-map_metadata", "-1", "-af", &trim, "-c:a", "wavpack"]);
        // APEv2 tag names, as foobar2000 & co. expect them.
        for (k, v) in tags.iter().filter(|(_, v)| !v.is_empty()) {
            let key = match *k {
                "TITLE" => "Title",
                "ARTIST" => "Artist",
                "ALBUMARTIST" => "Album Artist",
                "ALBUM" => "Album",
                "TRACKNUMBER" => "Track",
                "DISCNUMBER" => "Disc",
                "DATE" => "Year",
                "GENRE" => "Genre",
                _ => continue,
            };
            let v = if *k == "TRACKNUMBER" { format!("{v}/{}", w.total) } else { v.clone() };
            cmd.arg("-metadata").arg(format!("{key}={v}"));
        }
        cmd.arg(&path);
        w.written.push(path); // so a failure cleans it up
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("не удалось запустить ffmpeg: {e}"))?;
    let err = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = e.read_to_string(&mut s);
            s
        })
    });
    // -progress reports the output position; count the tracks it has passed.
    progress(0, n);
    let mut done = 0;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<u64>().ok()) else { continue };
            let frame = starts[0] + us * w.rate as u64 / 1_000_000;
            let passed = starts[1..].iter().filter(|s| **s <= frame).count();
            if passed > done {
                done = passed;
                progress(done, n);
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        let msg = err.and_then(|h| h.join().ok()).unwrap_or_default();
        return Err(format!("ffmpeg: {}", msg.lines().last().unwrap_or("ошибка кодирования WavPack").trim()));
    }
    if let Some(p) = w.written.iter().find(|p| fs::metadata(p).map(|m| m.len() < 64).unwrap_or(true)) {
        return Err(format!("трек {} пустой: разметка не совпадает с файлом", p.display()));
    }
    progress(n, n);
    Ok(())
}

/// Art that was only embedded in the image: keep it for the tracks as a folder cover.
fn save_cover(dir: &Path, cover: Option<(String, Vec<u8>)>) {
    let Some((mime, data)) = cover else { return };
    let has_folder_art = fs::read_dir(dir).map(|rd| {
        rd.filter_map(Result::ok).any(|e| {
            let x = e.path().extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            ["jpg", "jpeg", "png", "webp"].contains(&x.as_str())
        })
    });
    if matches!(has_folder_art, Ok(false)) {
        let name = if mime.contains("png") { "cover.png" } else { "cover.jpg" };
        let _ = fs::write(dir.join(name), data);
    }
}

/// Where the image's samples come from: symphonia, or ffmpeg for APE/WavPack.
enum Samples {
    Sym {
        format: Box<dyn symphonia::core::formats::FormatReader>,
        decoder: Box<dyn symphonia::core::codecs::Decoder>,
        track_id: u32,
        sbuf: Option<SampleBuffer<i32>>,
    },
    Ff(ffmpeg::Pcm),
}

impl Samples {
    /// Next block of interleaved, left-justified i32 samples. Fills in
    /// channels/bits from the first packet when the container didn't say.
    fn next(&mut self, out: &mut Vec<i32>, channels: &mut usize, bits: &mut usize) -> Result<bool, String> {
        match self {
            Samples::Ff(pcm) => pcm.read_i32(out, 4096 * *channels),
            Samples::Sym { format, decoder, track_id, sbuf } => loop {
                let packet = match format.next_packet() {
                    Ok(p) => p,
                    Err(SymErr::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                    Err(e) => return Err(format!("ошибка чтения образа: {e}")),
                };
                if packet.track_id() != *track_id {
                    continue;
                }
                let decoded = decoder.decode(&packet).map_err(|e| format!("ошибка декодирования: {e}"))?;
                let spec = *decoded.spec();
                if *channels == 0 {
                    *channels = spec.channels.count();
                }
                if *bits == 0 {
                    *bits = match &decoded {
                        AudioBufferRef::U8(_) | AudioBufferRef::S8(_) => 8,
                        AudioBufferRef::U16(_) | AudioBufferRef::S16(_) => 16,
                        AudioBufferRef::U24(_) | AudioBufferRef::S24(_) => 24,
                        AudioBufferRef::U32(_) | AudioBufferRef::S32(_) => 32,
                        _ => return Err("образ в плавающей точке: не lossless-формат".into()),
                    };
                }
                let need = decoded.capacity() * spec.channels.count();
                let sb = match sbuf {
                    Some(b) if b.capacity() >= need => b,
                    _ => sbuf.insert(SampleBuffer::<i32>::new(decoded.capacity() as u64, spec)),
                };
                sb.copy_interleaved_ref(decoded);
                out.clear();
                out.extend_from_slice(sb.samples());
                return Ok(true);
            },
        }
    }
}

/// Split one image into tracks next to it. Calls `progress(done, total)`.
/// On failure, already written tracks are removed and the image is untouched.
pub fn split(image_path: &Path, img: &Image, mut progress: impl FnMut(usize, usize)) -> Result<Vec<PathBuf>, String> {
    let ext = image_path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !cue::SPLITTABLE_EXTS.contains(&ext.as_str()) {
        return Err(format!("{} не режется", ext.to_uppercase()));
    }
    let sheet = cue::read(&img.cue_path).ok_or("не удалось прочитать .cue")?;
    let mut tracks: Vec<&CueTrack> = sheet.tracks.iter().filter(|t| t.file == img.file_index).collect();
    tracks.sort_by_key(|t| t.start_frames);

    let mut album: HashMap<&'static str, String> = HashMap::new();
    if let Some(v) = &sheet.title { album.insert("ALBUM", v.clone()); }
    if let Some(v) = &sheet.performer { album.insert("ALBUMARTIST", v.clone()); }
    if let Some(v) = &sheet.date { album.insert("DATE", v.clone()); }
    if let Some(v) = &sheet.genre { album.insert("GENRE", v.clone()); }
    let mut cover = None;

    let (mut src, rate, channels, bits) = if ffmpeg::handles(image_path) {
        let p = ffmpeg::probe(image_path)?;
        for (k, tag) in [("ALBUM", "album"), ("ALBUMARTIST", "album_artist"), ("ALBUMARTIST", "album artist"),
            ("ARTIST", "artist"), ("DATE", "date"), ("DATE", "year"), ("GENRE", "genre")]
        {
            if let Some(v) = p.tags.get(tag) {
                album.entry(k).or_insert_with(|| v.clone());
            }
        }
        if p.has_cover {
            cover = ffmpeg::cover(image_path);
        }
        if p.float {
            // FLAC has no float samples: these go to WavPack, still lossless.
            let dir = image_path.parent().ok_or("нет папки")?;
            let starts: Vec<u64> = tracks.iter().map(|t| t.start_frames * p.rate as u64 / 75).collect();
            let mut w = Writer {
                dir,
                tracks,
                album,
                total: sheet.tracks.len(),
                disc: sheet.disc.clone().or_else(|| (sheet.files.len() > 1).then(|| (img.file_index + 1).to_string())),
                channels: p.channels,
                bits: 32,
                rate: p.rate as usize,
                written: Vec::new(),
            };
            if let Err(e) = split_wavpack(image_path, &mut w, &starts, &mut progress) {
                for f in &w.written {
                    let _ = fs::remove_file(f);
                }
                return Err(e);
            }
            save_cover(dir, cover);
            return Ok(w.written);
        }
        let bits = p.bits.ok_or("ffmpeg не сообщил разрядность образа")? as usize;
        let pcm =ffmpeg::Pcm::spawn(image_path, 0.0, ffmpeg::SampleFormat::S32)?;
        (Samples::Ff(pcm), p.rate as usize, p.channels, bits)
    } else {
        let file = File::open(image_path).map_err(|e| e.to_string())?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        hint.with_extension(&ext);
        let mut probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .map_err(|e| format!("не удалось открыть образ: {e}"))?;
        for rev in [probed.format.metadata().current().cloned(), probed.metadata.get().and_then(|m| m.current().cloned())]
            .into_iter()
            .flatten()
        {
            image_tags(&rev, &mut album);
            if cover.is_none() {
                cover = rev.visuals().first().map(|v| (v.media_type.clone(), v.data.to_vec()));
            }
        }
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or("в образе нет аудио")?;
        let params = track.codec_params.clone();
        let track_id = track.id;
        let rate = params.sample_rate.ok_or("неизвестная частота")? as usize;
        // MP4/ALAC may not declare these up front; then they come from the first decoded packet.
        let mut channels = params.channels.map(|c| c.count()).unwrap_or(0);
        let mut bits = params.bits_per_sample.map(|b| b as usize).unwrap_or(0);
        // ALAC in MP4 keeps them in its "magic cookie" (bit depth at byte 5,
        // channels at byte 9); the decoder outputs left-justified 32-bit samples.
        if params.codec == symphonia::core::codecs::CODEC_TYPE_ALAC {
            if let Some(cookie) = params.extra_data.as_deref().filter(|c| c.len() >= 24) {
                if bits == 0 {
                    bits = cookie[5] as usize;
                }
                if channels == 0 {
                    channels = cookie[9] as usize;
                }
            }
        }
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| e.to_string())?;
        (Samples::Sym { format, decoder, track_id, sbuf: None }, rate, channels, bits)
    };

    // Track boundaries in sample frames.
    let starts: Vec<u64> = tracks.iter().map(|t| t.start_frames * rate as u64 / 75).collect();
    let dir = image_path.parent().ok_or("нет папки")?;
    let mut w = Writer {
        dir,
        tracks,
        album,
        total: sheet.tracks.len(),
        disc: sheet.disc.clone().or_else(|| (sheet.files.len() > 1).then(|| (img.file_index + 1).to_string())),
        channels,
        bits,
        rate,
        written: Vec::new(),
    };
    let n = w.tracks.len();

    let result = (|| -> Result<(), String> {
        let mut cur = 0usize; // track being collected
        let mut pos: u64 = 0; // absolute frame position of the next decoded sample
        let mut buf: Vec<i32> = Vec::new();
        let mut chunk: Vec<i32> = Vec::new();
        progress(0, n);
        while src.next(&mut chunk, &mut w.channels, &mut w.bits)? {
            if w.bits > 24 {
                return Err(format!("{}-битный образ: FLAC-кодировщик берёт максимум 24 бита", w.bits));
            }
            let shift = 32 - w.bits as u32;
            let channels = w.channels;
            let mut samples = &chunk[..];
            while !samples.is_empty() {
                let frames = (samples.len() / channels) as u64;
                // Before track 1 (hidden pregap): skip.
                if pos < starts[0] {
                    let k = (starts[0] - pos).min(frames);
                    samples = &samples[k as usize * channels..];
                    pos += k;
                    continue;
                }
                let end = starts.get(cur + 1).copied().unwrap_or(u64::MAX);
                let k = (end - pos).min(frames);
                buf.extend(samples[..k as usize * channels].iter().map(|s| s >> shift));
                samples = &samples[k as usize * channels..];
                pos += k;
                if pos == end {
                    w.write(cur, &buf)?;
                    buf.clear();
                    cur += 1;
                    progress(cur, n);
                }
            }
        }
        if cur < n {
            w.write(cur, &buf)?;
            cur += 1;
            progress(cur, n);
        }
        if cur < n {
            return Err(format!("образ короче разметки: нарезано {cur} из {n}"));
        }
        Ok(())
    })();
    drop(src); // stops ffmpeg if we bailed out early

    if let Err(e) = result {
        for p in &w.written {
            let _ = fs::remove_file(p);
        }
        return Err(e);
    }

    save_cover(dir, cover);
    Ok(w.written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_wav(path: &Path, samples: &[i16], rate: u32) {
        let mut f = File::create(path).unwrap();
        let len = (samples.len() * 2) as u32;
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + len).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        for v in [16u32.to_le_bytes().to_vec(), 1u16.to_le_bytes().to_vec(), 2u16.to_le_bytes().to_vec()] {
            f.write_all(&v).unwrap();
        }
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 4).to_le_bytes()).unwrap();
        f.write_all(&4u16.to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&len.to_le_bytes()).unwrap();
        for s in samples {
            f.write_all(&s.to_le_bytes()).unwrap();
        }
    }

    fn decode_all(path: &Path) -> (Vec<i32>, HashMap<String, String>) {
        let mss = MediaSourceStream::new(Box::new(File::open(path).unwrap()), Default::default());
        let mut p = symphonia::default::get_probe()
            .format(&Hint::new(), mss, &FormatOptions::default(), &MetadataOptions::default())
            .unwrap();
        let mut tags = HashMap::new();
        if let Some(rev) = p.format.metadata().current() {
            for t in rev.tags() {
                tags.insert(t.key.to_uppercase(), t.value.to_string());
            }
        }
        let params = p.format.default_track().unwrap().codec_params.clone();
        let mut dec = symphonia::default::get_codecs().make(&params, &DecoderOptions::default()).unwrap();
        let mut out = Vec::new();
        while let Ok(pkt) = p.format.next_packet() {
            let d = dec.decode(&pkt).unwrap();
            let mut sb = SampleBuffer::<i32>::new(d.capacity() as u64, *d.spec());
            sb.copy_interleaved_ref(d);
            out.extend(sb.samples().iter().map(|s| s >> 16));
        }
        (out, tags)
    }

    #[test]
    fn encodes_rates_above_96k() {
        let dir = std::env::temp_dir().join(format!("riffle-hirate-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut x: u32 = 777;
        // 24-bit stereo noise, about 0.3 s: several frames plus a short last one.
        let samples: Vec<i32> = (0..192_000 * 2 / 3)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x as i32) >> 8
            })
            .collect();
        for rate in [48_000u32, 192_000, 176_400, 384_000] {
            let path = dir.join(format!("{rate}.flac"));
            fs::write(&path, with_tags(&encode_flac(&samples, 2, 24, rate as usize).unwrap(), &[]).unwrap()).unwrap();
            let mss = MediaSourceStream::new(Box::new(File::open(&path).unwrap()), Default::default());
            let mut p = symphonia::default::get_probe()
                .format(&Hint::new(), mss, &FormatOptions::default(), &MetadataOptions::default())
                .unwrap();
            let params = p.format.default_track().unwrap().codec_params.clone();
            assert_eq!(params.sample_rate, Some(rate));
            let mut dec = symphonia::default::get_codecs().make(&params, &DecoderOptions::default()).unwrap();
            let mut out = Vec::new();
            while let Ok(pkt) = p.format.next_packet() {
                let d = dec.decode(&pkt).unwrap();
                assert_eq!(d.spec().rate, rate);
                let mut sb = SampleBuffer::<i32>::new(d.capacity() as u64, *d.spec());
                sb.copy_interleaved_ref(d);
                out.extend(sb.samples().iter().map(|s| s >> 8));
            }
            assert_eq!(out, samples, "{rate}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strips_repeated_numbers() {
        assert_eq!(strip_number("01. Blue Swede - Hooked On A Feeling"), "Blue Swede - Hooked On A Feeling");
        assert_eq!(strip_number("3 - Song"), "Song");
        assert_eq!(strip_number("99 Luftballons"), "99 Luftballons");
        assert_eq!(strip_number("1999"), "1999");
    }

    #[test]
    fn split_is_bit_exact_and_tagged() {
        let dir = std::env::temp_dir().join(format!("riffle-split-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // 3 s of pseudo-random stereo noise (worst case for an encoder).
        let rate = 44_100u32;
        let mut x: u32 = 12345;
        let samples: Vec<i16> = (0..rate as usize * 3 * 2)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 16) as i16
            })
            .collect();
        write_wav(&dir.join("album.wav"), &samples, rate);
        // The sheet names album.flac while the file is album.wav: must resolve by stem.
        fs::write(
            dir.join("album.cue"),
            "PERFORMER \"Кино\"\nTITLE \"Группа крови\"\nFILE \"album.flac\" WAVE\n\
             TRACK 01 AUDIO\nTITLE \"Один\"\nINDEX 01 00:00:00\n\
             TRACK 02 AUDIO\nTITLE \"Два: дубль\"\nINDEX 00 00:01:00\nINDEX 01 00:01:37\n",
        )
        .unwrap();

        let images = cue::images_in(&dir.join("album.cue"));
        assert_eq!(images.len(), 1);
        let (path, img) = &images[0];
        let out = split(path, img, |_, _| {}).unwrap();
        assert_eq!(out.len(), 2);
        assert!(out[1].file_name().unwrap().to_string_lossy().starts_with("02 - Два_ дубль"));

        let cut = (75 + 37) * rate as usize / 75 * 2; // samples (interleaved) in track 1
        let (a, tags) = decode_all(&out[0]);
        let (b, _) = decode_all(&out[1]);
        let orig: Vec<i32> = samples.iter().map(|&s| s as i32).collect();
        assert_eq!(a, orig[..cut]);
        assert_eq!(b, orig[cut..]);
        assert_eq!(tags.get("TITLE").map(String::as_str), Some("Один"));
        assert_eq!(tags.get("ARTIST").map(String::as_str), Some("Кино"));
        assert_eq!(tags.get("ALBUM").map(String::as_str), Some("Группа крови"));
        let _ = fs::remove_dir_all(&dir);
    }
}

