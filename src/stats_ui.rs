//! The statistics window: lifetime totals with gauges, a donut, an activity chart and tiles.
//! Everything counts up and grows in when the window opens.

use std::f32::consts::{FRAC_PI_2, TAU};

use egui::{Align2, Color32, Context, FontFamily, FontId, Id, Painter, Pos2, Rect, Sense, Shape, Stroke, Ui, pos2, vec2};

use crate::media::human_size;
use crate::stats::{self, KINDS, Stats};
use crate::theme::pal;

const W: f32 = 734.0;
/// Content width inside the scroll area, leaving room for its scrollbar.
const CW: f32 = W - 14.0;
const GAP: f32 = 12.0;
const GROW_SECS: f64 = 1.2;

#[derive(Default)]
pub struct State {
    opened: f64,
    stats: Option<Stats>,
}

impl State {
    /// Take a fresh snapshot and restart the grow-in animation.
    pub fn open(&mut self, ctx: &Context) {
        stats::save();
        self.stats = Some(stats::snapshot());
        self.opened = ctx.input(|i| i.time);
    }
}

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

fn body(size: f32) -> FontId {
    FontId::proportional(size)
}

fn ease(t: f64) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0) as f32).powi(3)
}

fn num(n: u64) -> String {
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

fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", num(n), if n == 1 { one } else { many })
}

/// Something relatable for an amount of freed space.
fn comparison(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes == 0 {
        "Mark files for deletion and apply to free space".into()
    } else if b < 50e9 {
        format!("About {} phone photos' worth", num((b / 3.5e6).round().max(1.0) as u64))
    } else {
        format!("About {:.0} DVDs' worth", b / 4.7e9)
    }
}

/// The next round number to aim for, so the gauge always has somewhere to go.
fn milestone(bytes: u64) -> u64 {
    const STEPS: [u64; 9] = [100 << 20, 1 << 30, 5 << 30, 10 << 30, 50 << 30, 100 << 30, 500 << 30, 1 << 40, 10 << 40];
    STEPS.into_iter().find(|&m| m > bytes).unwrap_or(bytes.next_power_of_two())
}

fn kind_color(k: usize) -> Color32 {
    let p = pal();
    match k {
        0 => p.accent,
        1 => p.favorite,
        2 => Color32::from_rgb(168, 120, 232),
        3 => p.keep,
        _ => p.dim,
    }
}

/// An arc from angle `a0` to `a1` (radians, 0 = right, clockwise on screen).
fn arc(p: &Painter, c: Pos2, r: f32, a0: f32, a1: f32, width: f32, color: Color32) {
    if a1 - a0 < 0.002 {
        return;
    }
    let n = ((a1 - a0) * r / 2.5).ceil().max(2.0) as usize;
    let pts: Vec<Pos2> = (0..=n).map(|i| {
        let a = a0 + (a1 - a0) * i as f32 / n as f32;
        c + vec2(a.cos(), a.sin()) * r
    }).collect();
    p.add(Shape::line(pts, Stroke::new(width, color)));
}

fn tile(ui: &mut Ui, size: egui::Vec2) -> (Rect, Painter, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(rect, 14.0, pal().bg);
    (rect, p, resp)
}

fn caption(p: &Painter, rect: Rect, text: &str) {
    p.text(rect.left_top() + vec2(18.0, 16.0), Align2::LEFT_TOP, text.to_uppercase(), bold(11.0), pal().faint);
}

