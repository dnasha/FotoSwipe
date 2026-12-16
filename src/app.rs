//! The application: home screen, swipe screen, review & commit screens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use egui::emath::Rot2;
use egui::epaint::TextShape;
use egui::{
    Align2, Color32, Context, CornerRadius, Event, FontFamily, FontId, Galley, Id, Key, Mesh, Painter, Pos2,
    Rect, Sense, Shape, Stroke, StrokeKind, TextureHandle, Ui, UiBuilder, Vec2, pos2, vec2,
};

use crate::commit::{self, Outcome, Progress};
use crate::index::{Index, Info, Update};
use crate::loader::{Job, Loaded, Loader};
use crate::media::{self, Item, Kind, SharedItems, human_size};
use crate::mpv::Player;
use crate::session::{self, Action, SaveMsg, Session, Settings};
use crate::theme::{dur, pal};
use crate::watch::Watcher;

type Gl = Option<Arc<eframe::glow::Context>>;


const PRELOAD_AHEAD: usize = 6;
const PRELOAD_BEHIND: usize = 2;
const FLY_SECS: f32 = 0.26;
/// Deepest zoom, as a multiple of the photo's real pixels (16 = 1600%).
const MAX_PIXEL_ZOOM: f32 = 16.0;
/// Deepest zoom on a page or drawing, relative to the card (it re-renders sharper).
const DOC_MAX_ZOOM: f32 = 4.0;
/// Where double-click and Z jump to on a page or drawing.
const DOC_ZOOM_STEP: f32 = 2.0;
/// Fraction of the card width/height a drag must travel to count as a swipe.
const SWIPE_X: f32 = 0.22;
const SWIPE_Y: f32 = 0.20;
const ARRIVE_SECS: f32 = 0.16;
const SNAP_SECS: f32 = 0.32;
const ENTER_SECS: f32 = 0.24;

fn action_color(a: Action) -> Color32 {
    match a {
        Action::Keep => pal().keep,
        Action::Delete => pal().delete,
        Action::Favorite => pal().favorite,
        Action::Skip => pal().skip,
    }
}

fn action_dir(a: Action) -> Vec2 {
    match a {
        Action::Keep => vec2(1.0, 0.0),
        Action::Delete => vec2(-1.0, 0.0),
        Action::Favorite => vec2(0.0, -1.0),
        Action::Skip => vec2(0.0, 1.0),
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn ease_out_back(t: f32) -> f32 {
    let (c1, t) = (1.4f32, t.clamp(0.0, 1.0) - 1.0);
    1.0 + (c1 + 1.0) * t.powi(3) + c1 * t.powi(2)
}

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

fn body(size: f32) -> FontId {
    FontId::proportional(size)
}

fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    c.gamma_multiply(a.clamp(0.0, 1.0))
}

/// Largest rect with `size`'s aspect ratio centered in `area`.
fn fit_rect(area: Rect, size: Vec2) -> Rect {
    let s = (area.width() / size.x.max(1.0)).min(area.height() / size.y.max(1.0));
    Rect::from_center_size(area.center(), size * s)
}

fn quad(painter: &Painter, rect: Rect, rot: f32, tex: Option<egui::TextureId>, color: Color32) {
    let mut mesh = match tex {
        Some(t) => {
            let mut m = Mesh::with_texture(t);
            m.add_rect_with_uv(rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), color);
            m
        }
        None => {
            let mut m = Mesh::default();
            m.add_colored_rect(rect, color);
            m
        }
    };
    if rot != 0.0 {
        mesh.rotate(Rot2::from_angle(rot), rect.center());
    }
    painter.add(Shape::mesh(mesh));
}

struct Toast {
    text: String,
    at: Instant,
}

/// What the UI shows for one item right now.
struct Visual {
    tex: Option<TextureHandle>,
    size: Vec2,
    error: Option<String>,
    live_video: bool,
}

struct Ghost {
    item: usize,
    tex: Option<TextureHandle>,
    rect: Rect,
    from: Vec2,
    dir: Vec2,
    start: Instant,
    action: Action,
}

enum View {
    Swipe,
    /// Side-by-side pick of the keepers in a group of similar photos.
    Compare { group: Vec<usize>, keep: Vec<bool>, best: usize },
    Review { items: Vec<usize>, committing: Option<Receiver<Progress>>, progress: (usize, usize) },
    Done(Outcome),
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum KindFilter {
    #[default]
    All,
    Photos,
    Videos,
    Audio,
    Docs,
    Other,
}

/// What the swipe queue shows. Not saved: a fresh folder always starts unfiltered.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
struct Filter {
    kind: KindFilter,
    min_size: u64,
    year: Option<i32>,
    blurry: bool,
    similar: bool,
}

impl Filter {
    fn active(&self) -> bool {
        *self != Filter::default()
    }

    fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.kind {
            KindFilter::Photos => parts.push("Photos".into()),
            KindFilter::Videos => parts.push("Videos".into()),
            KindFilter::Audio => parts.push("Audio".into()),
            KindFilter::Docs => parts.push("Documents".into()),
            KindFilter::Other => parts.push("Other files".into()),
            KindFilter::All => {}
        }
        if self.min_size > 0 {
            parts.push(format!("> {}", human_size(self.min_size)));
        }
        if let Some(y) = self.year {
            parts.push(y.to_string());
        }
        if self.blurry {
            parts.push("Blurry".into());
        }
        if self.similar {
            parts.push("Similar".into());
        }
        parts.join(", ")
    }
}

/// Year of a local-seconds timestamp.
fn year_of(secs: i64) -> i32 {
    // Civil from days (Howard Hinnant).
    let z = secs.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64) as i32
}

/// A Live Photo's motion clip, playing while the user holds the card or hovers its badge.
#[derive(Clone, Copy, PartialEq)]
struct LivePlay {
    item: usize,
}

struct Swiper {
    session: Session,
    shared_items: SharedItems,
    loader: Loader,
    cache: HashMap<Job, Loaded>,
    gl: Gl,
    player: Option<Player>,
    player_error: Option<String>,
    /// Item whose video (or Live Photo clip) the player is showing.
    video_item: Option<usize>,
    live: Option<LivePlay>,
    live_request: bool,
    /// Second player that pre-loads the next video in the queue, paused on its first frame.
    standby: Option<(usize, Player)>,
    /// Both players were created ahead of time (or creating one failed): stop trying.
    prewarmed: bool,
    /// How visible a button's key label was last frame (the info line fades out under it).
    hint_shown: f32,
    /// Waveforms and spectra of music tracks, computed in the background.
    audio: crate::audio::Analyzer,
    /// Smoothed visualizer bar heights.
    viz: [f32; crate::audio::BANDS],

    index: Index,
    infos: Vec<Info>,
    groups: Vec<Vec<usize>>,
    group_of: HashMap<usize, usize>,
    index_progress: (usize, usize),
    dates_sorted: bool,
    filter: Filter,
    filter_open: bool,
    filter_chip: Rect,
    watcher: Option<Watcher>,
    rescan: Option<Receiver<Vec<Item>>>,

    drag: Vec2,
    drag_samples: std::collections::VecDeque<(f64, Vec2)>,
    snap: Option<(Vec2, Instant)>,
    ghosts: Vec<Ghost>,
    arrive: Option<Instant>,
    enter: Option<(Vec2, Instant)>,
    flash: Option<(Action, Instant)>,
    zoom: f32,
    pan: Vec2,
    z_hold: Option<(f32, Vec2)>,

    view: View,
    card_area: Rect,
    press_start: Option<Instant>,
}

enum Screen {
    Home { recent: Vec<(PathBuf, bool, Option<(usize, usize)>)> },
    Scanning { root: PathBuf, count: Arc<AtomicUsize>, rx: Receiver<Session> },
    Swipe(Box<Swiper>),
}

pub struct FotoSwipe {
    settings: Settings,
    screen: Screen,
    toast: Option<Toast>,
    saver: Sender<SaveMsg>,
    gl: Gl,
    settings_open: bool,
    settings_ui: crate::settings_ui::State,
    stats_open: bool,
    stats_ui: crate::stats_ui::State,
}

impl FotoSwipe {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        setup_style(&cc.egui_ctx);
        let (saver, rx) = crossbeam_channel::unbounded::<SaveMsg>();
        std::thread::Builder::new()
            .name("session-saver".into())
            .spawn(move || {
                for msg in rx {
                    if let Err(e) = msg.write() {
                        eprintln!("session save failed: {e}");
                    }
                }
            })
            .expect("spawn saver");

        let settings = Settings::load();
        let mut app = FotoSwipe {
            screen: home_screen(&settings),
            settings,
            toast: None,
            saver,
            gl: cc.gl.clone(),
            settings_open: false,
            settings_ui: Default::default(),
            stats_open: false,
            stats_ui: Default::default(),
        };
        apply_prefs(&cc.egui_ctx, &app.settings);
        // A moved portable copy re-points the Explorer menu at itself.
        if crate::explorer::is_registered() && !crate::explorer::is_installed() {
            let _ = crate::explorer::install();
        }
        if let Some(path) = initial {
            let dir = if path.is_file() { path.parent().map(Path::to_path_buf).unwrap_or(path) } else { path };
            app.open_folder(dir, app.settings.recursive, &cc.egui_ctx);
        }
        app
    }

    fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast { text: text.into(), at: Instant::now() });
    }

    fn open_folder(&mut self, root: PathBuf, recursive: bool, ctx: &Context) {
        let sort = self.settings.sort;
        let count = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, r, ctx2) = (count.clone(), root.clone(), ctx.clone());
        std::thread::spawn(move || {
            let items = media::scan(&r, recursive, |n| {
                c.store(n, Ordering::Relaxed);
                ctx2.request_repaint();
            });
            let mut items = items;
            items.sort_by(|a, b| media::compare(sort, a, b, None, None));
            let _ = tx.send(Session::new(r, recursive, items));
            ctx2.request_repaint();
        });
        self.screen = Screen::Scanning { root, count, rx };
    }

    fn start_swiping(&mut self, session: Session, ctx: &Context) {
        if session.items.is_empty() {
            let name = session.root.display().to_string();
            self.screen = home_screen(&self.settings);
            self.toast(format!("No files found in {name}"));
            return;
        }
        self.settings.push_recent(&session.root, session.recursive);
        crate::stats::record_folder(&session.root);
        self.settings.save();

        let ppp = ctx.pixels_per_point();
        let monitor = ctx.input(|i| i.viewport().monitor_size).unwrap_or(vec2(1920.0, 1080.0)) * ppp;
        let max_card = ((monitor.x as u32).clamp(1280, 3840), (monitor.y as u32).clamp(720, 2400));
        let max_full = ctx.input(|i| i.max_texture_side).min(16384) as u32;
        let shared_items: SharedItems = Arc::new(std::sync::RwLock::new(session.items.clone()));
        let loader = Loader::new(ctx.clone(), shared_items.clone(), max_card, max_full);
        let index = Index::start(ctx.clone(), session.root.clone(), session.recursive, shared_items.clone());
        let watcher = Watcher::start(&session.root, session.recursive, ctx.clone());
        let n = session.items.len();

        let st = session.stats();
        if st.done + st.skip > 0 {
            self.toast(format!("Welcome back: {} of {} already sorted", fmt_num(st.done), fmt_num(st.total)));
        }
        self.screen = Screen::Swipe(Box::new(Swiper {
            session,
            shared_items,
            loader,
            cache: HashMap::new(),
            gl: self.gl.clone(),
            player: None,
            player_error: None,
            video_item: None,
            live: None,
            live_request: false,
            standby: None,
            prewarmed: false,
            hint_shown: 0.0,
            audio: crate::audio::Analyzer::new(ctx.clone()),
            viz: [0.0; crate::audio::BANDS],
            index,
            infos: vec![Info::default(); n],
            groups: Vec::new(),
            group_of: HashMap::new(),
            index_progress: (0, 0),
            dates_sorted: false,
            filter: Filter::default(),
            filter_open: false,
            filter_chip: Rect::NOTHING,
            watcher,
            rescan: None,
            drag: Vec2::ZERO,
            drag_samples: Default::default(),
            snap: None,
            ghosts: Vec::new(),
            arrive: None,
            enter: None,
            flash: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            z_hold: None,
            view: View::Swipe,
            card_area: Rect::NOTHING,
            press_start: None,
        }));
    }

    fn settings_modal(&mut self, ctx: &Context) {
        use crate::settings_ui::Event;
        let folder = match &self.screen {
            Screen::Swipe(s) => s.session.root.file_name().map(|n| n.to_string_lossy().into_owned()),
            _ => None,
        };
        let events = crate::settings_ui::show(ctx, &mut self.settings, folder.as_deref(), &mut self.settings_ui);
        let mut toast = None;
        for ev in &events {
            match ev {
                Event::Close => self.settings_open = false,
                Event::Changed => self.settings.save(),
                Event::Resort => {
                    if let Screen::Swipe(s) = &mut self.screen {
                        let dates = s.dates();
                        s.session.resort(self.settings.sort, &dates);
                        s.arrive = Some(Instant::now());
                    }
                }
                Event::Explorer(on) => {
                    if *on {
                        match crate::explorer::install() {
                            Ok(()) => toast = Some("Added to Explorer's right-click menu".to_string()),
                            Err(e) => toast = Some(format!("Couldn't add to Explorer: {e}")),
                        }
                    } else {
                        crate::explorer::uninstall();
                        toast = Some("Removed from Explorer's right-click menu".to_string());
                    }
                }
                Event::LoopChanged | Event::MutedChanged => {
                    if let Screen::Swipe(s) = &mut self.screen {
                        if let Some(p) = &s.player {
                            p.set_loop(self.settings.loop_video);
                            p.set_muted(self.settings.muted);
                        }
                    }
                }
                Event::OpenStats => {
                    self.settings_open = false;
                    self.open_stats(ctx);
                }
                Event::ClearData => {
                    self.clear_app_data(ctx);
                    return;
                }
                Event::ResetFolder => {
                    if let Screen::Swipe(s) = &mut self.screen {
                        s.session.reset();
                        s.ghosts.clear();
                        s.arrive = Some(Instant::now());
                        toast = Some("Progress cleared for this folder".to_string());
                    }
                }
            }
        }
        if let Some(t) = toast {
            self.toast(t);
        }
        apply_prefs(ctx, &self.settings);
    }

    fn open_stats(&mut self, ctx: &Context) {
        self.stats_ui.open(ctx);
        self.stats_open = true;
    }

    /// "Clear app data": close the open folder without saving it, forget everything in memory,
    /// and have the save thread delete the files once it has finished what's queued.
    fn clear_app_data(&mut self, ctx: &Context) {
        self.screen = Screen::Home { recent: Vec::new() };
        crate::stats::reset();
        let _ = self.saver.send(SaveMsg::Wipe);
        self.settings = Settings::default();
        self.settings_open = false;
        self.settings_ui = Default::default();
        self.screen = home_screen(&self.settings);
        apply_prefs(ctx, &self.settings);
        self.toast("App data cleared");
    }

    fn save_now(&mut self) {
        if let Screen::Swipe(s) = &mut self.screen {
            if let Err(e) = s.session.snapshot().write() {
                eprintln!("session save failed: {e}");
            }
        }
    }
}

fn home_screen(settings: &Settings) -> Screen {
    let recent = settings
        .recent
        .iter()
        .map(|(p, r)| {
            let pb = PathBuf::from(p);
            let prog = session::peek_progress(&pb, *r);
            (pb, *r, prog)
        })
        .collect();
    Screen::Home { recent }
}

