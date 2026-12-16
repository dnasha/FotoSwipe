//! Background decoding pool. The UI publishes a priority-ordered "wanted" list every frame;
//! workers always take the most urgent job nobody has started yet, so the card on screen is
//! decoded first, then the next few in swipe order, then the undo targets.

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{TextureHandle, TextureOptions};

use crate::decode::{self, Decoder, Meta};
use crate::media::{Kind, SharedItems};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Job {
    /// Screen-sized image (or video poster).
    Card(usize),
    /// Full resolution, for zooming.
    Full(usize),
    /// Small thumbnail for the review grid.
    Thumb(usize),
}

pub struct Loaded {
    pub job: Job,
    pub texture: Option<TextureHandle>,
    pub meta: Meta,
    pub error: Option<String>,
}

struct Shared {
    wanted: Vec<Job>,
    /// Jobs started or finished; the UI releases them when it evicts their result.
    taken: HashSet<Job>,
    max_card: (u32, u32),
    max_full: u32,
    stop: bool,
}

pub struct Loader {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    rx: Receiver<Loaded>,
    last_wanted: Vec<Job>,
}

impl Loader {
    pub fn new(ctx: egui::Context, items: SharedItems, max_card: (u32, u32), max_full: u32) -> Self {
        let shared = Arc::new((
            Mutex::new(Shared { wanted: Vec::new(), taken: HashSet::new(), max_card, max_full, stop: false }),
            Condvar::new(),
        ));
        let (tx, rx) = unbounded();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).saturating_sub(1).clamp(2, 6);
        for n in 0..workers {
            let (shared, tx, ctx, items) = (shared.clone(), tx.clone(), ctx.clone(), items.clone());
            std::thread::Builder::new()
                .name(format!("decode-{n}"))
                .spawn(move || worker(shared, tx, ctx, items))
                .expect("spawn decoder");
        }
        Loader { shared, rx, last_wanted: Vec::new() }
    }

    pub fn set_wanted(&mut self, wanted: Vec<Job>) {
        if wanted == self.last_wanted {
            return;
        }
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap().wanted = wanted.clone();
        cv.notify_all();
        self.last_wanted = wanted;
    }

    /// Forget a job so it can be decoded again later (called when its texture is evicted).
    pub fn release(&self, job: Job) {
        self.shared.0.lock().unwrap().taken.remove(&job);
    }

    pub fn release_all(&self) {
        self.shared.0.lock().unwrap().taken.clear();
        self.shared.1.notify_all();
    }

    pub fn poll(&self) -> impl Iterator<Item = Loaded> + '_ {
        self.rx.try_iter()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap().stop = true;
        cv.notify_all();
    }
}

fn worker(shared: Arc<(Mutex<Shared>, Condvar)>, tx: Sender<Loaded>, ctx: egui::Context, items: SharedItems) {
    decode::com_init();
    let decoder = match Decoder::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("WIC unavailable: {e}");
            return;
        }
    };
    let (lock, cv) = &*shared;
    loop {
        let (job, max_card, max_full) = {
            let mut s = lock.lock().unwrap();
            loop {
                if s.stop {
                    return;
                }
                if let Some(&job) = s.wanted.iter().find(|j| !s.taken.contains(j)) {
                    s.taken.insert(job);
                    break (job, s.max_card, s.max_full);
                }
                s = cv.wait(s).unwrap();
            }
        };

        let (idx, label) = match job {
            Job::Card(i) => (i, "card"),
            Job::Full(i) => (i, "full"),
            Job::Thumb(i) => (i, "thumb"),
        };
        let items_now = items.read().unwrap().clone();
        let Some(item) = items_now.get(idx) else { continue };
        let result = match job {
            Job::Card(_) => render(&decoder, item, max_card),
            Job::Full(_) if item.kind.is_document() => {
                render(&decoder, item, (crate::docs::DOC_FULL_SIDE, crate::docs::DOC_FULL_SIDE))
            }
            Job::Full(_) => decoder.decode_still(&item.path, item.kind, (max_full, max_full)).map(|d| (d.image, d.meta)),
            Job::Thumb(_) => {
                // Disk cache first (written by the index or an earlier visit), then Explorer's cache, then decode.
                let cached = crate::index::thumb_path(item);
                decoder
                    .decode_plain(&cached, (256, 256))
                    .or_else(|_| {
                        let img = if item.kind.is_photo() || item.kind == Kind::Video {
                            decode::shell_thumbnail(&item.path, 256, true)
                                .or_else(|_| decoder.decode_still(&item.path, item.kind, (256, 256)).map(|d| d.image))?
                        } else {
                            render(&decoder, item, (256, 256))?.0
                        };
                        crate::index::store_thumb(&decoder, item, &img);
                        Ok::<_, String>(img)
                    })
                    .map(|img| (img, Meta::default()))
            }
        };

        let loaded = match result {
            Ok((image, meta)) => Loaded {
                job,
                // Full-resolution images are only shown zoomed in: past 100%, show crisp pixels
                // rather than a blur, as photo editors do.
                texture: Some(ctx.load_texture(
                    format!("{label}-{idx}"),
                    image,
                    if matches!(job, Job::Full(_)) {
                        TextureOptions { magnification: egui::TextureFilter::Nearest, ..TextureOptions::LINEAR }
                    } else {
                        TextureOptions::LINEAR
                    },
                )),
                meta,
                error: None,
            },
            Err(e) => Loaded { job, texture: None, meta: Meta::default(), error: Some(e) },
        };
        if tx.send(loaded).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// The card image for any kind of file, fitted to `max`.
fn render(decoder: &Decoder, item: &crate::media::Item, max: (u32, u32)) -> Result<(egui::ColorImage, Meta), String> {
    use crate::docs;
    let path = &item.path;
    let fallback = |_| docs::render_fallback(decoder, path, max);
    match item.kind {
        Kind::Video => decode::shell_thumbnail(path, max.0.min(1280), true).map(|img| (img, Meta::default())),
        Kind::Audio => crate::audio::render_card(decoder, path, max).or_else(fallback),
        Kind::Text => docs::render_text(decoder, path, max).or_else(fallback),
        Kind::Pdf => docs::render_pdf(decoder, path, max).or_else(fallback),
        Kind::Svg => docs::render_svg(path, max).or_else(fallback),
        Kind::Other => docs::render_fallback(decoder, path, max),
        Kind::Image | Kind::Heif | Kind::Raw => decoder.decode_still(path, item.kind, max).map(|d| (d.image, d.meta)),
    }
}