/// Returns true when the window should close.
pub fn show(ctx: &Context, state: &mut State) -> bool {
    let p = pal();
    let s = state.stats.clone().unwrap_or_default();
    let age = ctx.input(|i| i.time) - state.opened;
    let t = ease(age / GROW_SECS);
    if age < GROW_SECS + 0.8 {
        ctx.request_repaint();
    }
    let max_h = (ctx.content_rect().height() - 150.0).max(260.0);

    let frame = egui::Frame::new().fill(p.surface).stroke(Stroke::new(1.0, p.surface_hi)).corner_radius(16).inner_margin(24);
    let modal = egui::Modal::new(Id::unique("stats")).frame(frame).backdrop_color(Color32::from_black_alpha(150)).show(ctx, |ui| {
        ui.set_width(W);
        ui.spacing_mut().item_spacing = vec2(GAP, GAP);

        // Header
        let mut close = false;
        let (head, _) = ui.allocate_exact_size(vec2(W, 50.0), Sense::hover());
        let hp = ui.painter();
        hp.text(head.left_top(), Align2::LEFT_TOP, "Your statistics", bold(22.0), p.text);
        let since = if s.since > 0 {
            let day = (s.since + crate::media::local_offset_secs()).div_euclid(86_400);
            format!("Since {}  ·  across {}", stats::format_day(day), plural(s.folders.len() as u64, "folder", "folders"))
        } else {
            "Everything FotoSwipe has done for you, across every folder".into()
        };
        hp.text(head.left_top() + vec2(0.0, 32.0), Align2::LEFT_TOP, since, body(12.5), p.faint);
        let xr = Rect::from_center_size(pos2(head.right() - 15.0, head.top() + 15.0), vec2(30.0, 30.0));
        let x = ui.interact(xr, Id::unique("stats-close"), Sense::CLICK);
        hp.circle_filled(xr.center(), 15.0, if x.hovered() { p.surface_hi } else { p.surface });
        hp.text(xr.center(), Align2::CENTER_CENTER, "✕", body(15.0), if x.hovered() { p.text } else { p.dim });
        close |= x.clicked();

        egui::ScrollArea::vertical().max_height(max_h).min_scrolled_height(max_h.min(700.0)).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(CW);
            if s.checked() == 0 && s.skipped == 0 && s.freed == 0 {
                empty(ui);
                return;
            }
            ui.horizontal(|ui| {
                freed_tile(ui, &s, t);
                checked_tile(ui, &s, t);
            });
            activity_tile(ui, &s, age);
            ui.horizontal(|ui| {
                let w = (CW - GAP * 3.0) / 4.0;
                let (cur, longest) = s.streaks();
                let best = s.best_day();
                small_tile(ui, w, "⏱", p.accent, &duration(s.active_secs * t as f64), "Time sorting", "breaks don't count");
                let pace = s.pace();
                small_tile(
                    ui, w, "⚡", p.skip,
                    &if pace > 0.0 { format!("{:.0}/min", pace * t as f64) } else { "–".into() },
                    "Average pace",
                    &if s.best_pace > 0.0 { format!("best sitting {:.0}/min", s.best_pace) } else { "files per minute".into() },
                );
                small_tile(ui, w, "🔥", p.delete, &plural(cur as u64, "day", "days"), "Current streak", &format!("longest {}", plural(longest as u64, "day", "days")));
                small_tile(
                    ui, w, "🏆", p.favorite,
                    &best.map_or("–".into(), |(_, n)| num((n as f32 * t) as u64)),
                    "Best day",
                    &best.map_or("files in one day".into(), |(d, _)| stats::format_day(d)),
                );
            });
            kinds_tile(ui, &s, t);
            ui.horizontal(|ui| {
                let w = (CW - GAP * 2.0) / 3.0;
                mini_tile(ui, w, "★", p.favorite, s.favorites_saved, "favorites saved to their folder");
                mini_tile(ui, w, "↷", p.skip, s.skipped, "put off for later");
                mini_tile(ui, w, "↶", p.dim, s.undos, "second thoughts (undos)");
            });
            ui.add_space(4.0);
        });
        close
    });
    modal.inner || modal.should_close()
}

fn empty(ui: &mut Ui) {
    let p = pal();
    let (rect, painter, _) = tile(ui, vec2(CW, 240.0));
    let c = rect.center();
    painter.circle_stroke(c - vec2(0.0, 40.0), 30.0, Stroke::new(3.0, p.accent));
    painter.text(c - vec2(0.0, 40.0), Align2::CENTER_CENTER, "✓", bold(28.0), p.accent);
    painter.text(c + vec2(0.0, 18.0), Align2::CENTER_CENTER, "Nothing sorted yet", bold(18.0), p.text);
    painter.text(c + vec2(0.0, 46.0), Align2::CENTER_CENTER, "Swipe through a folder and your statistics show up here.", body(13.5), p.dim);
}

