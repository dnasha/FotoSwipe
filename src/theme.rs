//! Runtime color palette and the few preferences that painting code reads directly
//! (kept global so drawing helpers don't need settings threaded through every call).

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use egui::Color32;

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub surface_hi: Color32,
    /// Fixed bars (review footer).
    pub panel: Color32,
    pub text: Color32,
    pub dim: Color32,
    pub faint: Color32,
    pub keep: Color32,
    pub delete: Color32,
    pub favorite: Color32,
    pub skip: Color32,
    pub accent: Color32,
    pub light: bool,
}

pub const DARK: Palette = Palette {
    bg: Color32::from_rgb(14, 15, 18),
    surface: Color32::from_rgb(27, 29, 34),
    surface_hi: Color32::from_rgb(38, 41, 48),
    panel: Color32::from_rgb(19, 20, 24),
    text: Color32::from_rgb(232, 234, 238),
    dim: Color32::from_rgb(132, 138, 150),
    faint: Color32::from_rgb(78, 83, 94),
    keep: Color32::from_rgb(52, 211, 130),
    delete: Color32::from_rgb(255, 77, 94),
    favorite: Color32::from_rgb(77, 163, 255),
    skip: Color32::from_rgb(170, 160, 120),
    accent: Color32::from_rgb(255, 120, 90),
    light: false,
};

pub const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(244, 244, 246),
    surface: Color32::from_rgb(255, 255, 255),
    surface_hi: Color32::from_rgb(228, 230, 235),
    panel: Color32::from_rgb(236, 237, 240),
    text: Color32::from_rgb(24, 26, 31),
    dim: Color32::from_rgb(88, 94, 106),
    faint: Color32::from_rgb(146, 151, 162),
    keep: Color32::from_rgb(22, 163, 94),
    delete: Color32::from_rgb(226, 46, 66),
    favorite: Color32::from_rgb(29, 117, 228),
    skip: Color32::from_rgb(150, 122, 36),
    accent: Color32::from_rgb(240, 96, 62),
    light: true,
};

/// Neutral mid-grey surround (no colour cast anywhere around the photo), like Lightroom's
/// medium grey background: photos read neither brighter (dark theme) nor darker (light theme).
pub const GREY: Palette = Palette {
    bg: Color32::from_rgb(92, 92, 92),
    surface: Color32::from_rgb(106, 106, 106),
    surface_hi: Color32::from_rgb(122, 122, 122),
    panel: Color32::from_rgb(84, 84, 84),
    text: Color32::from_rgb(240, 240, 240),
    dim: Color32::from_rgb(205, 205, 205),
    faint: Color32::from_rgb(170, 170, 170),
    keep: Color32::from_rgb(70, 225, 145),
    delete: Color32::from_rgb(255, 105, 118),
    favorite: Color32::from_rgb(120, 190, 255),
    skip: Color32::from_rgb(225, 210, 150),
    accent: Color32::from_rgb(255, 135, 105),
    light: false,
};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Dark = 0,
    Grey = 1,
    Light = 2,
}

static MODE: AtomicU8 = AtomicU8::new(Mode::Dark as u8);
static ANIM_SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static SWIPE_FACTOR: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

pub fn pal() -> Palette {
    match MODE.load(Ordering::Relaxed) {
        1 => GREY,
        2 => LIGHT,
        _ => DARK,
    }
}

/// Returns true if the palette changed.
pub fn set_mode(mode: Mode) -> bool {
    MODE.swap(mode as u8, Ordering::Relaxed) != mode as u8
}

/// 1.0 = normal animation length, 0.0 = no animation.
pub fn anim_scale() -> f32 {
    f32::from_bits(ANIM_SCALE.load(Ordering::Relaxed))
}

pub fn set_anim_scale(s: f32) {
    ANIM_SCALE.store(s.to_bits(), Ordering::Relaxed);
}

/// Multiplier on the drag distance a swipe needs.
pub fn swipe_factor() -> f32 {
    f32::from_bits(SWIPE_FACTOR.load(Ordering::Relaxed))
}

pub fn set_swipe_factor(f: f32) {
    SWIPE_FACTOR.store(f.to_bits(), Ordering::Relaxed);
}

/// An animation's duration in seconds under the current motion setting (never zero).
pub fn dur(base: f32) -> f32 {
    (base * anim_scale()).max(0.0005)
}
