//! The settings panel: a modal with grouped rows of segmented controls and switches.

use egui::{Align, Align2, Color32, Context, FontFamily, FontId, Id, Layout, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::media::{FAVORITES_DIR, SortOrder};
use crate::session::{FavoritesMode, Motion, Settings, SwipeDistance, ThemePref};
use crate::theme::pal;

/// Side effects the app must apply beyond saving the settings.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Close,
    Changed,
    Resort,
    LoopChanged,
    MutedChanged,
    ResetFolder,
    /// Add (true) or remove the Explorer right-click entry.
    Explorer(bool),
    OpenStats,
    /// Held, then confirmed: delete every bit of app data.
    ClearData,
}

/// How long "Clear app data" must be held.
const HOLD_SECS: f32 = 1.4;

#[derive(Default)]
pub struct State {
    confirm_reset: bool,
    /// Explorer integration state, read from the registry when the panel opens.
    explorer: Option<bool>,
    /// "Clear app data" hold progress, 0..1. Drains back when let go early.
    hold: f32,
    /// False after the hold completes, until the button is released.
    hold_armed: bool,
    /// The final confirmation, with what would be removed: (folders, bytes).
    confirm_clear: Option<(usize, u64)>,
}

pub fn show(ctx: &Context, settings: &mut Settings, folder: Option<&str>, state: &mut State) -> Vec<Event> {
    let mut events = Vec::new();
    let p = pal();
    let max_h = (ctx.content_rect().height() - 140.0).max(240.0);

    let frame = egui::Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.surface_hi))
        .corner_radius(16)
        .inner_margin(24);
    let modal = egui::Modal::new(Id::unique("settings")).frame(frame).backdrop_color(Color32::from_black_alpha(150)).show(ctx, |ui| {
        ui.set_width(500.0);
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);

        // Header
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Settings").font(bold(22.0)).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (rect, r) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::CLICK);
                ui.painter().circle_filled(rect.center(), 15.0, if r.hovered() { p.surface_hi } else { p.surface });
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, "✕", FontId::proportional(15.0), if r.hovered() { p.text } else { p.dim });
                close = r.clicked();
            });
        });
        ui.label(RichText::new("Changes apply right away and are saved automatically.").size(12.5).color(p.faint));
        ui.add_space(6.0);

        egui::ScrollArea::vertical().max_height(max_h).min_scrolled_height(max_h.min(600.0)).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(ui.available_width() - 8.0);
            let mut changed = false;

            section(ui, "Appearance");
            changed |= row(ui, "Theme", Some("Grey is a neutral surround for judging exposure and colour. System follows Windows."), |ui| {
                segmented(ui, "theme", &mut settings.theme, &[(ThemePref::Dark, "Dark"), (ThemePref::Grey, "Grey"), (ThemePref::Light, "Light"), (ThemePref::System, "System")])
            });
            changed |= row(ui, "Animations", Some("Off makes every swipe instant."), |ui| {
                segmented(ui, "motion", &mut settings.motion, &[(Motion::Smooth, "Smooth"), (Motion::Snappy, "Snappy"), (Motion::Off, "Off")])
            });
            changed |= row(ui, "Photo info", Some("Name, date, size and camera under each photo (I)."), |ui| toggle(ui, "info", &mut settings.show_info));
            changed |= row(ui, "Pace and time left", Some("Swipes per minute and an estimate in the top bar."), |ui| {
                toggle(ui, "pace", &mut settings.show_pace)
            });

            section(ui, "Swiping");
            changed |= row(ui, "Swipe distance", Some("How far you drag before a swipe counts. Quick flicks always count."), |ui| {
                segmented(ui, "distance", &mut settings.swipe_distance, &[(SwipeDistance::Short, "Short"), (SwipeDistance::Medium, "Medium"), (SwipeDistance::Long, "Long")])
            });
            let sort_before = settings.sort;
            changed |= row(ui, "Order", Some("Newest and oldest use the date taken, or the file date when a photo has none."), |ui| {
                segmented(ui, "sort", &mut settings.sort, &[(SortOrder::Name, "Name"), (SortOrder::Newest, "Newest"), (SortOrder::Oldest, "Oldest"), (SortOrder::Largest, "Largest")])
            });
            if settings.sort != sort_before {
                events.push(Event::Resort);
            }
            changed |= row(ui, "Include subfolders", Some("Default for folders you open."), |ui| toggle(ui, "recursive", &mut settings.recursive));

            section(ui, "Smart help");
            changed |= row(ui, "Similar photos", Some("Badge bursts and near-duplicates, and compare them side by side (G)."), |ui| {
                toggle(ui, "similar", &mut settings.show_similar)
            });
            changed |= row(ui, "Flag blurry photos", Some("A small badge on photos that look out of focus."), |ui| {
                toggle(ui, "blurry", &mut settings.flag_blurry)
            });

            section(ui, "Video");
            changed |= row(ui, "Autoplay", Some("Start playing as soon as a video comes up."), |ui| toggle(ui, "autoplay", &mut settings.autoplay));
            if row(ui, "Loop", None, |ui| toggle(ui, "loop", &mut settings.loop_video)) {
                changed = true;
                events.push(Event::LoopChanged);
            }
            if row(ui, "Start muted", Some("Toggle any time with M."), |ui| toggle(ui, "muted", &mut settings.muted)) {
                changed = true;
                events.push(Event::MutedChanged);
            }

            section(ui, "Favorites");
            let desc = format!("What happens to ★ favorites when you apply. Folder: “{FAVORITES_DIR}”.");
            changed |= row(ui, "On apply", Some(&desc), |ui| {
                segmented(ui, "favorites", &mut settings.favorites, &[(FavoritesMode::Copy, "Copy"), (FavoritesMode::Move, "Move"), (FavoritesMode::KeepOnly, "Just keep")])
            });

            if let Some(name) = folder {
                section(ui, "This folder");
                let desc = format!("Clears every decision for “{name}”. No files are touched.");
                row(ui, "Start over", Some(&desc), |ui| {
                    let label = if state.confirm_reset { "Click again to confirm" } else { "Forget progress" };
                    let g = ui.painter().layout_no_wrap(label.into(), FontId::proportional(13.0), p.delete);
                    let (rect, r) = ui.allocate_exact_size(vec2(g.size().x + 28.0, 30.0), Sense::CLICK);
                    let fill = if state.confirm_reset { p.delete } else if r.hovered() { p.surface_hi } else { p.surface };
                    ui.painter().rect_filled(rect, 15.0, fill);
                    ui.painter().rect_stroke(rect, 15.0, Stroke::new(1.0, p.delete), StrokeKind::Inside);
                    let color = if state.confirm_reset { Color32::WHITE } else { p.delete };
                    ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(13.0), color);
                    if r.clicked() {
                        if state.confirm_reset {
                            events.push(Event::ResetFolder);
                            state.confirm_reset = false;
                        } else {
                            state.confirm_reset = true;
                        }
                    }
                    false
                });
            }

            section(ui, "Your data");
            if row(ui, "Statistics", Some("Space freed, files checked, streaks and more, across every folder."), |ui| {
                button(ui, "Open", p.surface_hi, p.text, 30.0)
            }) {
                events.push(Event::OpenStats);
            }
            let desc = "Forgets progress in every folder, your statistics, cached thumbnails and settings. Your files are not touched.";
            row(ui, "Clear app data", Some(desc), |ui| {
                if hold_button(ui, state) {
                    state.confirm_clear = Some(crate::stats::data_summary());
                }
                false
            });

            section(ui, "Windows");
            let installed = *state.explorer.get_or_insert_with(crate::explorer::is_installed);
            let mut on = installed;
            if row(ui, "Explorer menu", Some("Adds “Open with FotoSwipe” when you right-click a folder. On Windows 11 it's under “Show more options”."), |ui| {
                toggle(ui, "explorer", &mut on)
            }) {
                state.explorer = Some(on);
                events.push(Event::Explorer(on));
            }

            section(ui, "Keyboard shortcuts");
            egui::Grid::new("shortcuts").num_columns(2).spacing(vec2(28.0, 6.0)).show(ui, |ui| {
                for (keys, what) in [
                    ("→  or  D", "Keep"),
                    ("←  or  A", "Delete"),
                    ("↑  or  W", "Favorite"),
                    ("↓  or  S", "Decide later"),
                    ("Ctrl+Z  or  Backspace", "Undo"),
                    ("Enter", "Review and apply"),
                    ("G", "Compare similar photos"),
                    ("Hold L  or  hold the card", "Play a Live Photo"),
                    ("Space", "Play / pause video"),
                    ("M", "Mute"),
                    (",  and  .", "Seek 5 seconds"),
                    ("Shift+→", "2× playback"),
                    ("Hold Z, wheel, double-click", "Zoom"),
                    ("I", "Photo info"),
                    ("F  or  F11", "Fullscreen"),
                ] {
                    ui.label(RichText::new(keys).size(13.0).color(p.text));
                    ui.label(RichText::new(what).size(13.0).color(p.dim));
                    ui.end_row();
                }
            });
            ui.add_space(8.0);

            if changed {
                events.push(Event::Changed);
            }
        });
        close
    });

    if let Some((folders, bytes)) = state.confirm_clear {
        match confirm_clear(ctx, folders, bytes, folder.is_some()) {
            Some(true) => {
                state.confirm_clear = None;
                events.push(Event::ClearData);
            }
            Some(false) => state.confirm_clear = None,
            None => {}
        }
        // The settings panel underneath must not close along with the popup.
        return events;
    }

    if modal.inner || modal.should_close() {
        state.confirm_reset = false;
        state.explorer = None;
        events.push(Event::Close);
    }
    events
}