fn freed_tile(ui: &mut Ui, s: &Stats, t: f32) {
    let p = pal();
    let w = (CW - GAP) / 2.0;
    let (rect, painter, _) = tile(ui, vec2(w, 180.0));
    caption(&painter, rect, "Storage freed");
    let shown = (s.freed as f64 * t as f64) as u64;
    painter.text(rect.left_top() + vec2(18.0, 40.0), Align2::LEFT_TOP, human_size(shown), bold(38.0), p.text);
    let cmp = painter.layout(comparison(s.freed), body(13.0), p.dim, w - 170.0);
    painter.galley(rect.left_top() + vec2(18.0, 92.0), cmp, p.dim);
    painter.text(rect.left_bottom() + vec2(18.0, -18.0), Align2::LEFT_BOTTOM, format!("{} moved to the Recycle Bin", plural(s.recycled, "file", "files")), body(12.5), p.faint);

    // Gauge toward the next milestone.
    let goal = milestone(s.freed);
    let frac = (s.freed as f64 / goal as f64) as f32 * t;
    let c = pos2(rect.right() - 76.0, rect.center().y);
    let r = 50.0;
    arc(&painter, c, r, 0.0, TAU, 12.0, p.surface_hi);
    arc(&painter, c, r, -FRAC_PI_2, -FRAC_PI_2 + TAU * frac, 12.0, p.accent);
    if frac > 0.004 {
        // A bright dot riding the end of the arc.
        let a = -FRAC_PI_2 + TAU * frac;
        painter.circle_filled(c + vec2(a.cos(), a.sin()) * r, 7.0, Color32::WHITE.gamma_multiply(0.9));
    }
    painter.text(c - vec2(0.0, 7.0), Align2::CENTER_CENTER, format!("{:.0}%", frac * 100.0), bold(18.0), p.text);
    painter.text(c + vec2(0.0, 14.0), Align2::CENTER_CENTER, format!("of {}", human_size(goal)), body(11.5), p.faint);
}

fn checked_tile(ui: &mut Ui, s: &Stats, t: f32) {
    let p = pal();
    let w = (CW - GAP) / 2.0;
    let (rect, painter, _) = tile(ui, vec2(w, 180.0));
    caption(&painter, rect, "Files checked");
    painter.text(rect.left_top() + vec2(18.0, 40.0), Align2::LEFT_TOP, num((s.checked() as f32 * t) as u64), bold(38.0), p.text);

    let parts = [(s.kept, p.keep, "kept"), (s.deleted, p.delete, "deleted"), (s.favorites, p.favorite, "favorites"), (s.skipped, p.skip, "later")];
    for (n, (v, col, label)) in parts.iter().enumerate() {
        let pos = rect.left_top() + vec2(18.0, 90.0 + n as f32 * 19.0);
        painter.circle_filled(pos + vec2(4.0, 8.0), 4.0, *col);
        painter.text(pos + vec2(14.0, 0.0), Align2::LEFT_TOP, format!("{} {label}", num(*v)), body(12.5), p.dim);
    }

    // Donut of the decisions, sweeping in clockwise.
    let total: u64 = parts.iter().map(|x| x.0).sum();
    let c = pos2(rect.right() - 76.0, rect.center().y);
    let r = 50.0;
    arc(&painter, c, r, 0.0, TAU, 16.0, p.surface_hi);
    if total > 0 {
        let sweep = TAU * t;
        let mut a = -FRAC_PI_2;
        let gap = if parts.iter().filter(|x| x.0 > 0).count() > 1 { 0.04 } else { 0.0 };
        for (v, col, _) in parts {
            let span = sweep * v as f32 / total as f32;
            if span > 0.0 {
                arc(&painter, c, r, a + gap / 2.0, a + span - gap / 2.0, 16.0, col);
            }
            a += span;
        }
        let kept_pct = (s.kept + s.favorites) as f32 / (s.checked().max(1)) as f32 * 100.0;
        painter.text(c - vec2(0.0, 7.0), Align2::CENTER_CENTER, format!("{:.0}%", kept_pct * t), bold(18.0), p.text);
        painter.text(c + vec2(0.0, 14.0), Align2::CENTER_CENTER, "kept", body(11.5), p.faint);
    }
}