fn setup_style(ctx: &Context) {
    let mut fonts = egui::FontDefinitions::default();
    let font_dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| "C:\\Windows".into()).join("Fonts");
    let mut load = |key: &str, file: &str| -> bool {
        match std::fs::read(font_dir.join(file)) {
            Ok(bytes) => {
                fonts.font_data.insert(key.into(), Arc::new(egui::FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    let has_ui = load("segoe", "segoeui.ttf");
    let has_bold = load("segoe-bold", "seguisb.ttf");
    let has_sym = load("segoe-sym", "seguisym.ttf");

    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    if has_ui {
        prop.insert(0, "segoe".into());
    }
    if has_sym {
        prop.push("segoe-sym".into());
    }
    let mut bold_family: Vec<String> = Vec::new();
    if has_bold {
        bold_family.push("segoe-bold".into());
    }
    bold_family.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts.families.insert(FontFamily::Name("bold".into()), bold_family);
    ctx.set_fonts(fonts);

    apply_visuals(ctx);
}

/// Push the current palette into egui's own widget styling.
fn apply_visuals(ctx: &Context) {
    let p = pal();
    let theme = if p.light { egui::Theme::Light } else { egui::Theme::Dark };
    ctx.set_theme(theme);
    let mut visuals = if p.light { egui::Visuals::light() } else { egui::Visuals::dark() };
    visuals.panel_fill = p.bg;
    visuals.window_fill = pal().surface;
    visuals.override_text_color = Some(pal().text);
    ctx.set_visuals_of(theme, visuals);
}

/// Apply settings that painting code reads globally (theme, motion, swipe distance).
fn apply_prefs(ctx: &Context, settings: &Settings) {
    use crate::theme::Mode;
    let mode = match settings.theme {
        session::ThemePref::Dark => Mode::Dark,
        session::ThemePref::Grey => Mode::Grey,
        session::ThemePref::Light => Mode::Light,
        session::ThemePref::System if ctx.system_theme() == Some(egui::Theme::Light) => Mode::Light,
        session::ThemePref::System => Mode::Dark,
    };
    let light = mode == Mode::Light;
    if crate::theme::set_mode(mode) || ctx.theme() != if light { egui::Theme::Light } else { egui::Theme::Dark } {
        apply_visuals(ctx);
    }
    crate::theme::set_anim_scale(settings.motion.scale());
    crate::theme::set_swipe_factor(settings.swipe_distance.factor());
}

impl eframe::App for FotoSwipe {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let _trace = trace::Frame::begin();
        let ctx = ui.ctx().clone();
        apply_prefs(&ctx, &self.settings);
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, pal().bg);
        let modal_open = self.settings_open || self.stats_open;
        let mut open_settings = false;
        let mut open_stats = false;

        let screen = std::mem::replace(&mut self.screen, Screen::Home { recent: Vec::new() });
        self.screen = match screen {
            Screen::Home { recent } => {
                let mut recent = recent;
                match home_ui(ui, &mut self.settings, &mut recent, &mut open_settings, &mut open_stats) {
                    Some((root, recursive)) => {
                        self.settings.recursive = recursive;
                        self.settings.save();
                        self.screen = Screen::Home { recent };
                        self.open_folder(root, recursive, &ctx);
                        std::mem::replace(&mut self.screen, Screen::Home { recent: Vec::new() })
                    }
                    None => {
                        // Folder dropped onto the window.
                        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
                        if let Some(p) = dropped {
                            let dir = if p.is_file() { p.parent().map(Path::to_path_buf).unwrap_or(p) } else { p };
                            self.screen = Screen::Home { recent };
                            self.open_folder(dir, self.settings.recursive, &ctx);
                            std::mem::replace(&mut self.screen, Screen::Home { recent: Vec::new() })
                        } else {
                            Screen::Home { recent }
                        }
                    }
                }
            }
            Screen::Scanning { root, count, rx } => match rx.try_recv() {
                Ok(session) => {
                    self.start_swiping(session, &ctx);
                    std::mem::replace(&mut self.screen, Screen::Home { recent: Vec::new() })
                }
                Err(_) => {
                    let p = ui.painter();
                    let c = full.center();
                    let t = ctx.input(|i| i.time) as f32;
                    for k in 0..3 {
                        let phase = (t * 4.0 - k as f32 * 0.6).sin() * 0.5 + 0.5;
                        p.circle_filled(c + vec2((k as f32 - 1.0) * 18.0, -30.0), 5.0, with_alpha(pal().accent, 0.3 + phase * 0.7));
                    }
                    p.text(c + vec2(0.0, 6.0), Align2::CENTER_CENTER, "Scanning", bold(20.0), pal().text);
                    p.text(
                        c + vec2(0.0, 34.0),
                        Align2::CENTER_CENTER,
                        format!("{}  ·  {} files", root.display(), fmt_num(count.load(Ordering::Relaxed))),
                        body(14.0),
                        pal().dim,
                    );
                    ctx.request_repaint_after(Duration::from_millis(16));
                    Screen::Scanning { root, count, rx }
                }
            },
            Screen::Swipe(mut s) => {
                let mut toast = None;
                let go_home = s.ui(ui, &mut self.settings, &mut toast, modal_open, &mut open_settings);
                if let Some(t) = toast {
                    self.toast(t);
                }
                // Each decision is appended to the journal right away (a few bytes), not a full rewrite.
                if let Some(msg) = s.session.take_journal() {
                    let _ = self.saver.send(msg);
                }
                if go_home {
                    let _ = self.saver.send(s.session.snapshot());
                    crate::stats::save();
                    home_screen(&self.settings)
                } else {
                    Screen::Swipe(s)
                }
            }
        };

        if open_settings {
            self.settings_open = true;
        }
        if self.settings_open {
            self.settings_modal(&ctx);
        }
        if open_stats {
            self.open_stats(&ctx);
        }
        if self.stats_open && crate::stats_ui::show(&ctx, &mut self.stats_ui) {
            self.stats_open = false;
        }

        // Toast
        if let Some(t) = &self.toast {
            let age = t.at.elapsed().as_secs_f32();
            const LIFE: f32 = 2.6;
            if age > LIFE {
                self.toast = None;
            } else {
                let a = (age / 0.15).min(1.0) * ((LIFE - age) / 0.4).min(1.0);
                let p = ui.painter();
                let g = p.layout_no_wrap(t.text.clone(), body(14.0), with_alpha(pal().text, a));
                let rect = Rect::from_center_size(pos2(full.center().x, full.top() + 70.0 - 6.0 * (1.0 - a)), g.size() + vec2(28.0, 14.0));
                p.rect_filled(rect, 18.0, with_alpha(pal().surface_hi, a * 0.96));
                p.galley(rect.center() - g.size() / 2.0, g, pal().text);
                ctx.request_repaint();
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Screen::Swipe(s) = &mut self.screen {
            // Release GL resources while the context is still alive.
            s.player = None;
            s.standby = None;
        }
        self.save_now();
        self.settings.save();
        crate::stats::save();
    }
}

// ---------------------------------------------------------------------------
// Home
// ---------------------------------------------------------------------------

fn home_ui(
    ui: &mut Ui,
    settings: &mut Settings,
    recent: &mut Vec<(PathBuf, bool, Option<(usize, usize)>)>,
    open_settings: &mut bool,
    open_stats: &mut bool,
) -> Option<(PathBuf, bool)> {
    let full = ui.max_rect();
    let p = ui.painter().clone();
    if gear_button(ui, &p, pos2(full.right() - 32.0, full.top() + 26.0), "home-gear") {
        *open_settings = true;
    }
    if stats_button(ui, &p, pos2(full.right() - 70.0, full.top() + 26.0)) {
        *open_stats = true;
    }
    let w = 560.0f32.min(full.width() - 48.0);
    let cx = full.center().x;
    let mut y = full.top() + (full.height() * 0.14).max(40.0);

    p.text(pos2(cx, y), Align2::CENTER_TOP, "FotoSwipe", bold(46.0), pal().text);
    y += 64.0;
    p.text(pos2(cx, y), Align2::CENTER_TOP, "Swipe through photos and videos. Keep the best, recycle the rest.", body(15.0), pal().dim);
    y += 46.0;

    let hovering_files = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let zone = Rect::from_min_size(pos2(cx - w / 2.0, y), vec2(w, 150.0));
    let resp = ui.interact(zone, Id::unique("pick"), Sense::CLICK);
    let hot = resp.hovered() || hovering_files;
    p.rect_filled(zone, 16.0, if hot { pal().surface_hi } else { pal().surface });
    p.rect_stroke(zone, 16.0, Stroke::new(1.5, if hot { pal().accent } else { pal().faint }), StrokeKind::Inside);
    p.text(zone.center() - vec2(0.0, 14.0), Align2::CENTER_CENTER, if hovering_files { "Drop to open" } else { "Choose a folder" }, bold(22.0), pal().text);
    p.text(zone.center() + vec2(0.0, 18.0), Align2::CENTER_CENTER, "or drag one onto this window", body(14.0), pal().dim);
    let mut chosen = None;
    if resp.clicked() {
        if let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder to sort").pick_folder() {
            chosen = Some((dir, settings.recursive));
        }
    }
    y += 166.0;

    // Subfolder toggle
    let toggle = Rect::from_min_size(pos2(cx - w / 2.0, y), vec2(w, 26.0));
    let tr = ui.interact(toggle, Id::unique("recursive"), Sense::CLICK);
    if tr.clicked() {
        settings.recursive = !settings.recursive;
        settings.save();
    }
    let sw = Rect::from_min_size(pos2(toggle.left(), toggle.center().y - 10.0), vec2(36.0, 20.0));
    p.rect_filled(sw, 10.0, if settings.recursive { pal().accent } else { pal().surface_hi });
    let knob_x = if settings.recursive { sw.right() - 10.0 } else { sw.left() + 10.0 };
    p.circle_filled(pos2(knob_x, sw.center().y), 7.0, pal().text);
    p.text(pos2(sw.right() + 10.0, sw.center().y), Align2::LEFT_CENTER, "Include subfolders", body(14.0), if tr.hovered() { pal().text } else { pal().dim });
    y += 50.0;

    if !recent.is_empty() {
        p.text(pos2(cx - w / 2.0, y), Align2::LEFT_TOP, "RECENT", bold(12.0), pal().faint);
        y += 24.0;
        let mut reset: Option<usize> = None;
        for (i, (path, rec, prog)) in recent.iter().enumerate() {
            if y > full.bottom() - 80.0 {
                break;
            }
            let row = Rect::from_min_size(pos2(cx - w / 2.0, y), vec2(w, 40.0));
            let r = ui.interact(row, Id::unique(("recent", i)), Sense::CLICK);
            if r.hovered() {
                p.rect_filled(row, 10.0, pal().surface);
            }
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
            p.text(pos2(row.left() + 12.0, row.center().y - 8.0), Align2::LEFT_CENTER, &name, body(15.0), pal().text);
            let mut sub = path.display().to_string();
            if *rec {
                sub.push_str("  ·  with subfolders");
            }
            p.text(pos2(row.left() + 12.0, row.center().y + 9.0), Align2::LEFT_CENTER, sub, body(11.5), pal().faint);
            let mut reset_hit = false;
            if let Some((done, total)) = prog {
                let hovering_row = ui.rect_contains_pointer(row);
                if hovering_row && *done > 0 {
                    // "Start over" replaces the progress label while hovering.
                    let g = p.layout_no_wrap("Start over".into(), body(12.5), pal().dim);
                    let link = Rect::from_min_size(pos2(row.right() - 12.0 - g.size().x, row.center().y - g.size().y / 2.0), g.size());
                    let lr = ui.interact(link.expand(4.0), Id::unique(("reset", i)), Sense::CLICK);
                    p.galley(link.min, g, if lr.hovered() { pal().delete } else { pal().dim });
                    if lr.clicked() {
                        reset = Some(i);
                        reset_hit = true;
                    }
                } else {
                    let label = if done >= total { "done".to_string() } else { format!("{} / {}", fmt_num(*done), fmt_num(*total)) };
                    p.text(pos2(row.right() - 12.0, row.center().y), Align2::RIGHT_CENTER, label, body(13.0), pal().dim);
                }
            }
            if r.clicked() && !reset_hit {
                chosen = Some((path.clone(), *rec));
            }
            y += 42.0;
        }
        if let Some(i) = reset {
            let (path, rec, prog) = &mut recent[i];
            session::delete_session(path, *rec);
            *prog = None;
        }
    }

    p.text(
        pos2(cx, full.bottom() - 28.0),
        Align2::CENTER_CENTER,
        "→ keep    ← delete    ↑ favorite    ↓ later    Ctrl+Z undo    G compare similar    Z zoom    F fullscreen",
        body(12.5),
        pal().faint,
    );
    chosen
}

// ---------------------------------------------------------------------------
// Swipe
// ---------------------------------------------------------------------------

impl Swiper {
    fn ui(&mut self, ui: &mut Ui, settings: &mut Settings, toast: &mut Option<String>, modal_open: bool, open_settings: &mut bool) -> bool {
        let ctx = ui.ctx().clone();
        let full = ui.max_rect();
        self.poll_loader();
        self.poll_index(settings);
        self.poll_watch(&ctx, settings, toast);
        self.poll_audio();

        if matches!(self.view, View::Compare { .. }) {
            self.stop_video();
            self.compare_ui(ui, &ctx, toast);
            return false;
        }
        if !matches!(self.view, View::Swipe) {
            let wanted = self.card_jobs();
            return self.review_ui(ui, &ctx, wanted, toast, settings.favorites);
        }

        let top = Rect::from_min_size(full.min, vec2(full.width(), 48.0));
        self.card_area = Rect::from_min_max(pos2(full.left() + 28.0, top.bottom() + 8.0), pos2(full.right() - 28.0, full.bottom() - 132.0));
        if self.card_area.width() < 50.0 || self.card_area.height() < 50.0 {
            return false;
        }

        let mut go_home = false;
        match self.top_bar(ui, top, settings) {
            TopAction::Home => go_home = true,
            TopAction::Review => self.open_review(),
            TopAction::Settings => *open_settings = true,
            TopAction::Filter => self.filter_open = !self.filter_open,
            TopAction::None => {}
        }
        if !modal_open && !self.filter_open && self.handle_keys(&ctx, settings, toast) {
            go_home = true;
        }

        // Preload window (plus full-res when zoomed in).
        let mut wanted = self.card_jobs();
        if self.zoom > 1.05 {
            // Only photos and documents have a sharper version to fetch; videos and fallback
            // previews zoom the pixels they already show.
            if let Some(cur) = self.session.current().filter(|&c| self.session.items[c].kind.is_photo() || self.session.items[c].kind.is_document()) {
                wanted.insert(1, Job::Full(cur));
            }
        }
        self.apply_wanted(wanted);
        // Before painting cards: on the GPU path this queues the frame render the cards then draw.
        let painter = ui.painter().clone();
        let t0 = Instant::now();
        self.sync_player(&ctx, &painter, settings);
        trace::note("sync_player", t0);

        if !modal_open {
            self.card_interaction(ui, &ctx, settings);
        }
        self.paint_cards(ui, settings);
        self.bottom(ui, full, settings, toast);
        if self.filter_open && !modal_open {
            self.filter_popup(ui, &ctx, toast);
        }

        let now = Instant::now();
        let animating = self.drag != Vec2::ZERO
            || self.snap.is_some()
            || !self.ghosts.is_empty()
            || self.arrive.is_some_and(|t| now.duration_since(t).as_secs_f32() < dur(ARRIVE_SECS))
            || self.enter.is_some()
            || self.flash.is_some_and(|(_, t)| now.duration_since(t).as_secs_f32() < 0.5);
        if animating {
            ctx.request_repaint();
        } else {
            self.prewarm_players(&ctx, settings);
        }
        go_home
    }

    /// Ask for the waveform/spectrum of the current and next music track.
    fn poll_audio(&mut self) {
        self.audio.poll();
        let wanted: Vec<usize> =
            self.session.upcoming().take(6).filter(|&i| self.session.items[i].kind == Kind::Audio).take(2).collect();
        // The analysis thread takes the newest request first, so the current track goes last.
        for &i in wanted.iter().rev() {
            let it = &self.session.items[i];
            self.audio.want(&it.rel, &it.path);
        }
    }

    /// Spectrum bars over the bottom of a music card, following playback.
    fn paint_visualizer(&mut self, p: &Painter, card: Rect, i: usize) {
        use crate::audio::BANDS;
        let Some(viz) = self.audio.get(&self.session.items[i].rel).cloned() else { return };
        let (t, playing) = self
            .player
            .as_ref()
            .filter(|_| Some(i) == self.video_item)
            .map_or((0.0, false), |pl| (pl.status.position, !pl.status.paused && pl.status.loaded));
        let target = viz.levels_at(t);
        for (v, tgt) in self.viz.iter_mut().zip(target) {
            // Fast attack, slow release: the classic meter feel.
            *v += (tgt - *v) * if tgt > *v { 0.55 } else { 0.14 };
        }
        // Darken the bottom of the cover so the bars read on any artwork.
        let band = Rect::from_min_max(pos2(card.left(), card.bottom() - card.height() * 0.42), card.max);
        let mut mesh = egui::Mesh::default();
        let (clear, dark) = (Color32::TRANSPARENT, Color32::from_black_alpha(170));
        for (pos, c) in [(band.left_top(), clear), (band.right_top(), clear), (band.right_bottom(), dark), (band.left_bottom(), dark)] {
            mesh.colored_vertex(pos, c);
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        p.add(mesh);
        let inner = band.shrink2(vec2(card.width() * 0.07, card.height() * 0.05));
        let slot = inner.width() / BANDS as f32;
        let bar_w = slot * 0.62;
        for (b, v) in self.viz.iter().enumerate() {
            let h = (v.powf(1.6) * inner.height()).max(3.0);
            let x = inner.left() + slot * b as f32 + (slot - bar_w) / 2.0;
            let r = Rect::from_min_max(pos2(x, inner.bottom() - h), pos2(x + bar_w, inner.bottom()));
            p.rect_filled(r, bar_w / 2.0, Color32::from_white_alpha(if playing { 225 } else { 140 }));
        }
        if playing || self.viz.iter().zip(target).any(|(v, t)| (v - t).abs() > 0.01) {
            p.ctx().request_repaint();
        }
    }

    /// Creating a player costs ~100-150 ms on the UI thread (mpv's GL renderer needs the GL
    /// context, so it can't move to a worker). Do it in a quiet moment, one per frame, so the
    /// first fast swipe onto a video doesn't stutter.
    fn prewarm_players(&mut self, ctx: &Context, settings: &Settings) {
        if self.prewarmed || self.player_error.is_some() {
            return;
        }
        if (self.player.is_some() && self.standby.is_some()) || !self.session.items.iter().any(|i| i.kind.is_playable()) {
            self.prewarmed = true;
            return;
        }
        let t0 = Instant::now();
        if self.player.is_none() {
            self.ensure_player(ctx, settings);
        } else {
            match Player::new(ctx, true, self.gl.clone()) {
                Ok(p) => self.standby = Some((usize::MAX, p)),
                Err(_) => self.prewarmed = true,
            }
        }
        trace::note("prewarm", t0);
        ctx.request_repaint();
    }

    fn card_jobs(&self) -> Vec<Job> {
        self.session.wanted(PRELOAD_AHEAD, PRELOAD_BEHIND).into_iter().map(Job::Card).collect()
    }

    fn apply_wanted(&mut self, wanted: Vec<Job>) {
        let keep_thumbs = matches!(self.view, View::Review { .. });
        let thumbs = self.cache.keys().filter(|j| matches!(j, Job::Thumb(_))).count();
        let evict: Vec<Job> = self
            .cache
            .keys()
            .filter(|j| !wanted.contains(j) && !(keep_thumbs && matches!(j, Job::Thumb(_)) && thumbs < 400))
            .copied()
            .collect();
        for j in evict {
            self.cache.remove(&j);
            self.loader.release(j);
        }
        self.loader.set_wanted(wanted);
    }

    fn poll_loader(&mut self) {
        let wanted_now: Vec<Loaded> = self.loader.poll().collect();
        for l in wanted_now {
            self.cache.insert(l.job, l);
        }
    }

    fn visual(&self, i: usize, allow_full: bool) -> Visual {
        if Some(i) == self.video_item {
            if let Some(t) = self.player.as_ref().and_then(|p| p.texture()) {
                // A Live Photo's clip plays inside the photo's own frame, so the card never jumps.
                let size = match (self.live, self.cache.get(&Job::Card(i))) {
                    (Some(_), Some(Loaded { texture: Some(still), .. })) => still.resolution_vec2(),
                    _ => t.resolution_vec2(),
                };
                return Visual { tex: Some(t.clone()), size, error: None, live_video: true };
            }
        }
        if let Some((si, p)) = &self.standby {
            if *si == i {
                if let Some(t) = p.texture() {
                    return Visual { tex: Some(t.clone()), size: t.resolution_vec2(), error: None, live_video: false };
                }
            }
        }
        if allow_full {
            if let Some(Loaded { texture: Some(t), .. }) = self.cache.get(&Job::Full(i)) {
                return Visual { tex: Some(t.clone()), size: t.resolution_vec2(), error: None, live_video: false };
            }
        }
        match self.cache.get(&Job::Card(i)) {
            Some(Loaded { texture: Some(t), .. }) => Visual { tex: Some(t.clone()), size: t.resolution_vec2(), error: None, live_video: false },
            Some(l) => Visual { tex: None, size: vec2(4.0, 3.0), error: l.error.clone(), live_video: false },
            None => Visual { tex: None, size: vec2(3.0, 2.0), error: None, live_video: false },
        }
    }

    // ---- decisions ----------------------------------------------------------

    fn decide(&mut self, action: Action, from_drag: bool) {
        let Some(cur) = self.session.current() else { return };
        let vis = self.visual(cur, false);
        let rect = fit_rect(self.card_area, vis.size);
        let now = Instant::now();
        self.ghosts.push(Ghost {
            item: cur,
            tex: vis.tex,
            rect,
            from: if from_drag { self.drag } else { Vec2::ZERO },
            dir: action_dir(action),
            start: now,
            action,
        });
        crate::stats::record_decide(self.session.items[cur].kind, action);
        self.session.decide(action);
        self.drag = Vec2::ZERO;
        self.snap = None;
        self.enter = None;
        self.arrive = Some(now);
        self.flash = Some((action, now));
        self.reset_zoom();
    }

    fn undo(&mut self, toast: &mut Option<String>) {
        for (i, a) in self.session.last_batch() {
            crate::stats::record_undo(self.session.items[i].kind, a);
        }
        if let Some((restored, action)) = self.session.undo() {
            let item = restored[0];
            self.ghosts.retain(|g| !restored.contains(&g.item));
            let dist = self.card_area.width().max(self.card_area.height()) * 0.9;
            self.enter = Some((action_dir(action) * dist, Instant::now()));
            self.drag = Vec2::ZERO;
            self.snap = None;
            self.reset_zoom();
            *toast = Some(if restored.len() > 1 {
                format!("Undo: {} similar photos", restored.len())
            } else {
                format!("Undo: {}", self.session.items[item].name())
            });
        }
    }

    fn reset_zoom(&mut self) {
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.z_hold = None;
    }

    fn open_review(&mut self) {
        let items = self.session.items_with(Action::Delete);
        self.view = View::Review { items, committing: None, progress: (0, 0) };
    }

    // ---- input ----------------------------------------------------------------

    fn handle_keys(&mut self, ctx: &Context, settings: &mut Settings, toast: &mut Option<String>) -> bool {
        let events = ctx.input(|i| i.events.clone());
        let mut go_home = false;
        for ev in events {
            let Event::Key { key, pressed: true, repeat, modifiers, .. } = ev else { continue };
            let video = self.video_item.is_some() && self.live.is_none();
            match key {
                Key::ArrowRight if modifiers.shift && video => {
                    if let Some(p) = &mut self.player {
                        let fast = p.toggle_speed();
                        *toast = Some(if fast { "Playback 2×".into() } else { "Playback 1×".into() });
                    }
                }
                Key::ArrowRight | Key::D if !repeat && !modifiers.ctrl => self.decide(Action::Keep, false),
                Key::ArrowLeft | Key::A if !repeat && !modifiers.ctrl => self.decide(Action::Delete, false),
                Key::ArrowUp | Key::W if !repeat && !modifiers.ctrl => self.decide(Action::Favorite, false),
                Key::ArrowDown | Key::S if !repeat && !modifiers.ctrl => self.decide(Action::Skip, false),
                Key::Z if modifiers.ctrl => self.undo(toast),
                Key::Backspace => self.undo(toast),
                Key::Space if !repeat => {
                    if let Some(p) = self.player.as_ref().filter(|_| video) {
                        p.toggle_pause();
                    }
                }
                Key::M if !repeat => {
                    settings.muted = !settings.muted;
                    settings.save();
                    if let Some(p) = &self.player {
                        p.set_muted(settings.muted);
                    }
                    *toast = Some(if settings.muted { "Muted".into() } else { "Sound on".into() });
                }
                Key::Comma if video => {
                    if let Some(p) = &self.player {
                        p.seek_relative(-5.0);
                    }
                }
                Key::Period if video => {
                    if let Some(p) = &self.player {
                        p.seek_relative(5.0);
                    }
                }
                Key::I if !repeat => {
                    settings.show_info = !settings.show_info;
                    settings.save();
                }
                Key::F | Key::F11 if !repeat => {
                    let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
                }
                Key::Escape if self.filter_open => self.filter_open = false,
                Key::Escape => {
                    let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                    if self.zoom > 1.01 {
                        self.reset_zoom();
                    } else if fs {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    }
                }
                Key::Enter if !repeat => self.open_review(),
                Key::G if !repeat => {
                    if !self.open_compare() {
                        *toast = Some("No similar photos for this one".into());
                    }
                }
                Key::H if modifiers.ctrl => go_home = true,
                _ => {}
            }
        }
        go_home
    }

    fn card_interaction(&mut self, ui: &mut Ui, ctx: &Context, settings: &Settings) {
        let Some(cur) = self.session.current() else {
            self.live_request = false;
            return;
        };
        let area = self.card_area;
        let resp = ui.interact(area, Id::unique("card"), Sense::CLICK | Sense::DRAG);
        let kind = self.session.items[cur].kind;
        let is_video = kind.is_playable();
        let doc = kind.is_document();
        let vis = self.visual(cur, false);
        let fit = fit_rect(area, vis.size);
        let ppp = ctx.pixels_per_point();
        let native_w = self.native_width(cur, &vis);

        // Zoom: wheel / pinch, anchored at the pointer. Hold Z for 100%. Music is left out: its
        // card is a cover with the visualizer over it, and the wheel has nothing to find there.
        if kind != Kind::Audio && (native_w > 0.0 || doc) {
            // Photos: up to 1600% of real pixels, like photo editors. Pages and drawings have no
            // real pixel size: they re-render sharper when zoomed, up to a few times the card.
            let hundred = if doc { DOC_ZOOM_STEP } else { (native_w / (fit.width() * ppp)).max(1.0) };
            let max_zoom = if doc { DOC_MAX_ZOOM } else { (native_w / (fit.width() * ppp) * MAX_PIXEL_ZOOM).max(1.0) };
            let pointer = resp.hover_pos();
            let (scroll, pinch) = ctx.input(|i| (i.smooth_scroll_delta().y, i.zoom_delta()));
            let z_down = ctx.input(|i| i.key_down(Key::Z) && !i.modifiers.ctrl);
            let mut target = self.zoom;
            if resp.hovered() && (scroll != 0.0 || pinch != 1.0) {
                target = (self.zoom * pinch * (scroll / 300.0).exp()).clamp(1.0, max_zoom);
            }
            if z_down && self.z_hold.is_none() {
                self.z_hold = Some((self.zoom, self.pan));
                target = hundred;
            } else if !z_down && let Some((z, pan)) = self.z_hold.take() {
                self.zoom = z;
                self.pan = pan;
                target = z;
            }
            if resp.double_clicked() {
                target = if self.zoom > 1.01 { 1.0 } else { hundred };
            }
            if (target - self.zoom).abs() > 1e-4 {
                let anchor = pointer.unwrap_or(area.center()) - area.center();
                self.pan = anchor + (self.pan - anchor) * (target / self.zoom);
                self.zoom = target;
            }
            if self.zoom <= 1.0001 {
                self.pan = Vec2::ZERO;
            }
        }

        let zoomed = self.zoom > 1.01;
        let now_t = ctx.input(|i| i.time);
        if resp.dragged() || resp.drag_stopped() {
            if zoomed {
                self.pan += resp.drag_delta();
            } else {
                self.drag += resp.drag_delta();
                self.snap = None;
                self.drag_samples.push_back((now_t, self.drag));
                while self.drag_samples.front().is_some_and(|(t, _)| now_t - t > 0.1) {
                    self.drag_samples.pop_front();
                }
            }
        }
        if zoomed {
            let img = fit.size() * self.zoom;
            let lim = ((img - area.size()) / 2.0).max(Vec2::ZERO);
            self.pan = self.pan.clamp(-lim, lim);
        }

        if resp.drag_stopped() && !zoomed {
            // Flick velocity over the last ~100 ms of the drag (zero if the pointer paused before release).
            let v = match (self.drag_samples.front(), self.drag_samples.back()) {
                (Some((t0, d0)), Some((t1, d1))) if t1 - t0 > 0.008 => (*d1 - *d0) / (t1 - t0) as f32,
                _ => Vec2::ZERO,
            };
            self.drag_samples.clear();
            let d = self.drag;
            let (w, h) = (fit.width().max(200.0), fit.height().max(200.0));
            let action = if d.x.abs() >= d.y.abs() {
                if d.x > w * SWIPE_X * crate::theme::swipe_factor() || (v.x > 900.0 && d.x > 30.0) {
                    Some(Action::Keep)
                } else if d.x < -w * SWIPE_X * crate::theme::swipe_factor() || (v.x < -900.0 && d.x < -30.0) {
                    Some(Action::Delete)
                } else {
                    None
                }
            } else if d.y < -h * SWIPE_Y * crate::theme::swipe_factor() || (v.y < -900.0 && d.y < -30.0) {
                Some(Action::Favorite)
            } else if d.y > h * SWIPE_Y * crate::theme::swipe_factor() || (v.y > 900.0 && d.y > 30.0) {
                Some(Action::Skip)
            } else {
                None
            };
            match action {
                Some(a) => self.decide(a, true),
                None => self.snap = Some((self.drag, Instant::now())),
            }
        }

        // Click on a video toggles pause.
        if resp.clicked() && is_video {
            if let Some(p) = &self.player {
                p.toggle_pause();
            }
        }

        // Live Photos: press and hold the card, hold L, or hover the LIVE badge to play the clip.
        let mut live = false;
        if self.session.items[cur].is_live() && !zoomed {
            if resp.is_pointer_button_down_on() && self.drag.length() < 6.0 {
                let t0 = *self.press_start.get_or_insert_with(Instant::now);
                live |= t0.elapsed() > Duration::from_millis(280);
                ctx.request_repaint_after(Duration::from_millis(300));
            } else {
                self.press_start = None;
            }
            live |= ctx.input(|i| i.key_down(Key::L));
        }
        // Badges sit above the card, so they take clicks first.
        for (n, chip) in self.chips(cur, settings).into_iter().enumerate() {
            let rect = chip_rect(fit, n, &chip.text, ui);
            let r = ui.interact(rect, Id::unique(("chip", n)), Sense::CLICK);
            match chip.kind {
                ChipKind::Live => live |= r.hovered(),
                ChipKind::Similar => {
                    if r.clicked() {
                        self.open_compare();
                    }
                }
                ChipKind::Blurry | ChipKind::Skipped => {}
            }
            if r.hovered() && chip.kind.interactive() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }
        self.live_request = live;
    }

    /// Real pixel width of what the card shows, for zoom limits and the percentage label: the
    /// photo's own width, the playing video's frame width, or the preview image's width.
    fn native_width(&self, i: usize, vis: &Visual) -> f32 {
        if Some(i) == self.video_item && vis.live_video && self.live.is_none() {
            if let Some(w) = self.player.as_ref().map(|p| p.status.width).filter(|w| *w > 0) {
                return w as f32;
            }
        }
        match self.cache.get(&Job::Card(i)).map(|l| l.meta.width).filter(|w| *w > 0) {
            Some(w) => w as f32,
            None if vis.tex.is_some() => vis.size.x,
            None => 0.0,
        }
    }

    /// Small labels on the card for the current item.
    fn chips(&self, i: usize, settings: &Settings) -> Vec<Chip> {
        let it = &self.session.items[i];
        let mut v = Vec::new();
        if self.session.decisions.get(&i) == Some(&Action::Skip) {
            v.push(Chip { kind: ChipKind::Skipped, text: "↓ Skipped earlier".into() });
        }
        if it.is_live() {
            let playing = self.live.is_some_and(|l| l.item == i);
            v.push(Chip { kind: ChipKind::Live, text: if playing { "● LIVE".into() } else { "LIVE  ·  hold to play".into() } });
        }
        if settings.show_similar {
            let n = self.similar_pending(i).len();
            if n >= 2 {
                v.push(Chip { kind: ChipKind::Similar, text: format!("≈ {n} similar  ·  G to compare") });
            }
        }
        if settings.flag_blurry && self.infos.get(i).is_some_and(|f| f.blurry()) {
            v.push(Chip { kind: ChipKind::Blurry, text: "Looks blurry".into() });
        }
        v
    }

    /// Members of `i`'s similar group that are still waiting for a decision (including `i`).
    fn similar_pending(&self, i: usize) -> Vec<usize> {
        let Some(&g) = self.group_of.get(&i) else { return Vec::new() };
        self.groups[g].iter().copied().filter(|&m| m == i || !self.session.decisions.contains_key(&m) || self.session.decisions.get(&m) == Some(&Action::Skip)).filter(|&m| !self.session.is_gone(m)).collect()
    }

    // ---- painting -----------------------------------------------------------

    /// Swipe direction and strength (0..1+) implied by an offset.
    fn intent(&self, offset: Vec2, card: Rect) -> Option<(Action, f32)> {
        if offset.length() < 4.0 {
            return None;
        }
        if offset.x.abs() >= offset.y.abs() {
            let s = offset.x.abs() / (card.width().max(200.0) * SWIPE_X * crate::theme::swipe_factor());
            Some((if offset.x > 0.0 { Action::Keep } else { Action::Delete }, s))
        } else {
            let s = offset.y.abs() / (card.height().max(200.0) * SWIPE_Y * crate::theme::swipe_factor());
            Some((if offset.y < 0.0 { Action::Favorite } else { Action::Skip }, s))
        }
    }

    fn paint_cards(&mut self, ui: &Ui, settings: &Settings) {
        let now = Instant::now();
        let painter = ui.painter().clone();
        let area = self.card_area;

        if let Some((from, start)) = self.snap {
            let t = now.duration_since(start).as_secs_f32() / dur(SNAP_SECS);
            self.drag = from * (1.0 - ease_out_back(t));
            if t >= 1.0 {
                self.drag = Vec2::ZERO;
                self.snap = None;
            }
        }
        let mut offset = self.drag;
        if let Some((from, start)) = self.enter {
            let t = now.duration_since(start).as_secs_f32() / dur(ENTER_SECS);
            offset += from * (1.0 - ease_out_cubic(t));
            if t >= 1.0 {
                self.enter = None;
            }
        }

        let Some(cur) = self.session.current() else {
            self.paint_all_done(ui);
            self.paint_ghosts(&painter, now);
            return;
        };

        let vis = self.visual(cur, self.zoom > 1.05);
        let fit = fit_rect(area, vis.size);
        let intent = self.intent(offset, fit);
        let strength = intent.map_or(0.0, |(_, s)| s.min(1.0));

        // The next card waits underneath while the current one is moving.
        if offset != Vec2::ZERO {
            if let Some(&next) = self.session.queue.get(1) {
                let nv = self.visual(next, false);
                let nfit = fit_rect(area, nv.size);
                let scale = 0.94 + 0.06 * strength;
                let r = Rect::from_center_size(nfit.center(), nfit.size() * scale);
                self.paint_card(&painter, &nv, r, 0.0, 0.55 + 0.45 * strength, 1.0, None, next);
            }
        }

        let (mut scale, mut bright) = (1.0, 1.0);
        if let Some(t0) = self.arrive {
            let t = ease_out_cubic(now.duration_since(t0).as_secs_f32() / dur(ARRIVE_SECS));
            scale = 0.94 + 0.06 * t;
            bright = 0.55 + 0.45 * t;
        }

        if self.zoom > 1.01 {
            let clipped = painter.with_clip_rect(area);
            let r = Rect::from_center_size(area.center() + self.pan, fit.size() * self.zoom);
            quad(&clipped, r, 0.0, vis.tex.as_ref().map(|t| t.id()), Color32::WHITE);
            let pct = if self.session.items[cur].kind.is_document() {
                self.zoom * 100.0
            } else {
                let native = self.native_width(cur, &self.visual(cur, false)).max(1.0);
                (r.width() * ui.ctx().pixels_per_point() / native) * 100.0
            };
            let label = format!("{pct:.0}%");
            let g = painter.layout_no_wrap(label, body(12.0), pal().text);
            let pill = Rect::from_min_size(area.right_top() + vec2(-g.size().x - 22.0, 10.0), g.size() + vec2(14.0, 6.0));
            painter.rect_filled(pill, 10.0, with_alpha(pal().bg, 0.75));
            painter.galley(pill.min + vec2(7.0, 3.0), g, pal().text);
        } else {
            let rect = Rect::from_center_size(fit.center() + offset, fit.size() * scale);
            let rot = offset.x / fit.width().max(200.0) * 0.28;
            self.paint_card(&painter, &vis, rect, rot, bright, 1.0, intent, cur);
            if offset.length() < 1.0 && self.session.items[cur].kind == Kind::Audio {
                self.paint_visualizer(&painter, rect, cur);
            }
            if offset.length() < 1.0 {
                for (n, chip) in self.chips(cur, settings).into_iter().enumerate() {
                    let r = chip_rect(fit, n, &chip.text, ui);
                    // One look for every status badge: the app's accent, brighter when it can be clicked.
                    let hovered = ui.rect_contains_pointer(r) && chip.kind.interactive();
                    let bg = if hovered { pal().accent.gamma_multiply(1.12) } else { with_alpha(pal().accent, 0.92) };
                    painter.rect_filled(r, 11.0, bg);
                    painter.text(r.center(), Align2::CENTER_CENTER, &chip.text, body(12.5), Color32::from_rgb(22, 18, 16));
                }
            }
        }

        self.paint_ghosts(&painter, now);
    }

    fn paint_ghosts(&mut self, painter: &Painter, now: Instant) {
        let dist = self.card_area.width().max(self.card_area.height()) * 1.15;
        let ghosts = std::mem::take(&mut self.ghosts);
        for g in &ghosts {
            let t = now.duration_since(g.start).as_secs_f32() / dur(FLY_SECS);
            if t >= 1.0 {
                continue;
            }
            let offset = g.from + g.dir * dist * ease_out_cubic(t);
            let rot = offset.x / g.rect.width().max(200.0) * 0.28;
            let alpha = 1.0 - ((t - 0.55) / 0.45).max(0.0);
            let vis = Visual { tex: g.tex.clone(), size: g.rect.size(), error: None, live_video: false };
            self.paint_card(painter, &vis, g.rect.translate(offset), rot, 1.0, alpha, Some((g.action, 1.0)), g.item);
        }
        self.ghosts = ghosts.into_iter().filter(|g| now.duration_since(g.start).as_secs_f32() < dur(FLY_SECS)).collect();
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_card(&self, p: &Painter, vis: &Visual, rect: Rect, rot: f32, bright: f32, alpha: f32, intent: Option<(Action, f32)>, item: usize) {
        // Soft shadow from stacked translucent quads.
        // On light backgrounds a strong shadow reads as a gray frame, so use many faint layers.
        // Grey sits in between: the light theme's soft layers, a little deeper.
        let layers: &[(f32, f32)] = if pal().light {
            &[(1.0, 0.05), (3.0, 0.04), (6.0, 0.03), (10.0, 0.022), (15.0, 0.015), (21.0, 0.01)]
        } else if pal().bg.r() > 60 {
            &[(1.0, 0.08), (3.0, 0.06), (6.0, 0.045), (10.0, 0.032), (15.0, 0.022), (21.0, 0.014)]
        } else {
            &[(4.0, 0.22), (10.0, 0.12), (20.0, 0.06)]
        };
        for &(grow, a) in layers {
            quad(p, rect.expand(grow).translate(vec2(0.0, 6.0)), rot, None, with_alpha(Color32::BLACK, a * alpha));
        }
        let g = (bright * alpha * 255.0) as u8;
        let tint = Color32::from_rgba_premultiplied(g, g, g, (alpha * 255.0) as u8);
        match &vis.tex {
            Some(t) => quad(p, rect, rot, Some(t.id()), tint),
            None => {
                quad(p, rect, rot, None, with_alpha(pal().surface, alpha));
                let msg = match &vis.error {
                    Some(e) => format!("Can't preview this file\n{e}"),
                    None => String::new(),
                };
                let it = &self.session.items[item];
                p.text(rect.center() - vec2(0.0, 12.0), Align2::CENTER_CENTER, it.name(), body(15.0), with_alpha(pal().text, alpha));
                if !msg.is_empty() {
                    let galley = p.layout(msg, body(12.0), with_alpha(pal().dim, alpha), rect.width() - 40.0);
                    p.galley(rect.center() + vec2(-galley.size().x / 2.0, 6.0), galley, pal().dim);
                }
            }
        }

        // Video badge on posters (before the first live frame).
        let it = &self.session.items[item];
        if it.kind == Kind::Video && !vis.live_video && rot.abs() < 0.001 {
            p.circle_filled(rect.center(), 30.0, with_alpha(pal().bg, 0.6 * alpha));
            p.text(rect.center() + vec2(3.0, 0.0), Align2::CENTER_CENTER, "▶", body(26.0), with_alpha(pal().text, alpha));
        }

        if let Some((action, s)) = intent {
            let s = s.clamp(0.0, 1.0) * alpha;
            if s > 0.01 {
                let color = action_color(action);
                quad(p, rect, rot, None, with_alpha(color, 0.16 * s));
                let (label, local, angle) = match action {
                    Action::Keep => ("KEEP", vec2(0.18, 0.12), -0.22),
                    Action::Delete => ("DELETE", vec2(0.82, 0.12), 0.22),
                    Action::Favorite => ("FAVORITE", vec2(0.5, 0.86), 0.0),
                    Action::Skip => ("LATER", vec2(0.5, 0.14), 0.0),
                };
                let size = (rect.width().min(rect.height()) * 0.13).clamp(22.0, 64.0);
                let galley: Arc<Galley> = p.layout_no_wrap(label.into(), bold(size), with_alpha(color, s));
                let anchor = rect.min + rect.size() * local;
                let center = Rot2::from_angle(rot) * (anchor - rect.center()) + rect.center().to_vec2();
                let total = rot + angle;
                let half = galley.size() / 2.0;
                let origin = center.to_pos2() - Rot2::from_angle(total) * half;
                // Outline box behind the word, like a stamp.
                let boxr = Rect::from_center_size(center.to_pos2(), galley.size() + vec2(24.0, 8.0));
                let mut outline = Mesh::default();
                outline.add_colored_rect(boxr, with_alpha(pal().bg, 0.35 * s));
                outline.rotate(Rot2::from_angle(total), boxr.center());
                p.add(Shape::mesh(outline));
                p.add(Shape::Text(TextShape::new(origin, galley, color).with_angle(total)));
            }
        }
    }

    fn paint_all_done(&mut self, ui: &Ui) {
        let p = ui.painter();
        let c = self.card_area.center();
        let st = self.session.stats();
        if self.filter.active() && !self.session.queue.is_empty() {
            p.text(c - vec2(0.0, 40.0), Align2::CENTER_CENTER, "Nothing left in this filter", bold(28.0), pal().text);
            p.text(c - vec2(0.0, 6.0), Align2::CENTER_CENTER, format!("{} more waiting outside it", fmt_num(self.session.queue.len())), body(15.0), pal().dim);
            let btn = Rect::from_center_size(c + vec2(0.0, 42.0), vec2(200.0, 42.0));
            if pill(ui, p, btn, "Clear filter", pal().accent, Color32::WHITE, "clear-filter") {
                self.filter = Filter::default();
                self.refresh_mask(false);
                self.arrive = Some(Instant::now());
            }
            return;
        }
        p.text(c - vec2(0.0, 60.0), Align2::CENTER_CENTER, "All sorted", bold(36.0), pal().text);
        p.text(
            c - vec2(0.0, 18.0),
            Align2::CENTER_CENTER,
            format!("{} kept  ·  {} favorites  ·  {} to delete ({})", fmt_num(st.keep), fmt_num(st.favorite), fmt_num(st.delete), human_size(st.delete_bytes)),
            body(15.0),
            pal().dim,
        );
        let label = if st.delete + st.favorite > 0 { format!("Review & apply  ⏎") } else { "Nothing to delete".to_string() };
        let btn = Rect::from_center_size(c + vec2(0.0, 36.0), vec2(240.0, 44.0));
        let r = ui.interact(btn, Id::unique("done-review"), Sense::CLICK);
        p.rect_filled(btn, 22.0, if r.hovered() { pal().accent } else { with_alpha(pal().accent, 0.85) });
        p.text(btn.center(), Align2::CENTER_CENTER, label, bold(16.0), pal().bg);
        if r.clicked() && st.delete + st.favorite > 0 {
            self.open_review();
        }
    }

    fn top_bar(&mut self, ui: &Ui, rect: Rect, settings: &Settings) -> TopAction {
        let p = ui.painter().clone();
        let p = &p;
        let st = self.session.stats();
        let mut out = TopAction::None;

        let frac = if st.total > 0 { st.done as f32 / st.total as f32 } else { 0.0 };
        p.rect_filled(Rect::from_min_size(rect.min, vec2(rect.width(), 3.0)), 0.0, pal().surface);
        p.rect_filled(Rect::from_min_size(rect.min, vec2(rect.width() * frac, 3.0)), 0.0, pal().accent);

        let cy = rect.center().y + 2.0;
        let name = self.session.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.session.root.display().to_string());
        let g = p.layout_no_wrap(format!("‹  {name}"), body(14.0), pal().dim);
        let back = Rect::from_min_size(pos2(rect.left() + 18.0, cy - g.size().y / 2.0), g.size());
        let r = ui.interact(back.expand(6.0), Id::unique("home"), Sense::CLICK);
        p.galley(back.min, g, if r.hovered() { pal().text } else { pal().dim });
        if r.clicked() {
            out = TopAction::Home;
        }

        // Filter chip, then a quiet note while the background analysis runs.
        let active = self.filter.active();
        let ftext = if active { format!("{}  ✕", self.filter.label()) } else { "Filter".to_string() };
        let fg = p.layout_no_wrap(ftext, body(13.0), if active { Color32::WHITE } else { pal().dim });
        let chip = Rect::from_min_size(pos2(back.right() + 18.0, cy - 13.0), vec2(fg.size().x + 24.0, 26.0));
        let fr = ui.interact(chip, Id::unique("filter-chip"), Sense::CLICK);
        let fill = if active { pal().accent } else if fr.hovered() || self.filter_open { pal().surface_hi } else { pal().surface };
        p.rect_filled(chip, 13.0, fill);
        p.galley(chip.center() - fg.size() / 2.0, fg, pal().text);
        self.filter_chip = chip;
        if fr.clicked() {
            // Clicking the ✕ part of an active filter clears it; anywhere else opens the panel.
            let on_x = active && fr.interact_pointer_pos().is_some_and(|pos| pos.x > chip.right() - 22.0);
            if on_x {
                self.filter = Filter::default();
                self.refresh_mask(false);
                self.arrive = Some(Instant::now());
            } else {
                out = TopAction::Filter;
            }
        }
        let (done, total) = self.index_progress;
        if total > 0 && done < total {
            p.text(pos2(chip.right() + 14.0, cy), Align2::LEFT_CENTER, format!("analyzing {}%", done * 100 / total), body(12.0), pal().faint);
        }

        p.text(pos2(rect.center().x, cy), Align2::CENTER_CENTER, format!("{} / {}", fmt_num(st.done), fmt_num(st.total)), bold(15.0), pal().text);

        // Right side, laid out right-to-left.
        let mut x = rect.right() - 18.0;
        let rg = p.layout_no_wrap("Review  ⏎".into(), bold(13.0), pal().text);
        let rbtn = Rect::from_min_max(pos2(x - rg.size().x - 24.0, cy - 14.0), pos2(x, cy + 14.0));
        let rr = ui.interact(rbtn, Id::unique("review"), Sense::CLICK);
        p.rect_filled(rbtn, 14.0, if rr.hovered() { pal().surface_hi } else { pal().surface });
        p.galley(rbtn.center() - rg.size() / 2.0, rg, pal().text);
        if rr.clicked() {
            out = TopAction::Review;
        }
        if gear_button(ui, p, pos2(rbtn.left() - 22.0, cy), "swipe-gear") {
            out = TopAction::Settings;
        }
        x = rbtn.left() - 54.0;

        let flash = |a: Action| -> f32 {
            self.flash.filter(|(fa, _)| *fa == a).map_or(0.0, |(_, t)| 1.0 - (t.elapsed().as_secs_f32() / 0.5).min(1.0))
        };
        let mut parts: Vec<(String, Color32)> = Vec::new();
        let remaining = self.session.queue.len();
        if let Some(pace) = self.session.pace().filter(|_| settings.show_pace) {
            let mins = remaining as f32 / pace.max(1.0);
            let eta = if mins < 1.0 { "<1 min left".to_string() } else if mins < 90.0 { format!("~{mins:.0} min left") } else { format!("~{:.1} h left", mins / 60.0) };
            parts.push((format!("{pace:.0}/min  ·  {eta}"), pal().faint));
        }
        if st.delete_bytes > 0 {
            parts.push((format!("{} to free", human_size(st.delete_bytes)), pal().dim));
        }
        for (a, glyph, n) in [(Action::Skip, "↓", st.skip), (Action::Favorite, "★", st.favorite), (Action::Delete, "✕", st.delete), (Action::Keep, "✓", st.keep)] {
            let c = action_color(a);
            let f = flash(a);
            let col = Color32::from_rgb(
                (c.r() as f32 + (255.0 - c.r() as f32) * f) as u8,
                (c.g() as f32 + (255.0 - c.g() as f32) * f) as u8,
                (c.b() as f32 + (255.0 - c.b() as f32) * f) as u8,
            );
            parts.push((format!("{glyph} {}", fmt_num(n)), col));
        }
        let min_x = rect.center().x + 70.0;
        for (text, color) in parts {
            let g = p.layout_no_wrap(text, body(13.5), color);
            if x - g.size().x < min_x {
                break;
            }
            p.galley(pos2(x - g.size().x, cy - g.size().y / 2.0), g.clone(), color);
            x -= g.size().x + 16.0;
        }
        out
    }

    fn bottom(&mut self, ui: &Ui, full: Rect, settings: &Settings, toast: &mut Option<String>) {
        let p = ui.painter().clone();
        let cur = self.session.current();
        let mut y = self.card_area.bottom() + 12.0;

        // Video scrub bar.
        if let (Some(i), Some(pl)) = (cur, &self.player) {
            if Some(i) == self.video_item && self.live.is_none() {
                let vis = self.visual(i, false);
                let fit = fit_rect(self.card_area, vis.size);
                // Music gets its waveform as the seek strip; video a thin bar.
                let wave = (self.session.items[i].kind == Kind::Audio).then(|| self.audio.get(&self.session.items[i].rel).cloned()).flatten();
                let bar_h = if wave.is_some() { 18.0 } else { 4.0 };
                let bar = Rect::from_min_size(pos2(fit.left(), y), vec2(fit.width(), bar_h));
                let st = pl.status;
                let frac = if st.duration > 0.0 { (st.position / st.duration) as f32 } else { 0.0 };
                let hit = ui.interact(bar.expand2(vec2(0.0, 6.0)), Id::unique("scrub"), Sense::CLICK | Sense::DRAG);
                if (hit.clicked() || hit.dragged()) && let Some(pos) = hit.interact_pointer_pos() {
                    pl.seek_fraction(((pos.x - bar.left()) / bar.width()) as f64);
                }
                let played = if hit.hovered() { pal().text } else { pal().dim };
                match wave {
                    Some(w) => {
                        let step = 3.0;
                        let n = (bar.width() / step) as usize;
                        for c in 0..n {
                            let v = w.wave[(c * crate::audio::WAVE_COLS / n.max(1)).min(crate::audio::WAVE_COLS - 1)];
                            let h = (v * bar_h).max(2.0);
                            let x = bar.left() + c as f32 * step;
                            let col = Rect::from_center_size(pos2(x + 1.0, bar.center().y), vec2(2.0, h));
                            let done = (c as f32 + 0.5) / n as f32 <= frac;
                            let wave_played = if hit.hovered() { pal().accent } else { pal().text };
                            p.rect_filled(col, 1.0, if done { wave_played } else { pal().faint });
                        }
                    }
                    None => {
                        p.rect_filled(bar, 2.0, pal().surface_hi);
                        p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * frac.clamp(0.0, 1.0), 4.0)), 2.0, played);
                    }
                }
                y += bar_h + 4.0;
            }
        }
        if let (Some(i), Some(err)) = (cur, &self.player_error) {
            if self.session.items[i].kind == Kind::Video {
                p.text(pos2(self.card_area.center().x, y + 4.0), Align2::CENTER_TOP, format!("Video playback unavailable: {err}"), body(12.0), pal().delete);
                y += 16.0;
            }
        }

        // Info line.
        if settings.show_info {
            if let Some(i) = cur {
                const GAP: f32 = 28.0;
                let galleys: Vec<Arc<Galley>> =
                    self.info_parts(i, settings.muted).into_iter().map(|t| p.layout_no_wrap(t, body(12.5), pal().dim)).collect();
                let width = galleys.iter().map(|g| g.size().x).sum::<f32>() + GAP * galleys.len().saturating_sub(1) as f32;
                let mut x = (self.card_area.center().x - width / 2.0).max(full.left() + 16.0);
                let fade = 1.0 - self.hint_shown;
                for g in galleys {
                    let w = g.size().x;
                    p.galley_with_override_text_color(pos2(x, y + 4.0), g, with_alpha(pal().dim, fade));
                    x += w + GAP;
                }
            }
        }

        // Action buttons.
        let cy = full.bottom() - 50.0;
        let specs: [(Option<Action>, &str, f32, Color32, (&str, &str)); 5] = [
            (Some(Action::Delete), "✕", 30.0, pal().delete, ("Delete", "←  A")),
            (None, "↶", 20.0, pal().text, ("Undo", "Ctrl+Z  Backspace")),
            (Some(Action::Skip), "↓", 22.0, pal().skip, ("Later", "↓  S")),
            (Some(Action::Favorite), "★", 22.0, pal().favorite, ("Favorite", "↑  W")),
            (Some(Action::Keep), "✓", 30.0, pal().keep, ("Keep", "→  D")),
        ];
        let gap = 22.0;
        let total: f32 = specs.iter().map(|s| s.2 * 2.0).sum::<f32>() + gap * (specs.len() - 1) as f32;
        let mut x = full.center().x - total / 2.0;
        let mut clicked: Option<Option<Action>> = None;
        let mut hint_max = 0.0f32;
        for (action, glyph, r, color, hint) in specs {
            let c = pos2(x + r, cy);
            x += r * 2.0 + gap;
            let enabled = match action {
                None => self.session.can_undo(),
                Some(_) => cur.is_some(),
            };
            let resp = ui.interact(Rect::from_center_size(c, Vec2::splat(r * 2.0)), Id::unique(("btn", glyph)), Sense::CLICK);
            let hover = resp.hovered() && enabled;
            let pulse = match (action, self.flash) {
                (Some(a), Some((fa, t))) if a == fa => 1.0 - (t.elapsed().as_secs_f32() / 0.3).min(1.0),
                _ => 0.0,
            };
            let rr = r * (1.0 + 0.08 * pulse + if hover { 0.05 } else { 0.0 });
            p.circle_filled(c, rr, if pulse > 0.0 { with_alpha(color, 0.25 + 0.5 * pulse) } else if hover { pal().surface_hi } else { pal().surface });
            // Undo is neutral (no colour of its own), so its ring is drawn stronger to hold its own
            // next to the coloured buttons, and stays visible while there's nothing to undo.
            let (stroke_w, idle_alpha) = if action.is_none() { (2.0, 0.4) } else { (1.5, 0.25) };
            p.circle_stroke(c, rr, Stroke::new(stroke_w, with_alpha(color, if enabled { 0.85 } else { idle_alpha })));
            p.text(c, Align2::CENTER_CENTER, glyph, body(r * 0.95), with_alpha(color, if enabled { 1.0 } else { 0.3 }));
            // Name and keys, faded in under the hovered button (also when disabled: still worth learning).
            let shown = ui.ctx().animate_bool_with_time(Id::unique(("btn-hint", glyph)), resp.hovered(), dur(0.12));
            hint_max = hint_max.max(shown);
            if shown > 0.0 {
                let (name, keys) = hint;
                let ng = p.layout_no_wrap(name.to_string(), bold(12.0), with_alpha(pal().text, shown));
                let kg = p.layout_no_wrap(keys.to_string(), body(12.0), with_alpha(pal().dim, shown));
                let gap_x = 8.0;
                let size = vec2(ng.size().x + gap_x + kg.size().x, ng.size().y.max(kg.size().y)) + vec2(20.0, 8.0);
                let rise = 4.0 * (1.0 - shown);
                let below = c.y + r + 8.0;
                // Below the button when it fits, otherwise above it (the window edge is close).
                let top = if below + size.y <= full.bottom() - 4.0 { below - rise } else { c.y - r - 8.0 - size.y + rise };
                let pill = Rect::from_center_size(pos2(c.x, top + size.y / 2.0), size);
                // Keep it on screen next to the window edges.
                let dx = (full.left() + 6.0 - pill.left()).max(0.0) + (full.right() - 6.0 - pill.right()).min(0.0);
                let pill = pill.translate(vec2(dx, 0.0));
                p.rect_filled(pill, pill.height() / 2.0, with_alpha(pal().surface_hi, shown));
                let y = pill.center().y;
                p.galley(pos2(pill.left() + 10.0, y - ng.size().y / 2.0), ng.clone(), pal().text);
                p.galley(pos2(pill.left() + 10.0 + ng.size().x + gap_x, y - kg.size().y / 2.0), kg, pal().dim);
            }
            if resp.clicked() && enabled {
                clicked = Some(action);
            }
        }
        self.hint_shown = hint_max;
        match clicked {
            Some(Some(a)) => self.decide(a, false),
            Some(None) => self.undo(toast),
            None => {}
        }
    }

    fn info_parts(&self, i: usize, muted: bool) -> Vec<String> {
        let it = &self.session.items[i];
        let meta = self.cache.get(&Job::Card(i)).map(|l| l.meta.clone()).unwrap_or_default();
        let mut parts = vec![it.name().to_string()];
        let date = meta.taken.clone().or_else(|| it.modified.map(format_local));
        if let Some(d) = date {
            parts.push(d);
        }
        parts.push(human_size(it.size));
        if let Some(d) = &meta.detail {
            parts.push(d.clone());
        }
        if it.kind.is_playable() {
            if let Some(p) = self.player.as_ref().filter(|_| Some(i) == self.video_item && self.live.is_none()) {
                if it.kind == Kind::Video && p.status.width > 0 {
                    parts.push(format!("{}×{}", p.status.width, p.status.height));
                }
                if p.status.duration > 0.0 {
                    let mut t = format!("{} / {}", fmt_time(p.status.position), fmt_time(p.status.duration));
                    if p.status.paused {
                        t.push_str("  paused");
                    }
                    parts.push(t);
                }
                if muted {
                    parts.push("muted (M)".into());
                }
            }
        } else if meta.width > 0 {
            parts.push(format!("{}×{}  ({:.1} MP)", meta.width, meta.height, meta.width as f64 * meta.height as f64 / 1e6));
        }
        if let Some(c) = meta.camera {
            parts.push(c);
        }
        if let Some(e) = meta.exposure {
            parts.push(e);
        }
        for b in it.linked_badges() {
            parts.push(format!("+{b}"));
        }
        if it.rel.contains('/') {
            if let Some((dir, _)) = it.rel.rsplit_once('/') {
                parts.push(format!("in {dir}"));
            }
        }
        parts
    }

    // ---- video ----------------------------------------------------------------

    fn ensure_player(&mut self, ctx: &Context, settings: &Settings) {
        if self.player.is_none() && self.player_error.is_none() {
            match Player::new(ctx, settings.muted, self.gl.clone()) {
                Ok(p) => self.player = Some(p),
                Err(e) => self.player_error = Some(e),
            }
        }
    }

    fn stop_video(&mut self) {
        if self.video_item.is_some() {
            if let Some(p) = &mut self.player {
                p.stop();
            }
        }
        self.video_item = None;
        self.live = None;
    }

    /// On-screen pixel size for a video of the given dimensions on the card.
    fn video_target(&self, ctx: &Context, w: i64, h: i64) -> Option<(u32, u32)> {
        if w <= 0 || h <= 0 {
            return None;
        }
        let r = fit_rect(self.card_area, vec2(w as f32, h as f32));
        let ppp = ctx.pixels_per_point();
        let tw = ((r.width() * ppp) as u32 / 16 * 16).max(16);
        let th = ((tw as f64 * h as f64 / w as f64).round() as u32).max(1);
        Some((tw, th))
    }

    fn sync_player(&mut self, ctx: &Context, painter: &Painter, settings: &Settings) {
        let items = self.session.items.clone();
        let cur = self.session.current();
        let cur_video = cur.filter(|&i| items[i].kind.is_playable());
        let want_live = if cur_video.is_none() && self.live_request { cur.filter(|&i| items[i].is_live()) } else { None };
        let want = cur_video.or(want_live);
        if want != self.video_item {
            self.video_item = want;
            self.live = want_live.map(|item| LivePlay { item });
            match want {
                Some(i) if want_live.is_none() && self.standby.as_ref().is_some_and(|(si, _)| *si == i) => {
                    // The next video was already loaded and paused on its first frame: swap players.
                    let (_, ready) = self.standby.take().unwrap();
                    if let Some(mut old) = self.player.replace(ready) {
                        old.stop();
                        self.standby = Some((usize::MAX, old));
                    }
                    let p = self.player.as_mut().unwrap();
                    p.set_muted(settings.muted);
                    p.set_loop(settings.loop_video);
                    p.set_paused(!settings.autoplay);
                }
                Some(i) => {
                    let t0 = Instant::now();
                    self.ensure_player(ctx, settings);
                    trace::note("ensure_player", t0);
                    if let Some(p) = &mut self.player {
                        p.set_muted(settings.muted);
                        match want_live.and_then(|_| items[i].live_clip()) {
                            Some(clip) => p.load(clip, true, true),
                            None => p.load(&items[i].path, settings.autoplay, settings.loop_video),
                        }
                    }
                }
                None => {
                    if let Some(p) = &mut self.player {
                        p.stop();
                    }
                }
            }
        }

        // Pre-load the next video in line so it starts instantly.
        let next_video = self.session.upcoming().skip(1).take(4).find(|&i| items[i].kind.is_playable());
        if let Some(nv) = next_video {
            if self.standby.as_ref().map(|(i, _)| *i) != Some(nv) && self.player_error.is_none() && Some(nv) != self.video_item {
                if self.standby.is_none() {
                    let t0 = Instant::now();
                    if let Ok(p) = Player::new(ctx, true, self.gl.clone()) {
                        self.standby = Some((usize::MAX, p));
                    }
                    trace::note("standby_new", t0);
                }
                if let Some((si, p)) = &mut self.standby {
                    p.set_muted(true);
                    p.load(&items[nv].path, false, settings.loop_video);
                    *si = nv;
                }
            }
        }

        if let Some(p) = &mut self.player {
            p.pump();
        }
        if let Some((_, p)) = &mut self.standby {
            p.pump();
        }
        let main_target = self.player.as_ref().and_then(|p| self.video_target(ctx, p.status.width, p.status.height));
        // Music has no picture to render (its card is the cover art).
        if let Some(p) = &mut self.player {
            if self.video_item.is_some_and(|i| items[i].kind != Kind::Audio) {
                p.prepare(ctx, painter, main_target);
            }
        }
        let standby_target = self.standby.as_ref().and_then(|(_, p)| self.video_target(ctx, p.status.width, p.status.height));
        if let Some((si, p)) = &mut self.standby {
            if *si != usize::MAX && items[*si].kind != Kind::Audio {
                p.prepare(ctx, painter, standby_target);
            }
        }
    }

    // ---- metadata index & folder watching ---------------------------------------

    fn dates(&self) -> Vec<Option<i64>> {
        self.infos.iter().map(|f| f.taken).collect()
    }

    fn poll_index(&mut self, settings: &Settings) {
        let updates: Vec<Update> = self.index.poll().collect();
        let mut refresh = false;
        for u in updates {
            match u {
                Update::Dates(v) => {
                    for (i, f) in v {
                        if let Some(slot) = self.infos.get_mut(i) {
                            *slot = f;
                        }
                    }
                    if !self.dates_sorted && matches!(settings.sort, media::SortOrder::Newest | media::SortOrder::Oldest) {
                        let d = self.dates();
                        self.session.resort(settings.sort, &d);
                    }
                    self.dates_sorted = true;
                    refresh = true;
                }
                Update::Analyzed(v) => {
                    for (i, f) in v {
                        if let Some(slot) = self.infos.get_mut(i) {
                            *slot = f;
                        }
                    }
                    refresh = true;
                }
                Update::Groups(g) => {
                    self.group_of = g.iter().enumerate().flat_map(|(n, members)| members.iter().map(move |&m| (m, n))).collect();
                    self.groups = g;
                    refresh = true;
                }
                Update::Progress { done, total } => self.index_progress = (done, total),
            }
        }
        if refresh && self.filter.active() {
            self.refresh_mask(true);
        }
    }

    fn matches(&self, f: &Filter, i: usize) -> bool {
        let it = &self.session.items[i];
        let info = self.infos.get(i).copied().unwrap_or_default();
        let kind_ok = match f.kind {
            KindFilter::All => true,
            KindFilter::Photos => it.kind.is_photo() || it.kind == Kind::Svg,
            KindFilter::Videos => it.kind == Kind::Video,
            KindFilter::Audio => it.kind == Kind::Audio,
            KindFilter::Docs => matches!(it.kind, Kind::Text | Kind::Pdf),
            KindFilter::Other => it.kind == Kind::Other,
        };
        kind_ok
            && it.size >= f.min_size
            && f.year.is_none_or(|y| info.taken.or_else(|| it.modified_local()).map(year_of) == Some(y))
            && (!f.blurry || info.blurry())
            && (!f.similar || self.similar_pending(i).len() >= 2)
    }

    /// Apply the filter to the queue. `pin` keeps the card on screen even if it stops matching
    /// (used when background results arrive, so the photo doesn't vanish under the pointer).
    fn refresh_mask(&mut self, pin: bool) {
        if !self.filter.active() {
            self.session.set_filter(None);
            return;
        }
        let pinned = if pin { self.session.current() } else { None };
        let f = self.filter;
        let mask = (0..self.session.items.len()).map(|i| Some(i) == pinned || self.matches(&f, i)).collect();
        self.session.set_filter(Some(mask));
    }

    fn poll_watch(&mut self, ctx: &Context, settings: &Settings, toast: &mut Option<String>) {
        let committing = matches!(self.view, View::Review { committing: Some(_), .. });
        if self.watcher.as_mut().is_some_and(|w| w.poll()) && self.rescan.is_none() && !committing {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (root, recursive, ctx2) = (self.session.root.clone(), self.session.recursive, ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(media::scan(&root, recursive, |_| {}));
                ctx2.request_repaint();
            });
            self.rescan = Some(rx);
        }
        let scanned = self.rescan.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(scanned) = scanned {
            self.rescan = None;
            self.merge_scan(scanned, settings, toast);
        }
    }

    /// Fold a fresh scan into the open session: new files join the queue, vanished ones leave it.
    fn merge_scan(&mut self, scanned: Vec<Item>, settings: &Settings, toast: &mut Option<String>) {
        let items = self.session.items.clone();
        let present: HashMap<&str, usize> =
            items.iter().enumerate().filter(|(i, _)| !self.session.is_gone(*i)).map(|(i, it)| (it.rel.as_str(), i)).collect();
        let gone: Vec<usize> = {
            let seen: std::collections::HashSet<&str> = scanned.iter().map(|it| it.rel.as_str()).collect();
            present.iter().filter(|(r, _)| !seen.contains(*r)).map(|(_, &i)| i).collect()
        };
        let mut added: Vec<Item> = scanned.into_iter().filter(|it| !present.contains_key(it.rel.as_str())).collect();
        if gone.is_empty() && added.is_empty() {
            return;
        }
        added.sort_by(|a, b| media::compare(settings.sort, a, b, None, None));
        let n_added = added.len();
        self.session.mark_gone(&gone);
        for &i in &gone {
            for j in [Job::Card(i), Job::Full(i), Job::Thumb(i)] {
                if self.cache.remove(&j).is_some() {
                    self.loader.release(j);
                }
            }
        }
        if !added.is_empty() {
            let range = self.session.add_items(added);
            *self.shared_items.write().unwrap() = self.session.items.clone();
            self.infos.resize(self.session.items.len(), Info::default());
            self.index.add(range);
        }
        self.refresh_mask(true);
        let mut parts = Vec::new();
        if n_added > 0 {
            parts.push(format!("{} new {}", fmt_num(n_added), if n_added == 1 { "file" } else { "files" }));
        }
        if !gone.is_empty() {
            parts.push(format!("{} removed outside FotoSwipe", fmt_num(gone.len())));
        }
        *toast = Some(format!("Folder changed: {}", parts.join(", ")));
    }

    // ---- filter -------------------------------------------------------------------

    fn filter_popup(&mut self, ui: &Ui, ctx: &Context, toast: &mut Option<String>) {
        use crate::settings_ui::{segmented, toggle};
        let anchor = self.filter_chip.left_bottom() + vec2(0.0, 8.0);
        let mut f = self.filter;
        let years: Vec<i32> = {
            let mut y: Vec<i32> = (0..self.session.items.len())
                .filter(|&i| !self.session.is_gone(i))
                .filter_map(|i| self.infos.get(i).and_then(|f| f.taken).or_else(|| self.session.items[i].modified_local()).map(year_of))
                .collect();
            y.sort_unstable();
            y.dedup();
            y.reverse();
            y
        };
        let analyzing = self.index_progress.1 > 0 && self.index_progress.0 < self.index_progress.1;
        let p = pal();
        let frame = egui::Frame::new().fill(p.surface).stroke(Stroke::new(1.0, p.surface_hi)).corner_radius(14).inner_margin(18);
        let area = egui::Area::new(Id::unique("filter-popup")).order(egui::Order::Foreground).fixed_pos(anchor).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(380.0);
                ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
                let label = |ui: &mut Ui, t: &str| {
                    ui.allocate_ui_with_layout(vec2(92.0, 28.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_size(vec2(92.0, 28.0));
                        ui.label(egui::RichText::new(t).size(13.5).color(p.dim));
                    });
                };
                ui.horizontal(|ui| {
                    label(ui, "Show");
                    segmented(ui, "f-kind", &mut f.kind, &[
                        (KindFilter::All, "All"),
                        (KindFilter::Photos, "Photos"),
                        (KindFilter::Videos, "Videos"),
                        (KindFilter::Audio, "Audio"),
                        (KindFilter::Docs, "Docs"),
                        (KindFilter::Other, "Other"),
                    ]);
                });
                ui.horizontal(|ui| {
                    label(ui, "Larger than");
                    segmented(ui, "f-size", &mut f.min_size, &[(0, "Any"), (1 << 20, "1 MB"), (10 << 20, "10 MB"), (100 << 20, "100 MB")]);
                });
                ui.horizontal_top(|ui| {
                    label(ui, "Year");
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                        let mut opts: Vec<(Option<i32>, String)> = vec![(None, "All".into())];
                        opts.extend(years.iter().take(14).map(|&y| (Some(y), y.to_string())));
                        for (v, l) in opts {
                            let sel = f.year == v;
                            let g = ui.painter().layout_no_wrap(l, body(13.0), p.text);
                            let (r, resp) = ui.allocate_exact_size(g.size() + vec2(20.0, 10.0), Sense::CLICK);
                            ui.painter().rect_filled(r, 12.0, if sel { p.accent } else if resp.hovered() { p.surface_hi } else { p.bg });
                            ui.painter().galley(r.center() - g.size() / 2.0, g, if sel { Color32::WHITE } else { p.dim });
                            if resp.clicked() {
                                f.year = v;
                            }
                        }
                    });
                });
                ui.horizontal(|ui| {
                    label(ui, "Only blurry");
                    toggle(ui, "f-blurry", &mut f.blurry);
                    ui.add_space(18.0);
                    ui.label(egui::RichText::new("Only similar").size(13.5).color(p.dim));
                    toggle(ui, "f-similar", &mut f.similar);
                });
                if analyzing && (f.blurry || f.similar || f.year.is_some()) {
                    let (d, t) = self.index_progress;
                    ui.label(egui::RichText::new(format!("Still analyzing ({d} of {t}); more photos will appear as they're checked.")).size(12.0).color(p.faint));
                }
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let matching = self.session.upcoming().count();
                    let text = if self.filter.active() { format!("{} waiting in this filter", fmt_num(matching)) } else { format!("{} waiting", fmt_num(matching)) };
                    ui.label(egui::RichText::new(text).size(12.5).color(p.faint));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if f.active() {
                            let r = ui.add(egui::Label::new(egui::RichText::new("Clear filter").size(13.0).color(p.accent)).sense(Sense::CLICK));
                            if r.clicked() {
                                f = Filter::default();
                            }
                        }
                    });
                });
            });
        });
        let chip = self.filter_chip;
        let clicked_outside = area.response.clicked_elsewhere() && !ui.ctx().pointer_interact_pos().is_some_and(|p| chip.contains(p));
        if clicked_outside || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            self.filter_open = false;
        }
        if f != self.filter {
            self.filter = f;
            self.refresh_mask(false);
            self.arrive = Some(Instant::now());
            self.reset_zoom();
            if f.active() && self.session.current().is_none() {
                *toast = Some("Nothing waiting matches this filter".into());
            }
        }
    }

    // ---- similar photos -------------------------------------------------------------

    /// Open the side-by-side picker for the current photo's group. False if it has none.
    fn open_compare(&mut self) -> bool {
        let Some(cur) = self.session.current() else { return false };
        let mut group = self.similar_pending(cur);
        if group.len() < 2 {
            return false;
        }
        // The photo on screen first, then the rest in folder order (at most 12 side by side).
        group.retain(|&i| i != cur);
        group.insert(0, cur);
        group.truncate(12);
        let score = |i: usize| {
            let f = self.infos.get(i).copied().unwrap_or_default();
            (f.sharp.unwrap_or(0.0), f.width as u64 * f.height as u64, self.session.items[i].size)
        };
        let best = *group
            .iter()
            .max_by(|&&a, &&b| {
                let (sa, pa, za) = score(a);
                let (sb, pb, zb) = score(b);
                sa.total_cmp(&sb).then(pa.cmp(&pb)).then(za.cmp(&zb))
            })
            .unwrap();
        let keep = group.iter().map(|&i| i == best).collect();
        self.view = View::Compare { group, keep, best };
        true
    }

    fn compare_ui(&mut self, ui: &mut Ui, ctx: &Context, toast: &mut Option<String>) {
        let View::Compare { group, keep, best } = &self.view else { return };
        let (group, mut keep, best) = (group.clone(), keep.clone(), *best);
        let full = ui.max_rect();
        let p = ui.painter().clone();
        let n = group.len();

        // Header
        let header = Rect::from_min_size(full.min, vec2(full.width(), 48.0));
        let cy = header.center().y + 2.0;
        let g = p.layout_no_wrap("‹  Back to swiping".into(), body(14.0), pal().dim);
        let back = Rect::from_min_size(pos2(header.left() + 18.0, cy - g.size().y / 2.0), g.size());
        let br = ui.interact(back.expand(6.0), Id::unique("cmp-back"), Sense::CLICK);
        p.galley(back.min, g, if br.hovered() { pal().text } else { pal().dim });
        p.text(pos2(header.center().x, cy), Align2::CENTER_CENTER, "Similar photos", bold(15.0), pal().text);
        p.text(pos2(header.right() - 18.0, cy), Align2::RIGHT_CENTER, "Esc to go back", body(12.5), pal().faint);

        let margin = 28.0;
        let top = header.bottom() + 14.0;
        let title = p.text(pos2(full.left() + margin, top), Align2::LEFT_TOP, format!("{n} photos look alike"), bold(26.0), pal().text);
        p.text(
            pos2(full.left() + margin, title.bottom() + 4.0),
            Align2::LEFT_TOP,
            "Click to choose what to keep. The rest are marked for deletion (you can still review before anything is deleted).",
            body(13.0),
            pal().faint,
        );

        // Grid: up to 4 across, sized so two rows fit; more rows scroll.
        let footer = Rect::from_min_max(pos2(full.left(), full.bottom() - 76.0), full.max);
        let grid = Rect::from_min_max(pos2(full.left() + margin, title.bottom() + 36.0), pos2(full.right() - margin, footer.top() - 12.0));
        let cols = n.min(4);
        let rows = n.div_ceil(cols);
        let gap = 14.0;
        let caption = 44.0;
        let mut tile_w = (grid.width() - gap * (cols - 1) as f32) / cols as f32;
        let fit_rows = rows.min(2) as f32;
        let max_img_h = (grid.height() - gap * (fit_rows - 1.0)) / fit_rows - caption;
        tile_w = tile_w.min(max_img_h / 0.72).max(140.0);
        let tile = vec2(tile_w, tile_w * 0.72 + caption);
        let row_w = cols as f32 * tile.x + gap * (cols - 1) as f32;
        let left = grid.center().x - row_w / 2.0;

        // Why the suggested photo was picked: only claim "sharpest" when it clearly is.
        let best_reason = {
            let info = |i: usize| self.infos.get(i).copied().unwrap_or_default();
            let b = info(best);
            let others = group.iter().filter(|&&i| i != best).map(|&i| info(i));
            let second_sharp = others.clone().filter_map(|f| f.sharp).fold(0.0f32, f32::max);
            let max_px = others.map(|f| f.width as u64 * f.height as u64).max().unwrap_or(0);
            if b.sharp.is_some_and(|s| s > second_sharp * 1.08) {
                "Sharpest"
            } else if (b.width as u64 * b.height as u64) > max_px {
                "Highest resolution"
            } else {
                "Suggested"
            }
        };
        let mut toggled = None;
        ui.scope_builder(UiBuilder::new().max_rect(grid), |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let origin = ui.cursor().min;
                ui.allocate_space(vec2(grid.width(), rows as f32 * (tile.y + gap)));
                let pp = ui.painter().clone();
                for (k, &i) in group.iter().enumerate() {
                    let (r, c) = (k / cols, k % cols);
                    let rect = Rect::from_min_size(pos2(left + c as f32 * (tile.x + gap), origin.y + r as f32 * (tile.y + gap)), tile);
                    let resp = ui.interact(rect, Id::unique(("cmp", i)), Sense::CLICK);
                    let kept = keep[k];
                    pp.rect_filled(rect, 14.0, if resp.hovered() { pal().surface_hi } else { pal().surface });
                    let img_area = Rect::from_min_size(rect.min, vec2(tile.x, tile.y - caption)).shrink(8.0);
                    match self.cache.get(&Job::Card(i)) {
                        Some(Loaded { texture: Some(t), .. }) => {
                            let ir = fit_rect(img_area, t.resolution_vec2());
                            pp.image(t.id(), ir, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), if kept { Color32::WHITE } else { Color32::from_gray(90) });
                        }
                        _ => {
                            pp.text(img_area.center(), Align2::CENTER_CENTER, "…", body(18.0), pal().faint);
                        }
                    }
                    let info = self.infos.get(i).copied().unwrap_or_default();
                    // Badges, top-left.
                    let mut bx = img_area.left() + 8.0;
                    let mut badge = |text: &str, bg: Color32, fg: Color32| {
                        let g = pp.layout_no_wrap(text.to_string(), body(12.0), fg);
                        let br = Rect::from_min_size(pos2(bx, img_area.top() + 8.0), g.size() + vec2(16.0, 6.0));
                        pp.rect_filled(br, 10.0, bg);
                        pp.galley(br.min + vec2(8.0, 3.0), g, fg);
                        bx = br.right() + 6.0;
                    };
                    badge(&format!("{}", k + 1), with_alpha(Color32::BLACK, 0.55), Color32::WHITE);
                    if i == best {
                        badge(best_reason, with_alpha(pal().keep, 0.9), Color32::BLACK);
                    }
                    if info.blurry() {
                        badge("Looks blurry", Color32::from_rgb(250, 200, 80), Color32::BLACK);
                    }
                    // Keep / delete marker, top-right.
                    let mc = img_area.right_top() + vec2(-18.0, 18.0);
                    if kept {
                        pp.circle_filled(mc, 13.0, pal().keep);
                        pp.text(mc, Align2::CENTER_CENTER, "✓", body(15.0), Color32::BLACK);
                    } else {
                        pp.circle_filled(mc, 13.0, pal().delete);
                        pp.text(mc, Align2::CENTER_CENTER, "✕", body(13.0), Color32::WHITE);
                    }
                    // Caption.
                    let it = &self.session.items[i];
                    let cap_y = rect.bottom() - caption / 2.0 - 2.0;
                    let mut name = it.name().to_string();
                    let mut detail = human_size(it.size);
                    if info.width > 0 {
                        detail = format!("{}×{}  ·  {detail}", info.width, info.height);
                    }
                    let dg = pp.layout_no_wrap(detail, body(11.5), pal().faint);
                    let max_name = rect.width() - dg.size().x - 34.0;
                    let mut ng = pp.layout_no_wrap(name.clone(), body(12.5), pal().dim);
                    while ng.size().x > max_name && name.chars().count() > 4 {
                        name = name.chars().take(name.chars().count() - 2).collect();
                        ng = pp.layout_no_wrap(format!("{name}…"), body(12.5), pal().dim);
                    }
                    pp.galley(pos2(rect.left() + 12.0, cap_y - ng.size().y / 2.0), ng, pal().dim);
                    pp.galley(pos2(rect.right() - 12.0 - dg.size().x, cap_y - dg.size().y / 2.0), dg, pal().faint);
                    let stroke = if kept { Stroke::new(if resp.hovered() { 3.0 } else { 2.5 }, pal().keep) } else if resp.hovered() { Stroke::new(1.5, pal().delete) } else { Stroke::NONE };
                    if stroke.width > 0.0 {
                        pp.rect_stroke(rect, 14.0, stroke, StrokeKind::Inside);
                    }
                    if resp.on_hover_text(format!("{}\nClick to {}", it.rel, if kept { "delete" } else { "keep" })).clicked() {
                        toggled = Some(k);
                    }
                }
            });
        });

        // Keys: 1-9 toggle, K keeps all, Enter applies, Esc goes back.
        let (mut apply, mut keep_all, mut cancel) = (false, false, br.clicked());
        ctx.input(|inp| {
            for ev in &inp.events {
                if let Event::Key { key, pressed: true, repeat: false, .. } = ev {
                    match key {
                        Key::Enter => apply = true,
                        Key::Escape => cancel = true,
                        Key::K => keep_all = true,
                        k => {
                            let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
                            if let Some(d) = digits.iter().position(|x| x == k) {
                                if d < n {
                                    toggled = Some(d);
                                }
                            }
                        }
                    }
                }
            }
        });
        if let Some(k) = toggled {
            keep[k] = !keep[k];
        }

        // Footer
        let kept = keep.iter().filter(|k| **k).count();
        let deleting = n - kept;
        p.rect_filled(footer, 0.0, pal().panel);
        p.line_segment([footer.left_top(), footer.right_top()], Stroke::new(1.0, pal().surface_hi));
        let hint = "1–9 toggle a photo    K keep all    Enter apply";
        p.text(pos2(footer.left() + margin, footer.center().y), Align2::LEFT_CENTER, hint, body(13.0), pal().faint);
        let label = if deleting == 0 { format!("Keep all {n}  ⏎") } else { format!("Keep {kept}, delete {deleting}  ⏎") };
        let btn = Rect::from_min_size(pos2(footer.right() - margin - 250.0, footer.center().y - 22.0), vec2(250.0, 44.0));
        if pill(ui, &p, btn, &label, pal().accent, Color32::WHITE, "cmp-apply") {
            apply = true;
        }
        let kbtn = Rect::from_min_size(pos2(btn.left() - 150.0, footer.center().y - 20.0), vec2(136.0, 40.0));
        if deleting > 0 && pill(ui, &p, kbtn, "Keep all", pal().surface_hi, pal().text, "cmp-keepall") {
            keep_all = true;
        }

        if keep_all {
            keep.iter_mut().for_each(|k| *k = true);
            apply = true;
        }
        if cancel {
            self.view = View::Swipe;
            self.arrive = Some(Instant::now());
            return;
        }
        if apply {
            let picks: Vec<(usize, Action)> = group.iter().zip(&keep).map(|(&i, &k)| (i, if k { Action::Keep } else { Action::Delete })).collect();
            let kept = keep.iter().filter(|k| **k).count();
            for &(i, a) in &picks {
                crate::stats::record_decide(self.session.items[i].kind, a);
            }
            self.session.decide_many(&picks);
            self.view = View::Swipe;
            let now = Instant::now();
            self.arrive = Some(now);
            self.flash = Some((if kept < n { Action::Delete } else { Action::Keep }, now));
            *toast = Some(if kept < n {
                format!("Kept {kept}, marked {} for deletion  ·  Ctrl+Z undoes all", n - kept)
            } else {
                format!("Kept all {n}")
            });
            return;
        }
        if let View::Compare { keep: k, .. } = &mut self.view {
            *k = keep;
        }
        let mut wanted: Vec<Job> = group.iter().map(|&i| Job::Card(i)).collect();
        wanted.extend(self.card_jobs());
        self.apply_wanted(wanted);
    }

    // ---- review & commit ------------------------------------------------------

    fn review_ui(&mut self, ui: &mut Ui, ctx: &Context, card_jobs: Vec<Job>, toast: &mut Option<String>, fav_mode: session::FavoritesMode) -> bool {
        use session::FavoritesMode;
        let fav_active = fav_mode != FavoritesMode::KeepOnly;
        let full = ui.max_rect();
        let p = ui.painter().clone();
        self.stop_video();

        // Commit progress.
        let mut finished = None;
        if let View::Review { committing: Some(rx), progress, .. } = &mut self.view {
            for msg in rx.try_iter() {
                match msg {
                    Progress::Step { done, total } => *progress = (done, total),
                    Progress::Finished(o) => finished = Some(o),
                }
            }
        }
        if let Some(outcome) = finished {
            crate::stats::record_commit(outcome.removed.len(), outcome.freed, outcome.favorites_done);
            for &i in &outcome.removed {
                self.cache.remove(&Job::Card(i));
                self.cache.remove(&Job::Thumb(i));
            }
            for i in self.session.items_with(Action::Favorite) {
                self.session.set_decision(i, Action::Keep);
            }
            self.session.forget_deleted(&outcome.removed);
            self.loader.release_all();
            self.view = View::Done(outcome);
        }

        if let View::Done(outcome) = &self.view {
            let c = full.center();
            let title = if outcome.favorites_failed > 0 || !outcome.failed.is_empty() { "Some files need attention" } else { "Done" };
            p.text(c - vec2(0.0, 90.0), Align2::CENTER_CENTER, title, bold(38.0), pal().text);
            let n = outcome.removed.len();
            let mut line = format!("Removed {} {}  ·  {}", fmt_num(n), if n == 1 { "item" } else { "items" }, human_size(outcome.freed));
            if outcome.favorites_done > 0 {
                let verb = if outcome.favorites_moved { "moved" } else { "copied" };
                line.push_str(&format!("  ·  {verb} {} files to “{}”", outcome.favorites_done, media::FAVORITES_DIR));
            }
            p.text(c - vec2(0.0, 44.0), Align2::CENTER_CENTER, line, body(15.0), pal().dim);
            let failed = outcome.failed.clone();
            let mut retry = false;
            let mut c = c;
            if !failed.is_empty() {
                let names: Vec<&str> = failed.iter().take(3).map(|&i| self.session.items[i].name()).collect();
                let more = if failed.len() > 3 { format!(" and {} more", failed.len() - 3) } else { String::new() };
                p.text(c - vec2(0.0, 18.0), Align2::CENTER_CENTER, format!("{} couldn't be moved (open in another program, or access denied): {}{more}", fmt_num(failed.len()), names.join(", ")), body(13.0), pal().delete);
                retry = pill(ui, &p, Rect::from_center_size(c + vec2(0.0, 18.0), vec2(200.0, 36.0)), "Try again", pal().surface_hi, pal().text, "retry");
                c += vec2(0.0, 44.0);
            }
            if outcome.favorites_failed > 0 {
                let warning = format!("Favorites failed for {} file(s). Check the originals and the Favorites folder.", outcome.favorites_failed);
                p.text(c + vec2(0.0, 4.0), Align2::CENTER_CENTER, warning, body(13.0), pal().delete);
            } else if n > 0 {
                p.text(c + vec2(0.0, 4.0), Align2::CENTER_CENTER, "Check the Recycle Bin for files you can restore.", body(12.5), pal().faint);
            }
            if retry {
                self.retry_failed(ctx, &failed);
                return false;
            }
            let remaining = self.session.queue.len();
            let mut go_home = false;
            let (label, primary_home) = if remaining > 0 { (format!("Keep swiping ({} left)", fmt_num(remaining)), false) } else { ("Open another folder".into(), true) };
            if pill(ui, &p, Rect::from_center_size(c + vec2(0.0, 52.0), vec2(260.0, 44.0)), &label, pal().accent, pal().bg, "done-primary") {
                if primary_home {
                    go_home = true;
                } else {
                    self.view = View::Swipe;
                    self.arrive = Some(Instant::now());
                }
            }
            if !primary_home && pill(ui, &p, Rect::from_center_size(c + vec2(0.0, 104.0), vec2(260.0, 40.0)), "Open another folder", pal().surface, pal().text, "done-home") {
                go_home = true;
            }
            self.apply_wanted(card_jobs);
            return go_home;
        }

        let View::Review { items, committing, progress } = &mut self.view else { return false };
        let busy = committing.is_some();
        let items = items.clone();
        let progress = *progress;

        let st = self.session.stats();
        let margin = 28.0;
        let (cell_w, cell_h, spacing) = (176.0f32, 204.0f32, 12.0f32);
        let avail = full.width() - margin * 2.0;
        let cols = (((avail + spacing) / (cell_w + spacing)).floor() as usize).max(1);
        let grid_w = cols as f32 * (cell_w + spacing) - spacing;
        let grid_left = full.center().x - grid_w / 2.0;
        let content_left = grid_left + 2.0;

        // Header: back link, centered title (same rhythm as the swipe screen's top bar).
        let header = Rect::from_min_size(full.min, vec2(full.width(), 48.0));
        let cy = header.center().y + 2.0;
        let g = p.layout_no_wrap("‹  Back to swiping".into(), body(14.0), pal().dim);
        let back = Rect::from_min_size(pos2(header.left() + 18.0, cy - g.size().y / 2.0), g.size());
        let br = ui.interact(back.expand(6.0), Id::unique("review-back"), Sense::CLICK);
        p.galley(back.min, g, if br.hovered() { pal().text } else { pal().dim });
        p.text(pos2(header.center().x, cy), Align2::CENTER_CENTER, "Review", bold(15.0), pal().text);
        p.text(pos2(header.right() - 18.0, cy), Align2::RIGHT_CENTER, "Esc to go back", body(12.5), pal().faint);
        let esc = ctx.input(|i| i.key_pressed(Key::Escape));
        if (br.clicked() || esc) && !busy {
            self.view = View::Swipe;
            self.apply_wanted(card_jobs);
            return false;
        }

        // Summary: one big number, one quiet line of explanation.
        let rescued = items.iter().filter(|i| self.session.decisions.get(i) != Some(&Action::Delete)).count();
        let summary_top = header.bottom() + 18.0;
        let title_rect = p.text(
            pos2(content_left, summary_top),
            Align2::LEFT_TOP,
            format!("{} to delete", fmt_num(st.delete)),
            bold(28.0),
            pal().text,
        );
        if st.delete_bytes > 0 {
            p.text(
                pos2(title_rect.right() + 14.0, title_rect.bottom() - 6.0),
                Align2::LEFT_BOTTOM,
                format!("frees {}", human_size(st.delete_bytes)),
                body(15.0),
                pal().dim,
            );
        }
        let hint = if rescued > 0 {
            format!("Click a photo to keep it instead.    {} rescued", fmt_num(rescued))
        } else {
            "Click a photo to keep it instead.".to_string()
        };
        p.text(pos2(content_left, title_rect.bottom() + 6.0), Align2::LEFT_TOP, hint, body(13.0), pal().faint);

        // Footer: what will happen, and the one button that does it.
        let footer = Rect::from_min_max(pos2(full.left(), full.bottom() - 76.0), full.max);
        let can_apply = (st.delete > 0 || (st.favorite > 0 && fav_active)) && !busy;
        let label = if busy {
            format!("Working…  {} / {}", progress.0, progress.1)
        } else if st.delete > 0 {
            format!("Move {} to Recycle Bin", fmt_num(st.delete))
        } else if st.favorite > 0 && fav_active {
            if fav_mode == FavoritesMode::Move { "Move favorites".to_string() } else { "Copy favorites".to_string() }
        } else {
            "Nothing to apply".to_string()
        };
        let mut lines: Vec<(String, Color32)> = Vec::new();
        if st.delete > 0 {
            lines.push(("Files go to the Recycle Bin, so you can still restore them.".into(), pal().dim));
        }
        if st.favorite > 0 && fav_active {
            let noun = if st.favorite == 1 { "favorite" } else { "favorites" };
            lines.push((format!("★  {} {noun} will be {} “{}”.", fmt_num(st.favorite), if fav_mode == FavoritesMode::Move { "moved into" } else { "copied to" }, media::FAVORITES_DIR), pal().favorite));
        }
        if st.delete > 0 && commit::may_skip_recycle_bin(&self.session.root) {
            lines.push(("This drive may not have a Recycle Bin. Windows will ask before deleting permanently.".into(), pal().skip));
        }

        // Thumbnail grid, centered between summary and footer.
        let grid_top = title_rect.bottom() + 38.0;
        let grid_bottom = footer.top() - 8.0;
        let grid_rect = Rect::from_min_max(pos2(grid_left, grid_top), pos2(full.right() - 8.0, grid_bottom));

        let mut visible_thumbs: Vec<Job> = Vec::new();
        let mut toggled: Option<usize> = None;
        if items.is_empty() {
            p.text(pos2(full.center().x, (grid_top + grid_bottom) / 2.0), Align2::CENTER_CENTER, "Nothing marked for deletion.", body(15.0), pal().dim);
        } else {
            let rows = items.len().div_ceil(cols);
            ui.scope_builder(UiBuilder::new().max_rect(grid_rect), |ui| {
                ui.spacing_mut().item_spacing = vec2(spacing, spacing);
                egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, cell_h, rows, |ui, range| {
                    for row in range.start.saturating_sub(1)..(range.end + 1).min(rows) {
                        for col in 0..cols {
                            if let Some(&i) = items.get(row * cols + col) {
                                visible_thumbs.push(Job::Thumb(i));
                            }
                        }
                    }
                    for row in range {
                        ui.horizontal(|ui| {
                            for col in 0..cols {
                                let Some(&i) = items.get(row * cols + col) else { break };
                                let (rect, resp) = ui.allocate_exact_size(vec2(cell_w, cell_h), Sense::CLICK);
                                let deleting = self.session.decisions.get(&i) == Some(&Action::Delete);
                                let it = &self.session.items[i];
                                let pp = ui.painter();
                                let hover = resp.hovered() && !busy;
                                pp.rect_filled(rect, 12.0, if hover { pal().surface_hi } else { pal().surface });
                                let img_area = Rect::from_min_size(rect.min, vec2(cell_w, cell_w)).shrink(8.0);
                                match self.cache.get(&Job::Thumb(i)) {
                                    Some(Loaded { texture: Some(t), .. }) => {
                                        let r = fit_rect(img_area, t.resolution_vec2());
                                        let tint = if deleting { Color32::WHITE } else { Color32::from_gray(80) };
                                        pp.image(t.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), tint);
                                    }
                                    Some(Loaded { error: Some(_), .. }) => {
                                        pp.text(img_area.center(), Align2::CENTER_CENTER, "no preview", body(12.0), pal().faint);
                                    }
                                    _ => {
                                        pp.text(img_area.center(), Align2::CENTER_CENTER, "…", body(16.0), pal().faint);
                                    }
                                }
                                if it.kind == Kind::Video {
                                    pp.circle_filled(img_area.left_bottom() + vec2(14.0, -14.0), 11.0, with_alpha(pal().bg, 0.7));
                                    pp.text(img_area.left_bottom() + vec2(15.0, -14.0), Align2::CENTER_CENTER, "▶", body(11.0), pal().text);
                                } else if !it.kind.is_photo() {
                                    // File type at a glance: "♪", "PDF", "TXT", "ZIP".
                                    let label = if it.kind == Kind::Audio { "♪".to_string() } else { media::ext_of(&it.path).to_uppercase() };
                                    let g = pp.layout_no_wrap(label, bold(10.5), pal().text);
                                    let r = Rect::from_min_size(img_area.left_bottom() + vec2(6.0, -26.0), g.size() + vec2(12.0, 6.0));
                                    pp.rect_filled(r, 6.0, with_alpha(pal().bg, 0.75));
                                    pp.galley(r.min + vec2(6.0, 3.0), g, pal().text);
                                }
                                if deleting {
                                    let c = img_area.right_top() + vec2(-8.0, 8.0);
                                    pp.circle_filled(c, 11.0, pal().delete);
                                    pp.text(c, Align2::CENTER_CENTER, "✕", body(12.0), pal().text);
                                } else {
                                    pp.rect_filled(Rect::from_center_size(img_area.center(), vec2(72.0, 28.0)), 14.0, pal().keep);
                                    pp.text(img_area.center(), Align2::CENTER_CENTER, "KEEP", bold(13.0), pal().bg);
                                }
                                // Caption: name and size, truncated to the cell.
                                let name_row = Rect::from_min_max(pos2(rect.left() + 10.0, rect.top() + cell_w - 2.0), pos2(rect.right() - 10.0, rect.bottom() - 6.0));
                                let mut name = it.name().to_string();
                                let size_g = pp.layout_no_wrap(human_size(it.size), body(11.0), pal().faint);
                                let max_name_w = name_row.width() - size_g.size().x - 10.0;
                                let mut name_g = pp.layout_no_wrap(name.clone(), body(12.0), if deleting { pal().dim } else { pal().faint });
                                while name_g.size().x > max_name_w && name.chars().count() > 4 {
                                    let keep = name.chars().count() - 2;
                                    name = name.chars().take(keep).collect::<String>();
                                    name_g = pp.layout_no_wrap(format!("{name}…"), body(12.0), if deleting { pal().dim } else { pal().faint });
                                }
                                pp.galley(pos2(name_row.left(), name_row.center().y - name_g.size().y / 2.0), name_g, pal().dim);
                                pp.galley(pos2(name_row.right() - size_g.size().x, name_row.center().y - size_g.size().y / 2.0), size_g, pal().faint);
                                if !deleting {
                                    pp.rect_stroke(rect, 12.0, Stroke::new(if hover { 2.5 } else { 2.0 }, pal().keep), StrokeKind::Inside);
                                } else if hover {
                                    pp.rect_stroke(rect, 12.0, Stroke::new(1.5, pal().delete), StrokeKind::Inside);
                                }
                                let resp = resp.on_hover_text(if deleting { format!("{}\nClick to keep", it.rel) } else { format!("{}\nClick to delete", it.rel) });
                                if resp.clicked() && !busy {
                                    toggled = Some(i);
                                }
                            }
                        });
                    }
                });
            });
        }

        // Footer painted last so it sits above the scrolled grid.
        p.rect_filled(footer, 0.0, pal().panel);
        p.line_segment([footer.left_top(), footer.right_top()], Stroke::new(1.0, pal().surface_hi));
        let btn = Rect::from_min_size(pos2(footer.right() - margin - 270.0, footer.center().y - 22.0), vec2(270.0, 44.0));
        if pill(ui, &p, btn, &label, if can_apply { pal().delete } else { pal().surface_hi }, if can_apply { Color32::WHITE } else { pal().dim }, "apply") && can_apply {
            self.start_commit(ctx, fav_mode);
        }
        let line_h = 20.0;
        let mut ly = footer.center().y - line_h * lines.len() as f32 / 2.0 + line_h / 2.0;
        for (text, color) in lines {
            p.text(pos2(footer.left() + margin, ly), Align2::LEFT_CENTER, text, body(13.0), color);
            ly += line_h;
        }

        if let Some(i) = toggled {
            let now_deleting = self.session.decisions.get(&i) == Some(&Action::Delete);
            self.session.set_decision(i, if now_deleting { Action::Keep } else { Action::Delete });
            *toast = Some(if now_deleting { format!("Keeping {}", self.session.items[i].name()) } else { format!("Deleting {}", self.session.items[i].name()) });
        }

        if busy {
            p.rect_filled(full, 0.0, with_alpha(pal().bg, 0.6));
            let frac = if progress.1 > 0 { progress.0 as f32 / progress.1 as f32 } else { 0.0 };
            let bar = Rect::from_center_size(full.center(), vec2(360.0, 6.0));
            p.rect_filled(bar, 3.0, pal().surface_hi);
            p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * frac, 6.0)), 3.0, pal().accent);
            p.text(bar.center() - vec2(0.0, 22.0), Align2::CENTER_CENTER, "Moving to Recycle Bin…", bold(16.0), pal().text);
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        let mut wanted = visible_thumbs;
        wanted.extend(card_jobs);
        self.apply_wanted(wanted);
        false
    }

    /// Try the files that failed last time again (e.g. after closing the program that held them).
    fn retry_failed(&mut self, ctx: &Context, failed: &[usize]) {
        let items = &self.session.items;
        let delete: Vec<(usize, Vec<PathBuf>, u64)> = failed
            .iter()
            .filter(|i| self.session.decisions.get(i) == Some(&Action::Delete))
            .map(|&i| (i, items[i].all_paths().cloned().collect(), items[i].size))
            .collect();
        self.loader.set_wanted(Vec::new());
        let rx = commit::start(commit::Job { root: self.session.root.clone(), delete, favorites: Vec::new(), move_favorites: false }, ctx.clone());
        self.view = View::Review { items: self.session.items_with(Action::Delete), committing: Some(rx), progress: (0, 0) };
    }

    fn start_commit(&mut self, ctx: &Context, fav_mode: session::FavoritesMode) {
        let items = &self.session.items;
        let delete = self
            .session
            .items_with(Action::Delete)
            .into_iter()
            .map(|i| (i, items[i].all_paths().cloned().collect::<Vec<_>>(), items[i].size))
            .collect();
        let favorites = if fav_mode == session::FavoritesMode::KeepOnly {
            Vec::new()
        } else {
            self.session.items_with(Action::Favorite).into_iter().map(|i| items[i].all_paths().cloned().collect()).collect()
        };
        // Stop decoding history items so no file handle blocks the move.
        self.loader.set_wanted(Vec::new());
        let rx = commit::start(commit::Job {
                root: self.session.root.clone(),
                delete,
                favorites,
                move_favorites: fav_mode == session::FavoritesMode::Move,
            }, ctx.clone());
        if let View::Review { committing, .. } = &mut self.view {
            *committing = Some(rx);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChipKind {
    Skipped,
    Live,
    Similar,
    Blurry,
}

impl ChipKind {
    fn interactive(self) -> bool {
        matches!(self, ChipKind::Live | ChipKind::Similar)
    }
}

struct Chip {
    kind: ChipKind,
    text: String,
}

/// Where the `n`th badge sits on a card at rest: stacked along the top-left corner.
fn chip_rect(card: Rect, n: usize, text: &str, ui: &Ui) -> Rect {
    let w = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), body(12.5), Color32::WHITE).size().x) + 22.0;
    Rect::from_min_size(card.left_top() + vec2(12.0, 12.0 + n as f32 * 30.0), vec2(w, 24.0))
}