/// A button that only fires after being held for `HOLD_SECS`, filling up as it's held.
fn hold_button(ui: &mut Ui, state: &mut State) -> bool {
    let p = pal();
    let (rect, r) = ui.allocate_exact_size(vec2(170.0, 32.0), Sense::click_and_drag());
    let dt = ui.ctx().input(|i| i.stable_dt).min(0.05);
    let down = r.is_pointer_button_down_on();
    if !down {
        state.hold_armed = true;
    }
    let holding = down && state.hold_armed;
    state.hold = if holding { state.hold + dt / HOLD_SECS } else { state.hold - dt / 0.35 }.clamp(0.0, 1.0);
    let mut fired = false;
    if holding && state.hold >= 1.0 {
        fired = true;
        state.hold_armed = false;
        state.hold = 0.0;
    }
    if holding || state.hold > 0.0 {
        ui.ctx().request_repaint();
    }

    let painter = ui.painter();
    let radius = rect.height() / 2.0;
    painter.rect_filled(rect, radius, if r.hovered() || holding { p.surface_hi } else { p.surface });
    // Smoothstep: starts gently, so a quick click barely shows, then fills with intent.
    let f = state.hold * state.hold * (3.0 - 2.0 * state.hold);
    let fill = Rect::from_min_size(rect.min, vec2(rect.width() * f, rect.height()));
    let clipped = painter.with_clip_rect(fill.intersect(painter.clip_rect()));
    clipped.rect_filled(rect, radius, p.delete);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, p.delete), StrokeKind::Inside);
    let label = if holding { "Keep holding…" } else { "Hold to clear" };
    let font = FontId::proportional(13.0);
    painter.text(rect.center(), Align2::CENTER_CENTER, label, font.clone(), p.delete);
    // The same label in white over the filled part, so it stays readable as the bar passes.
    clipped.text(rect.center(), Align2::CENTER_CENTER, label, font, Color32::WHITE);
    if r.hovered() && !holding {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    fired
}

