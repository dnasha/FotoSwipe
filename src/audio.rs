//! Music and other audio files: tags and embedded cover art for the card, and a background
//! analysis that turns the whole track into a waveform (for the seek strip) and a spectrum
//! over time (for the visualizer, which then only has to look up the current playback time).
//! Playback itself is libmpv, like video.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use egui::ColorImage;
use rustfft::FftPlanner;
use rustfft::num_complex::Complex;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag, StandardVisualKey};

use crate::decode::{Decoder, Meta};

/// Spectrum bands shown by the visualizer.
pub const BANDS: usize = 28;
/// Spectrum frames per second of audio.
pub const FPS: f32 = 30.0;
/// Columns in the waveform.
pub const WAVE_COLS: usize = 720;
const WINDOW: usize = 1024;

#[derive(Default)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub cover: Option<Vec<u8>>,
}

fn open(path: &Path) -> Option<Box<dyn FormatReader>> {
    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(&crate::media::ext_of(path));
    symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()).ok()
}

/// Title, artist and front cover from the file's tags (ID3, MP4, Vorbis comments, ...).
pub fn read_tags(path: &Path) -> Tags {
    let mut tags = Tags::default();
    let Some(mut format) = open(path) else { return tags };
    let mut md = format.metadata();
    let Some(rev) = md.skip_to_latest() else { return tags };
    let containers = std::iter::once(&rev.media).chain(rev.per_track.iter().map(|t| &t.metadata));
    let mut covers = Vec::new();
    for c in containers {
        for t in &c.tags {
            match &t.std {
                Some(StandardTag::TrackTitle(s)) if tags.title.is_none() => tags.title = Some(s.to_string()),
                Some(StandardTag::Artist(s)) if tags.artist.is_none() => tags.artist = Some(s.to_string()),
                Some(StandardTag::AlbumArtist(s)) if tags.artist.is_none() => tags.artist = Some(s.to_string()),
                _ => {}
            }
        }
        covers.extend(c.visuals.iter());
    }
    let front = covers.iter().find(|v| v.usage == Some(StandardVisualKey::FrontCover)).or(covers.first());
    tags.cover = front.map(|v| v.data.to_vec());
    tags.title = tags.title.filter(|s| !s.trim().is_empty());
    tags.artist = tags.artist.filter(|s| !s.trim().is_empty());
    tags
}

/// The card for an audio file: its cover art, or a generated cover.
pub fn render_card(dec: &Decoder, path: &Path, max: (u32, u32)) -> Result<(ColorImage, Meta), String> {
    let tags = read_tags(path);
    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let detail = match (&tags.artist, &tags.title) {
        (Some(a), Some(t)) => Some(format!("{a} — {t}")),
        (None, Some(t)) => Some(t.clone()),
        _ => None,
    };
    let meta = Meta { detail, ..Default::default() };
    let side = max.0.min(max.1);
    let art = tags.cover.as_deref().and_then(|b| dec.decode_bytes(b, (side, side)).ok());
    // Explorer also knows covers the tags reader misses (e.g. folder.jpg, WMA).
    let art = art.or_else(|| crate::decode::shell_thumbnail(path, side.min(1024), true).ok());
    let img = match art {
        Some(img) => img,
        None => {
            let title = tags.title.clone().unwrap_or_else(|| name.clone());
            crate::docs::generated_cover(dec, &name, &title, tags.artist.as_deref(), max)?
        }
    };
    Ok((img, meta))
}

/// A track's shape: peaks for the waveform and a spectrum per frame for the visualizer.
pub struct Viz {
    /// 0..1 per column, across the whole track.
    pub wave: Vec<f32>,
    /// Band levels 0..255 per frame (`FPS` frames per second).
    pub frames: Vec<[u8; BANDS]>,
}

impl Viz {
    /// Band levels (0..1) at `t` seconds, interpolated between frames.
    pub fn levels_at(&self, t: f64) -> [f32; BANDS] {
        let mut out = [0.0; BANDS];
        if self.frames.is_empty() {
            return out;
        }
        let pos = (t.max(0.0) * FPS as f64) as f32;
        let i = (pos as usize).min(self.frames.len() - 1);
        let j = (i + 1).min(self.frames.len() - 1);
        let f = pos.fract();
        for (b, o) in out.iter_mut().enumerate() {
            *o = (self.frames[i][b] as f32 * (1.0 - f) + self.frames[j][b] as f32 * f) / 255.0;
        }
        out
    }
}

