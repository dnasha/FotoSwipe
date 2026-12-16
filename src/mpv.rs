//! Video playback (and a HEIC/AVIF still-image fallback) through libmpv, loaded at runtime
//! (`libmpv-2.dll` next to the exe).
//!
//! Two render paths share one interface:
//! - **GPU** (OpenGL renderer): mpv draws each frame straight into the GL texture behind an egui
//!   texture id, from a paint callback. No pixel ever touches the CPU, so 4K stays cheap.
//! - **Software** (fallback when the app runs on wgpu): mpv's sw renderer fills a buffer sized to
//!   the card on a worker thread, which the UI uploads as a texture.
//!
//! Either way the video is an ordinary egui texture, so video cards tilt and fly like photos.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crossbeam_channel::{Receiver, Sender, bounded};
use eframe::glow::{self, HasContext};
use egui::{Color32, ColorImage, TextureHandle, TextureOptions};
use libloading::Library;

type Handle = *mut c_void;
type RenderCtx = *mut c_void;

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct Event {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct EventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct GlInitParams {
    get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    ctx: *mut c_void,
}

#[repr(C)]
struct GlFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

const FORMAT_FLAG: c_int = 3;
const FORMAT_INT64: c_int = 4;
const FORMAT_DOUBLE: c_int = 5;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_START_FILE: c_int = 6;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_PROPERTY_CHANGE: c_int = 22;
const RENDER_PARAM_INVALID: c_int = 0;
const RENDER_PARAM_API_TYPE: c_int = 1;
const RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const RENDER_PARAM_OPENGL_FBO: c_int = 3;
const RENDER_PARAM_FLIP_Y: c_int = 4;
const RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const RENDER_PARAM_SW_SIZE: c_int = 17;
const RENDER_PARAM_SW_FORMAT: c_int = 18;
const RENDER_PARAM_SW_STRIDE: c_int = 19;
const RENDER_PARAM_SW_POINTER: c_int = 20;
const RENDER_UPDATE_FRAME: u64 = 1;

struct Api {
    _lib: Library,
    create: unsafe extern "C" fn() -> Handle,
    initialize: unsafe extern "C" fn(Handle) -> c_int,
    terminate_destroy: unsafe extern "C" fn(Handle),
    set_option_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    get_property: unsafe extern "C" fn(Handle, *const c_char, c_int, *mut c_void) -> c_int,
    command: unsafe extern "C" fn(Handle, *mut *const c_char) -> c_int,
    command_async: unsafe extern "C" fn(Handle, u64, *mut *const c_char) -> c_int,
    observe_property: unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int,
    wait_event: unsafe extern "C" fn(Handle, f64) -> *mut Event,
    set_wakeup_callback: unsafe extern "C" fn(Handle, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    render_create: unsafe extern "C" fn(*mut RenderCtx, Handle, *mut RenderParam) -> c_int,
    render_set_update_callback: unsafe extern "C" fn(RenderCtx, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    render_update: unsafe extern "C" fn(RenderCtx) -> u64,
    render_render: unsafe extern "C" fn(RenderCtx, *mut RenderParam) -> c_int,
    render_free: unsafe extern "C" fn(RenderCtx),
}

// Function pointers into a library that stays loaded for the life of the process.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> Result<Arc<Api>, String> {
    static API: OnceLock<Result<Arc<Api>, String>> = OnceLock::new();
    API.get_or_init(|| Api::load().map(Arc::new)).clone()
}

impl Api {
    fn load() -> Result<Api, String> {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        let mut candidates = Vec::new();
        if let Some(d) = &exe_dir {
            candidates.push(d.join("libmpv-2.dll"));
            candidates.push(d.join("mpv-2.dll"));
        }
        // Only load playback libraries installed beside the executable.
        let mut last_err = String::from("libmpv-2.dll not found");
        for c in candidates {
            match unsafe { Library::new(&c) } {
                Ok(lib) => return unsafe { Self::bind(lib) }.map_err(|e| e.to_string()),
                Err(e) => last_err = format!("{}: {e}", c.display()),
            }
        }
        Err(last_err)
    }

    unsafe fn bind(lib: Library) -> Result<Api, libloading::Error> {
        unsafe {
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes())?
                };
            }
            Ok(Api {
                create: sym!("mpv_create"),
                initialize: sym!("mpv_initialize"),
                terminate_destroy: sym!("mpv_terminate_destroy"),
                set_option_string: sym!("mpv_set_option_string"),
                get_property: sym!("mpv_get_property"),
                command: sym!("mpv_command"),
                command_async: sym!("mpv_command_async"),
                observe_property: sym!("mpv_observe_property"),
                wait_event: sym!("mpv_wait_event"),
                set_wakeup_callback: sym!("mpv_set_wakeup_callback"),
                render_create: sym!("mpv_render_context_create"),
                render_set_update_callback: sym!("mpv_render_context_set_update_callback"),
                render_update: sym!("mpv_render_context_update"),
                render_render: sym!("mpv_render_context_render"),
                render_free: sym!("mpv_render_context_free"),
                _lib: lib,
            })
        }
    }

    /// A new, initialized mpv handle with our common options plus `extra`.
    fn new_handle(&self, extra: &[(&str, &str)]) -> Result<Handle, String> {
        unsafe {
            let handle = (self.create)();
            if handle.is_null() {
                return Err("mpv_create failed".into());
            }
            let base = [
                ("config", "no"),
                ("terminal", "no"),
                ("vo", "libmpv"),
                ("keep-open", "yes"),
                ("idle", "yes"),
                ("osc", "no"),
                ("input-default-bindings", "no"),
                ("audio-display", "no"),
                ("image-display-duration", "inf"),
            ];
            for (k, v) in base.iter().chain(extra) {
                let (k, v) = (CString::new(*k).unwrap(), CString::new(*v).unwrap());
                (self.set_option_string)(handle, k.as_ptr(), v.as_ptr());
            }
            if (self.initialize)(handle) < 0 {
                (self.terminate_destroy)(handle);
                return Err("mpv_initialize failed".into());
            }
            Ok(handle)
        }
    }

    fn command(&self, handle: Handle, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap_or_default()).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            (self.command)(handle, ptrs.as_mut_ptr());
        }
    }

    /// Queue a command without waiting for mpv's core, which can be busy opening or closing
    /// a file for tens of milliseconds. mpv runs one client's requests in the order sent.
    fn command_async(&self, handle: Handle, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap_or_default()).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            (self.command_async)(handle, 0, ptrs.as_mut_ptr());
        }
    }

    fn get_i64(&self, handle: Handle, prop: &str) -> Option<i64> {
        let p = CString::new(prop).unwrap();
        let mut v: i64 = 0;
        let r = unsafe { (self.get_property)(handle, p.as_ptr(), FORMAT_INT64, &mut v as *mut i64 as *mut c_void) };
        (r >= 0).then_some(v)
    }
}