fn activity_tile(ui: &mut Ui, s: &Stats, age: f64) {
    let p = pal();
    let (rect, painter, resp) = tile(ui, vec2(CW, 200.0));
    caption(&painter, rect, "Last 30 days");
    let today = stats::today();
    let days: Vec<(i64, stats::Day)> = (0..30).map(|k| {
        let d = today - 29 + k;
        (d, s.days.get(&d).copied().unwrap_or_default())
    }).collect();
    let month: u64 = days.iter().map(|(_, d)| d.checked).sum();
    let freed: u64 = days.iter().map(|(_, d)| d.freed).sum();
    let summary = if freed > 0 { format!("{}  ·  {} freed", plural(month, "file", "files"), human_size(freed)) } else { plural(month, "file", "files") };
    painter.text(rect.right_top() + vec2(-18.0, 16.0), Align2::RIGHT_TOP, summary, body(12.5), p.dim);

    let max = days.iter().map(|(_, d)| d.checked).max().unwrap_or(0).max(1) as f32;
    let area = Rect::from_min_max(rect.left_top() + vec2(18.0, 46.0), rect.right_bottom() - vec2(18.0, 34.0));
    let bw = (area.width() - 29.0 * 5.0) / 30.0;
    let hover = resp.hover_pos();
    let mut tip = None;
    for (k, (d, day)) in days.iter().enumerate() {
        // Bars rise one after another, left to right.
        let g = ease((age - k as f64 * 0.018) / 0.7);
        let x = area.left() + k as f32 * (bw + 5.0);
        let col_rect = Rect::from_min_max(pos2(x, area.top()), pos2(x + bw, area.bottom()));
        let hot = hover.is_some_and(|h| h.x >= col_rect.left() - 2.5 && h.x < col_rect.right() + 2.5 && h.y >= area.top() - 10.0 && h.y <= rect.bottom());
        let h = if day.checked > 0 { (day.checked as f32 / max * area.height()).max(4.0) * g } else { 3.0 };
        let bar = Rect::from_min_max(pos2(x, area.bottom() - h), pos2(x + bw, area.bottom()));
        let color = if day.checked == 0 {
            p.surface_hi
        } else if *d == today || hot {
            p.accent
        } else {
            p.accent.linear_multiply(0.62)
        };
        painter.rect_filled(bar, (bw / 2.0).min(4.0), color);
        if hot {
            tip = Some((bar, *d, *day));
        }
        if *d == today || k % 7 == 1 {
            let label = if *d == today { "Today".to_string() } else { stats::format_day(*d).rsplit_once(' ').map_or(String::new(), |(dm, _)| dm.to_string()) };
            painter.text(pos2(x + bw / 2.0, area.bottom() + 8.0), Align2::CENTER_TOP, label, body(11.0), if *d == today { p.text } else { p.faint });
        }
    }
    if let Some((bar, d, day)) = tip {
        let mut text = format!("{}  ·  {}", stats::format_day(d), plural(day.checked, "file", "files"));
        if day.freed > 0 {
            text.push_str(&format!("  ·  {} freed", human_size(day.freed)));
        }
        let g = painter.layout_no_wrap(text, body(12.0), p.text);
        let size = g.size() + vec2(16.0, 8.0);
        let mut r = Rect::from_min_size(pos2(bar.center().x - size.x / 2.0, (bar.top() - size.y - 6.0).max(rect.top() + 4.0)), size);
        r = r.translate(vec2((rect.left() + 6.0 - r.left()).max(0.0) + (rect.right() - 6.0 - r.right()).min(0.0), 0.0));
        painter.rect_filled(r, 8.0, p.surface_hi);
        painter.galley(r.min + vec2(8.0, 4.0), g, p.text);
    }
}