/// Decode the whole track once and summarize it. `None` if no decoder handles it (e.g. Opus, WMA).
pub fn analyze(path: &Path) -> Option<Viz> {
    let mut format = open(path)?;
    let track = format.default_track(TrackType::Audio).or_else(|| format.first_track_known_codec(TrackType::Audio))?;
    let track_id = track.id;
    let params = match &track.codec_params {
        Some(CodecParameters::Audio(p)) => p.clone(),
        _ => return None,
    };
    let mut decoder = symphonia::default::get_codecs().make_audio_decoder(&params, &AudioDecoderOptions::default()).ok()?;

    let fft = FftPlanner::<f32>::new().plan_fft_forward(WINDOW);
    let hann: Vec<f32> = (0..WINDOW).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / WINDOW as f32).cos()).collect();
    let mut buf = vec![Complex::new(0.0f32, 0.0); WINDOW];
    let mut interleaved: Vec<f32> = Vec::new();
    let mut pending: Vec<f32> = Vec::new();
    let mut frames: Vec<[u8; BANDS]> = Vec::new();
    let mut hop_peaks: Vec<f32> = Vec::new();
    let mut edges: Vec<usize> = Vec::new();
    let mut hop = 0usize;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(symphonia::core::errors::Error::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id != track_id {
            continue;
        }
        let Ok(decoded) = decoder.decode(&packet) else { continue };
        let channels = decoded.spec().channels().count().max(1);
        let rate = decoded.spec().rate().max(1) as f32;
        if hop == 0 {
            hop = (rate / FPS).round() as usize;
            // Log-spaced band edges from 40 Hz to 16 kHz (or Nyquist).
            let top = (rate / 2.0).min(16_000.0);
            let bin = |f: f32| ((f / rate * WINDOW as f32) as usize).clamp(1, WINDOW / 2);
            edges = (0..=BANDS).map(|b| bin(40.0 * (top / 40.0).powf(b as f32 / BANDS as f32))).collect();
        }
        decoded.copy_to_vec_interleaved::<f32>(&mut interleaved);
        pending.extend(interleaved.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
        while pending.len() >= WINDOW.max(hop) {
            for (i, c) in buf.iter_mut().enumerate() {
                *c = Complex::new(pending[i] * hann[i], 0.0);
            }
            fft.process(&mut buf);
            let mut frame = [0u8; BANDS];
            for b in 0..BANDS {
                let (lo, hi) = (edges[b], edges[b + 1].max(edges[b] + 1));
                let peak = buf[lo..hi.min(WINDOW / 2)].iter().map(|c| c.norm()).fold(0.0f32, f32::max);
                // Full-scale sine through a Hann window peaks at WINDOW / 4.
                let db = 20.0 * (peak / (WINDOW as f32 / 4.0)).max(1e-6).log10();
                frame[b] = (((db + 60.0) / 60.0).clamp(0.0, 1.0) * 255.0) as u8;
            }
            frames.push(frame);
            hop_peaks.push(pending[..hop].iter().fold(0.0f32, |m, s| m.max(s.abs())));
            pending.drain(..hop);
        }
    }
    if frames.is_empty() {
        return None;
    }
    let max = hop_peaks.iter().copied().fold(1e-6f32, f32::max);
    let n = hop_peaks.len();
    let wave = (0..WAVE_COLS)
        .map(|c| {
            let (a, b) = (c * n / WAVE_COLS, ((c + 1) * n / WAVE_COLS).max(c * n / WAVE_COLS + 1).min(n));
            let p = hop_peaks[a.min(n - 1)..b.max(a.min(n - 1) + 1)].iter().copied().fold(0.0f32, f32::max);
            p / max
        })
        .collect();
    Some(Viz { wave, frames })
}

/// Runs [`analyze`] on a low-priority background thread, one track at a time, newest request first.
pub struct Analyzer {
    tx: Sender<(String, PathBuf)>,
    rx: Receiver<(String, Option<Arc<Viz>>)>,
    pub done: HashMap<String, Option<Arc<Viz>>>,
    pending: Vec<String>,
}

impl Analyzer {
    pub fn new(ctx: egui::Context) -> Analyzer {
        let (tx, jobs) = channel::<(String, PathBuf)>();
        let (out, rx) = channel();
        std::thread::Builder::new()
            .name("audio-analysis".into())
            .spawn(move || {
                unsafe {
                    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                while let Ok(first) = jobs.recv() {
                    // Take the most recent request; older ones get re-sent if still wanted.
                    let mut job = first;
                    while let Ok(j) = jobs.try_recv() {
                        job = j;
                    }
                    let viz = analyze(&job.1).map(Arc::new);
                    if out.send((job.0, viz)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            })
            .expect("audio analysis thread");
        Analyzer { tx, rx, done: HashMap::new(), pending: Vec::new() }
    }

    /// Ask for a track's analysis (no-op if it's done or on its way).
    pub fn want(&mut self, key: &str, path: &Path) {
        if self.done.contains_key(key) || self.pending.iter().any(|k| k == key) {
            return;
        }
        self.pending.push(key.to_string());
        let _ = self.tx.send((key.to_string(), path.to_path_buf()));
    }

    pub fn poll(&mut self) {
        while let Ok((key, viz)) = self.rx.try_recv() {
            self.pending.clear();
            self.done.insert(key, viz);
        }
    }

    pub fn get(&self, key: &str) -> Option<&Arc<Viz>> {
        self.done.get(key).and_then(Option::as_ref)
    }
}