/// Wakes the software render thread when mpv has a new frame.
struct Signal {
    pending: Mutex<bool>,
    cv: Condvar,
}

unsafe extern "C" fn on_sw_update(ctx: *mut c_void) {
    let signal = unsafe { &*(ctx as *const Signal) };
    *signal.pending.lock().unwrap() = true;
    signal.cv.notify_one();
}

unsafe extern "C" fn on_wakeup(ctx: *mut c_void) {
    let ctx = unsafe { &*(ctx as *const egui::Context) };
    ctx.request_repaint();
}

unsafe extern "C" fn on_gl_update(ctx: *mut c_void) {
    let shared = unsafe { &*(ctx as *const GlShared) };
    shared.dirty.store(true, Ordering::SeqCst);
    shared.repaint.request_repaint();
}

unsafe extern "C" fn gl_proc_address(_ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    use windows::Win32::Graphics::OpenGL::wglGetProcAddress;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    unsafe {
        let name = windows::core::PCSTR(name as *const u8);
        if let Some(f) = wglGetProcAddress(name) {
            let p = f as usize;
            // wgl returns small sentinels for GL 1.1 functions, which live in opengl32.dll itself.
            if !matches!(p, 1 | 2 | 3 | usize::MAX) {
                return p as *mut c_void;
            }
        }
        match GetModuleHandleA(windows::core::s!("opengl32.dll")) {
            Ok(m) => GetProcAddress(m, name).map_or(std::ptr::null_mut(), |f| f as *mut c_void),
            Err(_) => std::ptr::null_mut(),
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Status {
    pub loaded: bool,
    pub ended: bool,
    pub width: i64,
    pub height: i64,
    pub duration: f64,
    pub position: f64,
    pub paused: bool,
}

struct Frame {
    image: ColorImage,
    generation: u64,
}

struct Ptr<T>(*mut T);
unsafe impl<T> Send for Ptr<T> {}

/// GPU path state, touched from the UI thread and from egui's paint callback (same thread,
/// but the callback type must be `Send + Sync`).
struct GlShared {
    api: Arc<Api>,
    handle: Handle,
    gl: Arc<glow::Context>,
    repaint: egui::Context,
    dirty: AtomicBool,
    /// Generation of the file whose frame the texture currently holds.
    rendered_gen: AtomicU64,
    state: Mutex<GlState>,
}

struct GlState {
    render: RenderCtx,
    fbo: Option<glow::Framebuffer>,
    failed: bool,
}

unsafe impl Send for GlShared {}
unsafe impl Sync for GlShared {}

impl GlShared {
    /// Create mpv's GL renderer. Needs the GL context current (the UI thread, in eframe).
    /// Must happen before the first `loadfile`: mpv can't open its video output without it.
    fn create(self: &Arc<Self>) -> bool {
        let mut st = self.state.lock().unwrap();
        unsafe {
            if st.render.is_null() && !st.failed {
                let mut api_type = *b"opengl\0";
                let mut init = GlInitParams { get_proc_address: gl_proc_address, ctx: std::ptr::null_mut() };
                let mut params = [
                    RenderParam { kind: RENDER_PARAM_API_TYPE, data: api_type.as_mut_ptr() as *mut c_void },
                    RenderParam { kind: RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut init as *mut _ as *mut c_void },
                    RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
                ];
                let mut render: RenderCtx = std::ptr::null_mut();
                let r = (self.api.render_create)(&mut render, self.handle, params.as_mut_ptr());
                if std::env::var_os("FOTOSWIPE_DEBUG").is_some() {
                    eprintln!("mpv gl render_create -> {r}");
                }
                if r < 0 {
                    st.failed = true;
                    return false;
                }
                (self.api.render_set_update_callback)(render, Some(on_gl_update), Arc::as_ptr(self) as *mut c_void);
                st.render = render;
            }
        }
        !st.render.is_null()
    }

    /// Runs inside egui's paint pass with the GL context current.
    fn paint(self: &Arc<Self>, painter: &eframe::egui_glow::Painter, tex: egui::TextureId, w: i32, h: i32, gen_now: u64, force: bool) {
        let st = self.state.lock().unwrap();
        if st.failed || st.render.is_null() {
            return;
        }
        let gl = &self.gl;
        self.dirty.store(false, Ordering::SeqCst);
        unsafe {
            let flags = (self.api.render_update)(st.render);
            if flags & RENDER_UPDATE_FRAME == 0 && !force {
                return;
            }
            let Some(texture) = painter.texture(tex) else { return };
            let Some(fbo) = st.fbo else { return };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE {
                // The texture stores sRGB-encoded bytes, exactly like an uploaded image: no conversion on write.
                gl.disable(glow::FRAMEBUFFER_SRGB);
                gl.disable(glow::SCISSOR_TEST);
                let mut target = GlFbo { fbo: fbo.0.get() as c_int, w, h, internal_format: 0 };
                // FBO row 0 is the texture's top row (egui's v = 0), so draw top-down.
                let mut flip: c_int = 0;
                // By default mpv sleeps inside render() until the frame's display time, which
                // would stall the UI thread (and every animation) by up to a frame of video.
                let mut block: c_int = 0;
                let mut params = [
                    RenderParam { kind: RENDER_PARAM_OPENGL_FBO, data: &mut target as *mut _ as *mut c_void },
                    RenderParam { kind: RENDER_PARAM_FLIP_Y, data: &mut flip as *mut _ as *mut c_void },
                    RenderParam { kind: RENDER_PARAM_BLOCK_FOR_TARGET_TIME, data: &mut block as *mut _ as *mut c_void },
                    RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
                ];
                if (self.api.render_render)(st.render, params.as_mut_ptr()) >= 0 && flags & RENDER_UPDATE_FRAME != 0 {
                    self.rendered_gen.store(gen_now, Ordering::SeqCst);
                }
            }
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, None, 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, painter.intermediate_fbo());
        }
    }
}

enum Backend {
    Sw {
        render: RenderCtx,
        signal: Arc<Signal>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        /// Packed target size (w << 32 | h) for the render thread.
        target: Arc<AtomicU64>,
        frames: Receiver<Frame>,
    },
    Gl(Arc<GlShared>),
}

pub struct Player {
    api: Arc<Api>,
    handle: Handle,
    backend: Backend,
    /// Incremented on every load so stale frames from the previous file can be dropped.
    generation: Arc<AtomicU64>,
    _repaint_ctx: Box<egui::Context>,
    pub status: Status,
    speed_fast: bool,
    tex: Option<TextureHandle>,
    /// Software path: a frame of the current file is in `tex`.
    sw_has_frame: bool,
    /// GPU path: (w, h) the texture was allocated at.
    size: (u32, u32),
    /// A load was sent and mpv hasn't started that file yet.
    awaiting_start: bool,
}

// The raw handles are only used under mpv's own thread-safety guarantees.
unsafe impl Send for Player {}

impl Player {
    /// `gl`: the app's OpenGL context when running on the GL renderer (GPU path).
    pub fn new(ctx: &egui::Context, muted: bool, gl: Option<Arc<glow::Context>>) -> Result<Player, String> {
        let api = api()?;
        let mute = if muted { "yes" } else { "no" };
        // GPU path decodes on the GPU and keeps frames there; the sw path needs frames in RAM anyway.
        let hwdec = if gl.is_some() { "auto-safe" } else { "auto-copy" };
        let mut opts = vec![("hwdec", hwdec), ("loop-file", "inf"), ("mute", mute), ("demuxer-max-bytes", "64MiB")];
        let debug = std::env::var_os("FOTOSWIPE_DEBUG").is_some();
        if debug {
            opts.extend([("terminal", "yes"), ("msg-level", "all=v")]);
        }
        let handle = api.new_handle(&opts)?;
        unsafe {
            let repaint_ctx = Box::new(ctx.clone());
            (api.set_wakeup_callback)(handle, Some(on_wakeup), &*repaint_ctx as *const egui::Context as *mut c_void);
            for (id, name, fmt) in [
                (1, "dwidth", FORMAT_INT64),
                (2, "dheight", FORMAT_INT64),
                (3, "duration", FORMAT_DOUBLE),
                (4, "time-pos", FORMAT_DOUBLE),
                (5, "pause", FORMAT_FLAG),
            ] {
                let n = CString::new(name).unwrap();
                (api.observe_property)(handle, id, n.as_ptr(), fmt);
            }
            let generation = Arc::new(AtomicU64::new(0));

            let gl_backend = gl.and_then(|gl| {
                let fbo = gl.create_framebuffer().ok()?;
                let shared = Arc::new(GlShared {
                    api: api.clone(),
                    handle,
                    gl,
                    repaint: ctx.clone(),
                    dirty: AtomicBool::new(true),
                    rendered_gen: AtomicU64::new(u64::MAX),
                    state: Mutex::new(GlState { render: std::ptr::null_mut(), fbo: Some(fbo), failed: false }),
                });
                if shared.create() {
                    Some(shared)
                } else {
                    let mut st = shared.state.lock().unwrap();
                    if let Some(f) = st.fbo.take() {
                        shared.gl.delete_framebuffer(f);
                    }
                    None
                }
            });
            let backend = match gl_backend {
                Some(shared) => Backend::Gl(shared),
                // No usable GL renderer: mpv's software path still works.
                None => match Self::sw_backend(&api, handle, ctx, &generation) {
                    Ok(b) => b,
                    Err(e) => {
                        (api.set_wakeup_callback)(handle, None, std::ptr::null_mut());
                        (api.terminate_destroy)(handle);
                        return Err(e);
                    }
                },
            };

            Ok(Player {
                api,
                handle,
                backend,
                generation,
                _repaint_ctx: repaint_ctx,
                status: Status::default(),
                speed_fast: false,
                tex: None,
                sw_has_frame: false,
                size: (0, 0),
                awaiting_start: false,
            })
        }
    }

    unsafe fn sw_backend(api: &Arc<Api>, handle: Handle, ctx: &egui::Context, generation: &Arc<AtomicU64>) -> Result<Backend, String> {
        unsafe {
            let mut sw = *b"sw\0";
            let mut params = [
                RenderParam { kind: RENDER_PARAM_API_TYPE, data: sw.as_mut_ptr() as *mut c_void },
                RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
            ];
            let mut render: RenderCtx = std::ptr::null_mut();
            if (api.render_create)(&mut render, handle, params.as_mut_ptr()) < 0 {
                return Err("mpv render context failed".into());
            }
            let signal = Arc::new(Signal { pending: Mutex::new(false), cv: Condvar::new() });
            (api.render_set_update_callback)(render, Some(on_sw_update), Arc::as_ptr(&signal) as *mut c_void);
            let stop = Arc::new(AtomicBool::new(false));
            let target = Arc::new(AtomicU64::new(0));
            let (tx, rx) = bounded(2);
            let thread = {
                let (api, signal, stop, target, generation, ctx) =
                    (api.clone(), signal.clone(), stop.clone(), target.clone(), generation.clone(), ctx.clone());
                let r = Ptr(render);
                std::thread::Builder::new()
                    .name("mpv-render".into())
                    .spawn(move || {
                        let r = r;
                        sw_render_loop(api, r.0, signal, stop, target, generation, tx, ctx)
                    })
                    .map_err(|e| e.to_string())?
            };
            Ok(Backend::Sw { render, signal, stop, thread: Some(thread), target, frames: rx })
        }
    }

    // Never block the UI thread on mpv: everything the player sends is asynchronous.
    fn command(&self, args: &[&str]) {
        self.api.command_async(self.handle, args);
    }

    fn set(&self, prop: &str, value: &str) {
        self.api.command_async(self.handle, &["set", prop, value]);
    }

    pub fn load(&mut self, path: &Path, autoplay: bool, looping: bool) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        // Keep the last known size: mpv only reports a property when its value differs from
        // what it last reported, so a file the same size as the previous one may never send one.
        self.status = Status { width: self.status.width, height: self.status.height, paused: !autoplay, ..Status::default() };
        // Events of the file being replaced can still be queued; ignore them until this one starts.
        self.awaiting_start = true;
        self.speed_fast = false;
        self.sw_has_frame = false;
        // A fresh texture per file: a card flying away keeps showing its own last frame.
        self.tex = None;
        self.size = (0, 0);
        self.set("speed", "1");
        self.set_loop(looping);
        // Paused files still decode and show their first frame.
        self.set("pause", if autoplay { "no" } else { "yes" });
        self.command(&["loadfile", &path.to_string_lossy()]);
        self.drain_frames();
    }

    pub fn stop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.command(&["stop"]);
        self.status = Status { width: self.status.width, height: self.status.height, ..Status::default() };
        self.awaiting_start = false;
        self.sw_has_frame = false;
        self.drain_frames();
    }

    fn drain_frames(&self) {
        if let Backend::Sw { frames, .. } = &self.backend {
            while frames.try_recv().is_ok() {}
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.status.paused = paused;
        self.set("pause", if paused { "yes" } else { "no" });
    }

    pub fn toggle_pause(&self) {
        self.command(&["cycle", "pause"]);
    }

    pub fn set_loop(&self, looping: bool) {
        self.set("loop-file", if looping { "inf" } else { "no" });
    }

    pub fn set_muted(&self, muted: bool) {
        self.set("mute", if muted { "yes" } else { "no" });
    }

    pub fn seek_relative(&self, secs: f64) {
        self.command(&["seek", &secs.to_string(), "relative", "exact"]);
    }

    pub fn seek_fraction(&self, f: f64) {
        self.command(&["seek", &(f.clamp(0.0, 1.0) * 100.0).to_string(), "absolute-percent", "keyframes"]);
    }

    pub fn toggle_speed(&mut self) -> bool {
        self.speed_fast = !self.speed_fast;
        self.set("speed", if self.speed_fast { "2" } else { "1" });
        self.speed_fast
    }

    /// Drain mpv events into `status`.
    pub fn pump(&mut self) {
        loop {
            let ev = unsafe { &*(self.api.wait_event)(self.handle, 0.0) };
            match ev.event_id {
                0 => break,
                EVENT_SHUTDOWN => break,
                EVENT_START_FILE => {
                    self.awaiting_start = false;
                    self.status.loaded = false;
                    self.status.ended = false;
                }
                // No mpv_get_property here: it waits for mpv's core, and the core can be waiting
                // for this (UI) thread to render a frame, which stalls both for up to 200 ms.
                // Size changes arrive as property events; an unchanged size keeps the old value.
                EVENT_FILE_LOADED if !self.awaiting_start => self.status.loaded = true,
                EVENT_END_FILE if !self.awaiting_start => self.status.ended = true,
                EVENT_PROPERTY_CHANGE if !ev.data.is_null() => unsafe {
                    let p = &*(ev.data as *const EventProperty);
                    if p.data.is_null() {
                        continue;
                    }
                    let name = CStr::from_ptr(p.name).to_str().unwrap_or("");
                    // Our own pause/size bookkeeping covers the gap; the old file's values would be wrong.
                    if self.awaiting_start {
                        continue;
                    }
                    match (name, p.format) {
                        ("dwidth", FORMAT_INT64) => self.status.width = *(p.data as *const i64),
                        ("dheight", FORMAT_INT64) => self.status.height = *(p.data as *const i64),
                        ("duration", FORMAT_DOUBLE) => self.status.duration = *(p.data as *const f64),
                        ("time-pos", FORMAT_DOUBLE) => self.status.position = *(p.data as *const f64),
                        ("pause", FORMAT_FLAG) => self.status.paused = *(p.data as *const c_int) != 0,
                        _ => {}
                    }
                },
                _ => {}
            }
        }
    }

    /// Bring the texture up to date for this frame. `target` is the on-screen card size in
    /// pixels. On the GPU path this queues a paint callback on `painter`, which must come before
    /// anything that draws the texture.
    pub fn prepare(&mut self, ctx: &egui::Context, painter: &egui::Painter, target: Option<(u32, u32)>) {
        let Some(target) = target else { return };
        let (w, h) = ((target.0 / 16 * 16).max(16), target.1.max(1));
        match &self.backend {
            Backend::Sw { target: t, frames, .. } => {
                t.store(((w as u64) << 32) | h as u64, Ordering::Relaxed);
                let gen_now = self.generation.load(Ordering::SeqCst);
                let mut latest = None;
                while let Ok(f) = frames.try_recv() {
                    if f.generation == gen_now {
                        latest = Some(f.image);
                    }
                }
                if let Some(img) = latest.filter(|_| self.status.loaded) {
                    match &mut self.tex {
                        Some(t) if t.resolution() == img.resolution() => t.set(img, TextureOptions::LINEAR),
                        _ => self.tex = Some(ctx.load_texture("video", img, TextureOptions::LINEAR)),
                    }
                    self.sw_has_frame = true;
                }
            }
            Backend::Gl(shared) => {
                let mut force = false;
                if self.size != (w, h) || self.tex.is_none() {
                    let img = ColorImage::filled([w as usize, h as usize], Color32::BLACK);
                    self.tex = Some(ctx.load_texture("video-gpu", img, TextureOptions::LINEAR));
                    self.size = (w, h);
                    force = true;
                }
                // Cleared by the callback itself: if egui discards this pass's shapes, the next
                // frame queues it again instead of losing mpv's frame (which would stall playback).
                if shared.dirty.load(Ordering::SeqCst) || force {
                    let shared = shared.clone();
                    let tex = self.tex.as_ref().unwrap().id();
                    let gen_now = self.generation.load(Ordering::SeqCst);
                    let (wi, hi) = (w as i32, h as i32);
                    let cb = eframe::egui_glow::CallbackFn::new(move |_info, p| shared.paint(p, tex, wi, hi, gen_now, force));
                    // The callback's own rect only needs to be visible; mpv sets its own viewport.
                    let r = egui::Rect::from_min_size(painter.clip_rect().min, egui::vec2(1.0, 1.0));
                    painter.add(egui::PaintCallback { rect: r, callback: Arc::new(cb) });
                }
            }
        }
    }

    /// The current file's latest frame, once one exists.
    pub fn texture(&self) -> Option<&TextureHandle> {
        let ready = match &self.backend {
            Backend::Sw { .. } => self.sw_has_frame,
            Backend::Gl(s) => s.rendered_gen.load(Ordering::SeqCst) == self.generation.load(Ordering::SeqCst) && self.status.loaded,
        };
        self.tex.as_ref().filter(|_| ready)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            match &mut self.backend {
                Backend::Sw { render, signal, stop, thread, frames, .. } => {
                    stop.store(true, Ordering::SeqCst);
                    *signal.pending.lock().unwrap() = true;
                    signal.cv.notify_one();
                    while frames.try_recv().is_ok() {}
                    if let Some(t) = thread.take() {
                        let _ = t.join();
                    }
                    (self.api.render_free)(*render);
                }
                Backend::Gl(shared) => {
                    // Dropped on the UI thread, where the GL context is current.
                    let mut st = shared.state.lock().unwrap();
                    if !st.render.is_null() {
                        (self.api.render_free)(st.render);
                        st.render = std::ptr::null_mut();
                    }
                    if let Some(fbo) = st.fbo.take() {
                        shared.gl.delete_framebuffer(fbo);
                    }
                    st.failed = true;
                }
            }
            (self.api.set_wakeup_callback)(self.handle, None, std::ptr::null_mut());
            (self.api.terminate_destroy)(self.handle);
        }
    }
}