enum TopAction {
    Filter,
    Settings,
    None,
    Home,
    Review,
}

fn gear_button(ui: &Ui, p: &Painter, center: Pos2, id: &str) -> bool {
    let r = ui.interact(Rect::from_center_size(center, Vec2::splat(30.0)), Id::unique(("gear", id)), Sense::CLICK);
    p.circle_filled(center, 15.0, if r.hovered() { pal().surface_hi } else { pal().surface });
    p.text(center, Align2::CENTER_CENTER, "⚙", body(17.0), if r.hovered() { pal().text } else { pal().dim });
    r.on_hover_text("Settings").clicked()
}

/// A round button with a small bar-chart icon.
fn stats_button(ui: &Ui, p: &Painter, center: Pos2) -> bool {
    let r = ui.interact(Rect::from_center_size(center, Vec2::splat(30.0)), Id::unique("stats-button"), Sense::CLICK);
    p.circle_filled(center, 15.0, if r.hovered() { pal().surface_hi } else { pal().surface });
    let col = if r.hovered() { pal().text } else { pal().dim };
    for (k, h) in [5.0, 10.0, 7.5].into_iter().enumerate() {
        let x = center.x - 5.0 + k as f32 * 5.0;
        p.rect_filled(Rect::from_min_max(pos2(x - 1.6, center.y + 5.0 - h), pos2(x + 1.6, center.y + 5.0)), 1.0, col);
    }
    r.on_hover_text("Statistics").clicked()
}