fn button(ui: &mut Ui, label: &str, fill: Color32, text: Color32, h: f32) -> bool {
    let font = FontId::proportional(13.5);
    let g = ui.painter().layout_no_wrap(label.into(), font, text);
    let (rect, r) = ui.allocate_exact_size(vec2(g.size().x + 32.0, h), Sense::CLICK);
    let fill = if r.hovered() { fill.gamma_multiply(1.18) } else { fill };
    ui.painter().rect_filled(rect, h / 2.0, fill);
    ui.painter().galley(rect.center() - g.size() / 2.0, g, text);
    r.clicked()
}

/// The last word before wiping. Some(true) = clear, Some(false) = cancel, None = still open.
fn confirm_clear(ctx: &Context, folders: usize, bytes: u64, folder_open: bool) -> Option<bool> {
    let p = pal();
    let frame = egui::Frame::new().fill(p.surface).stroke(Stroke::new(1.0, p.surface_hi)).corner_radius(16).inner_margin(26);
    let m = egui::Modal::new(Id::unique("confirm-clear")).frame(frame).backdrop_color(Color32::from_black_alpha(110)).show(ctx, |ui| {
        ui.set_width(400.0);
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        let (icon, _) = ui.allocate_exact_size(vec2(400.0, 56.0), Sense::hover());
        let c = pos2(icon.left() + 26.0, icon.center().y);
        ui.painter().circle_filled(c, 26.0, p.delete.gamma_multiply(0.18));
        ui.painter().text(c, Align2::CENTER_CENTER, "!", bold(26.0), p.delete);
        ui.add_space(4.0);
        ui.label(RichText::new("Clear all app data?").font(bold(20.0)).color(p.text));
        ui.add_space(2.0);
        ui.label(RichText::new("FotoSwipe will forget:").size(13.5).color(p.dim));
        let size = crate::media::human_size(bytes);
        for line in [
            format!("•  Progress and undo history in {folders} {}", if folders == 1 { "folder" } else { "folders" }),
            "•  Your statistics".to_string(),
            format!("•  Cached thumbnails and photo analysis ({size} in all)"),
            "•  Your settings and recent folders".to_string(),
        ] {
            ui.label(RichText::new(line).size(13.5).color(p.text));
        }
        ui.add_space(4.0);
        let note = if folder_open { "The open folder will be closed. " } else { "" };
        ui.label(RichText::new(format!("{note}Your photos and other files stay exactly where they are. This can't be undone.")).size(12.5).color(p.faint));
        ui.add_space(14.0);
        let mut out = None;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if button(ui, "Clear everything", p.delete, Color32::WHITE, 36.0) {
                out = Some(true);
            }
            if button(ui, "Cancel", p.surface_hi, p.text, 36.0) {
                out = Some(false);
            }
        });
        out
    });
    m.inner.or(m.should_close().then_some(false))
}

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(16.0);
    ui.label(RichText::new(title.to_uppercase()).font(bold(11.5)).color(pal().faint));
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment([rect.left_center(), rect.right_center()], Stroke::new(1.0, pal().surface_hi));
    ui.add_space(4.0);
}