fn small_tile(ui: &mut Ui, w: f32, icon: &str, color: Color32, value: &str, label: &str, sub: &str) {
    let p = pal();
    let (rect, painter, _) = tile(ui, vec2(w, 118.0));
    let ic = rect.left_top() + vec2(30.0, 30.0);
    painter.circle_filled(ic, 14.0, color.gamma_multiply(0.18));
    painter.text(ic, Align2::CENTER_CENTER, icon, body(14.0), color);
    painter.text(rect.left_top() + vec2(16.0, 54.0), Align2::LEFT_TOP, value, bold(21.0), p.text);
    painter.text(rect.left_top() + vec2(16.0, 82.0), Align2::LEFT_TOP, label, body(12.5), p.dim);
    painter.text(rect.left_top() + vec2(16.0, 99.0), Align2::LEFT_TOP, sub, body(11.0), p.faint);
}

fn kinds_tile(ui: &mut Ui, s: &Stats, t: f32) {
    let p = pal();
    let (rect, painter, _) = tile(ui, vec2(CW, 112.0));
    caption(&painter, rect, "What you sorted");
    let total: u64 = s.by_kind.iter().sum();
    let bar = Rect::from_min_size(rect.left_top() + vec2(18.0, 42.0), vec2(CW - 36.0, 14.0));
    painter.rect_filled(bar, 7.0, p.surface_hi);
    if total > 0 {
        // Segments are drawn in one clipped, rounded strip so the ends stay round.
        let clip = painter.with_clip_rect(Rect::from_min_size(bar.min, vec2(bar.width() * t, bar.height())));
        let mut x = bar.left();
        let shown: Vec<usize> = (0..KINDS.len()).filter(|&k| s.by_kind[k] > 0).collect();
        for (n, &k) in shown.iter().enumerate() {
            let w = bar.width() * s.by_kind[k] as f32 / total as f32;
            let r = Rect::from_min_size(pos2(x, bar.top()), vec2(w, bar.height()));
            let rounding = egui::CornerRadius {
                nw: if n == 0 { 7 } else { 0 },
                sw: if n == 0 { 7 } else { 0 },
                ne: if n + 1 == shown.len() { 7 } else { 0 },
                se: if n + 1 == shown.len() { 7 } else { 0 },
            };
            clip.rect_filled(r, rounding, kind_color(k));
            if n + 1 < shown.len() {
                clip.line_segment([pos2(r.right(), r.top()), pos2(r.right(), r.bottom())], Stroke::new(2.0, p.bg));
            }
            x += w;
        }
    }
    let mut x = rect.left() + 18.0;
    for k in 0..KINDS.len() {
        let n = s.by_kind[k];
        if n == 0 && total > 0 {
            continue;
        }
        let pct = if total > 0 { n as f32 / total as f32 * 100.0 } else { 0.0 };
        let y = rect.top() + 76.0;
        painter.circle_filled(pos2(x + 5.0, y + 8.0), 5.0, kind_color(k));
        let g = painter.layout_no_wrap(format!("{}  {}", KINDS[k], num(n)), body(12.5), p.text);
        let gw = g.size().x;
        painter.galley(pos2(x + 16.0, y), g, p.text);
        let pg = painter.layout_no_wrap(format!("{pct:.0}%"), body(12.5), p.faint);
        let pw = pg.size().x;
        painter.galley(pos2(x + 22.0 + gw, y), pg, p.faint);
        x += 16.0 + gw + 6.0 + pw + 20.0;
    }
}

fn mini_tile(ui: &mut Ui, w: f32, icon: &str, color: Color32, value: u64, label: &str) {
    let p = pal();
    let (rect, painter, _) = tile(ui, vec2(w, 64.0));
    let ic = pos2(rect.left() + 32.0, rect.center().y);
    painter.circle_filled(ic, 16.0, color.gamma_multiply(0.18));
    painter.text(ic, Align2::CENTER_CENTER, icon, body(15.0), color);
    painter.text(pos2(rect.left() + 58.0, rect.center().y - 1.0), Align2::LEFT_BOTTOM, num(value), bold(18.0), p.text);
    painter.text(pos2(rect.left() + 58.0, rect.center().y + 1.0), Align2::LEFT_TOP, label, body(11.5), p.faint);
}