/// 64-byte aligned pixel buffer for mpv's SIMD paths.
struct AlignedBuf {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(len.max(64), 64).unwrap();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        AlignedBuf { ptr, layout }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.ptr, self.layout) }
    }
}

/// Render the current frame with the sw renderer into an image of exactly w×h.
unsafe fn sw_render(api: &Api, render: RenderCtx, buf: &mut Option<(AlignedBuf, usize)>, w: usize, h: usize) -> Option<ColorImage> {
    let stride = w * 4;
    let len = stride * h;
    if buf.as_ref().is_none_or(|(_, l)| *l != len) {
        *buf = Some((AlignedBuf::new(len), len));
    }
    let ptr = buf.as_ref().unwrap().0.ptr;
    let mut size = [w as c_int, h as c_int];
    let mut fmt = *b"rgb0\0";
    let mut stride_v: usize = stride;
    let mut params = [
        RenderParam { kind: RENDER_PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
        RenderParam { kind: RENDER_PARAM_SW_FORMAT, data: fmt.as_mut_ptr() as *mut c_void },
        RenderParam { kind: RENDER_PARAM_SW_STRIDE, data: &mut stride_v as *mut usize as *mut c_void },
        RenderParam { kind: RENDER_PARAM_SW_POINTER, data: ptr as *mut c_void },
        RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
    ];
    unsafe {
        if (api.render_render)(render, params.as_mut_ptr()) < 0 {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, len);
        let pixels: Vec<Color32> = bytes.chunks_exact(4).map(|p| Color32::from_rgb(p[0], p[1], p[2])).collect();
        Some(ColorImage::new([w, h], pixels))
    }
}

#[allow(clippy::too_many_arguments)]
fn sw_render_loop(
    api: Arc<Api>,
    render: RenderCtx,
    signal: Arc<Signal>,
    stop: Arc<AtomicBool>,
    target: Arc<AtomicU64>,
    generation: Arc<AtomicU64>,
    tx: Sender<Frame>,
    ctx: egui::Context,
) {
    let mut buf: Option<(AlignedBuf, usize)> = None;
    loop {
        {
            let mut pending = signal.pending.lock().unwrap();
            while !*pending {
                pending = signal.cv.wait(pending).unwrap();
            }
            *pending = false;
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let flags = unsafe { (api.render_update)(render) };
        if flags & RENDER_UPDATE_FRAME == 0 {
            continue;
        }
        let packed = target.load(Ordering::Relaxed);
        let (w, h) = ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize);
        if w == 0 || h == 0 {
            continue;
        }
        let gen_at_render = generation.load(Ordering::SeqCst);
        let Some(image) = (unsafe { sw_render(&api, render, &mut buf, w, h) }) else { continue };
        // Never block on a slow UI: drop the frame if the queue is full.
        let _ = tx.try_send(Frame { image, generation: gen_at_render });
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// Still images (HEIC/AVIF without the Windows codec)
// ---------------------------------------------------------------------------

/// A headless mpv instance per decoder thread, used to decode stills that WIC can't
/// (HEIC without Microsoft's paid HEVC extension, AVIF, ...). FFmpeg handles tiled HEIC fine.
struct StillDecoder {
    api: Arc<Api>,
    handle: Handle,
    render: RenderCtx,
    buf: Option<(AlignedBuf, usize)>,
}

impl StillDecoder {
    fn new() -> Result<Self, String> {
        let api = api()?;
        let handle = api.new_handle(&[("hwdec", "no"), ("ao", "null"), ("audio", "no"), ("pause", "yes")])?;
        unsafe {
            let mut sw = *b"sw\0";
            let mut params = [
                RenderParam { kind: RENDER_PARAM_API_TYPE, data: sw.as_mut_ptr() as *mut c_void },
                RenderParam { kind: RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
            ];
            let mut render: RenderCtx = std::ptr::null_mut();
            if (api.render_create)(&mut render, handle, params.as_mut_ptr()) < 0 {
                (api.terminate_destroy)(handle);
                return Err("mpv render context failed".into());
            }
            Ok(StillDecoder { api, handle, render, buf: None })
        }
    }

    fn decode(&mut self, path: &Path, max: (u32, u32)) -> Result<(ColorImage, u32, u32), String> {
        let api = self.api.clone();
        api.command(self.handle, &["loadfile", &path.to_string_lossy()]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let result = (|| unsafe {
            loop {
                let ev = &*(api.wait_event)(self.handle, 0.25);
                match ev.event_id {
                    EVENT_FILE_LOADED => break,
                    EVENT_END_FILE => return Err("Can't decode this file".to_string()),
                    _ => {}
                }
                if std::time::Instant::now() > deadline {
                    return Err("Timed out decoding".into());
                }
            }
            loop {
                let ready = (api.render_update)(self.render) & RENDER_UPDATE_FRAME != 0;
                let (w, h) = (api.get_i64(self.handle, "dwidth").unwrap_or(0), api.get_i64(self.handle, "dheight").unwrap_or(0));
                if ready && w > 0 && h > 0 {
                    let (tw, _) = crate::decode::fit(w as u32, h as u32, max.0, max.1);
                    let tw = (tw / 16 * 16).max(16);
                    let th = ((tw as f64 * h as f64 / w as f64).round() as u32).max(1);
                    let img = sw_render(&api, self.render, &mut self.buf, tw as usize, th as usize).ok_or("Render failed")?;
                    return Ok((img, w as u32, h as u32));
                }
                if std::time::Instant::now() > deadline {
                    return Err("Timed out decoding".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })();
        api.command(self.handle, &["stop"]);
        // Drain the events from stop so the next decode starts clean.
        unsafe { while (*(api.wait_event)(self.handle, 0.0)).event_id != 0 {} }
        result
    }
}

impl Drop for StillDecoder {
    fn drop(&mut self) {
        unsafe {
            (self.api.render_free)(self.render);
            (self.api.terminate_destroy)(self.handle);
        }
    }
}

/// Decode a still image with libmpv, fitted within `max`. Returns (image, source w, source h).
pub fn decode_still(path: &Path, max: (u32, u32)) -> Result<(ColorImage, u32, u32), String> {
    thread_local! {
        static DECODER: std::cell::RefCell<Option<Result<StillDecoder, String>>> = const { std::cell::RefCell::new(None) };
    }
    DECODER.with(|d| {
        let mut d = d.borrow_mut();
        match d.get_or_insert_with(StillDecoder::new) {
            Ok(dec) => dec.decode(path, max),
            Err(e) => Err(e.clone()),
        }
    })
}