/// Title and description on the left, the control right-aligned.
fn row(ui: &mut Ui, title: &str, desc: Option<&str>, control: impl FnOnce(&mut Ui) -> bool) -> bool {
    let p = pal();
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(220.0);
            ui.label(RichText::new(title).size(14.5).color(p.text));
            if let Some(d) = desc {
                ui.label(RichText::new(d).size(12.0).color(p.faint));
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            changed = control(ui);
        });
    });
    ui.add_space(8.0);
    changed
}

pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, salt: &str, value: &mut T, options: &[(T, &str)]) -> bool {
    let p = pal();
    let font = FontId::proportional(13.0);
    let (pad, h) = (11.0, 30.0);
    let galleys: Vec<_> = options.iter().map(|(_, l)| ui.painter().layout_no_wrap(l.to_string(), font.clone(), p.text)).collect();
    let w: f32 = galleys.iter().map(|g| g.size().x + pad * 2.0).sum::<f32>() + 6.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, h / 2.0, p.surface_hi);
    let mut x = rect.left() + 3.0;
    let mut changed = false;
    for ((v, label), g) in options.iter().zip(galleys) {
        let seg = egui::Rect::from_min_size(pos2(x, rect.top() + 3.0), vec2(g.size().x + pad * 2.0, h - 6.0));
        x += seg.width();
        let r = ui.interact(seg, Id::unique(("seg", salt, *label)), Sense::CLICK);
        let selected = *value == *v;
        if selected {
            painter.rect_filled(seg, (h - 6.0) / 2.0, p.accent);
        } else if r.hovered() {
            painter.rect_filled(seg, (h - 6.0) / 2.0, p.surface);
        }
        let color = if selected { Color32::WHITE } else if r.hovered() { p.text } else { p.dim };
        painter.galley(seg.center() - g.size() / 2.0, g, color);
        if r.clicked() && !selected {
            *value = *v;
            changed = true;
        }
    }
    changed
}

pub fn toggle(ui: &mut Ui, salt: &str, value: &mut bool) -> bool {
    let p = pal();
    let (rect, r) = ui.allocate_exact_size(vec2(42.0, 24.0), Sense::CLICK);
    let mut changed = false;
    if r.clicked() {
        *value = !*value;
        changed = true;
    }
    let t = ui.ctx().animate_bool_with_time(Id::unique(("toggle", salt)), *value, 0.12);
    let track = if *value { p.accent } else { p.surface_hi };
    ui.painter().rect_filled(rect, 12.0, track);
    let x = egui::lerp(rect.left() + 12.0..=rect.right() - 12.0, t);
    ui.painter().circle_filled(pos2(x, rect.center().y), 9.0, if *value || !p.light { Color32::WHITE } else { p.bg });
    changed
}