fn pill(ui: &Ui, p: &Painter, rect: Rect, label: &str, fill: Color32, text: Color32, id: &str) -> bool {
    let r = ui.interact(rect, Id::unique(("pill", id)), Sense::CLICK);
    let fill = if r.hovered() { fill.gamma_multiply(1.15) } else { fill };
    p.rect_filled(rect, CornerRadius::same((rect.height() / 2.0) as u8), fill);
    p.text(rect.center(), Align2::CENTER_CENTER, label, bold(14.5), text);
    r.clicked()
}

/// File time in local time, e.g. "12 Mar 2024, 14:02".
fn format_local(t: SystemTime) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let Ok(d) = t.duration_since(SystemTime::UNIX_EPOCH) else { return String::new() };
    let ticks = d.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
    }
    format!("{} {} {}, {:02}:{:02}", local.wDay, MONTHS[(local.wMonth.clamp(1, 12) - 1) as usize], local.wYear, local.wHour, local.wMinute)
}

/// Opt-in frame timing (`FOTOSWIPE_TRACE=1`): logs slow frames and what took the time to stderr.
mod trace {
    use std::cell::RefCell;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("FOTOSWIPE_TRACE").is_some())
    }

    thread_local! {
        static LAST: RefCell<Option<Instant>> = const { RefCell::new(None) };
        static NOTES: RefCell<Vec<(&'static str, Duration)>> = const { RefCell::new(Vec::new()) };
    }

    pub struct Frame(Option<Instant>);

    impl Frame {
        pub fn begin() -> Frame {
            Frame(on().then(Instant::now))
        }
    }

    impl Drop for Frame {
        fn drop(&mut self) {
            let Some(start) = self.0 else { return };
            let work = start.elapsed();
            let gap = LAST.with(|l| l.replace(Some(start))).map(|p| start.duration_since(p));
            let notes = NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()));
            // A gap over ~2 frames while animating is a visible hitch (idle gaps are just idle).
            if work > Duration::from_millis(8) || notes.iter().any(|(_, d)| *d > Duration::from_millis(4)) {
                let parts: Vec<String> = notes.iter().map(|(k, d)| format!("{k}={:.1}ms", d.as_secs_f64() * 1e3)).collect();
                eprintln!("slow frame: ui={:.1}ms gap={:?} {}", work.as_secs_f64() * 1e3, gap.map(|g| g.as_millis()), parts.join(" "));
            }
        }
    }

    pub fn note(what: &'static str, since: Instant) {
        if on() {
            NOTES.with(|n| n.borrow_mut().push((what, since.elapsed())));
        }
    }
}
