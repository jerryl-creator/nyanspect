//! Touch page: touchscreen and touchpad.
//!
//! Touchscreen: every finger reaches the app with its position, so the test paints the area
//! you touch (in the window or fullscreen) and counts how many fingers register at once.
//!
//! Touchpad: Windows and Linux turn it into a mouse pointer (the raw finger data needs extra
//! permissions), so the test checks what comes through: moving, tap to click, two-finger
//! tap to right-click, smooth two-finger scrolling each way, and pinch to zoom.

use crate::i18n::t;
use crate::report::{Section, Status};
use crate::theme::{self, alpha, Mascot};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use std::collections::HashMap;

/// The touch area is split into this many cells; touching a cell fills it.
const COLS: usize = 16;
const ROWS: usize = 9;
/// Painting this much of the area counts as fully checked (the last corners are fiddly).
const COVERED: f32 = 0.95;

/// Whether the computer has the hardware, as far as the system says.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Yes(String),
    No,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadChecks {
    pub moved: bool,
    pub tap: bool,
    pub right: bool,
    /// Up, down, left, right.
    pub scroll: [bool; 4],
    /// Scrolling came in small, smooth steps (a touchpad), not wheel notches.
    pub smooth: bool,
    pub pinch: bool,
}

impl PadChecks {
    /// The checks that every touchpad should pass (pinch and sideways scroll vary by system).
    pub fn essentials(&self) -> [(&'static str, bool); 5] {
        [
            ("Move the pointer", self.moved),
            ("Tap to click", self.tap),
            ("Two-finger tap (right-click)", self.right),
            ("Two-finger scroll ↑", self.scroll[0]),
            ("Two-finger scroll ↓", self.scroll[1]),
        ]
    }

    pub fn done(&self) -> bool {
        self.essentials().iter().all(|(_, ok)| *ok)
    }

    pub fn tested(&self) -> bool {
        self.moved || self.tap || self.right || self.scroll.iter().any(|s| *s) || self.pinch
    }
}

pub struct TouchTest {
    cells: Vec<bool>,
    /// Fingers on the screen now: id → position (0..1 across the touch area).
    fingers: HashMap<u64, Pos2>,
    pub max_fingers: usize,
    pub pad: PadChecks,
    /// The fullscreen touch test is showing.
    pub fullscreen: bool,
    screen: Found,
    touchpad: Found,
    /// Until this time, pointer moves and clicks come from the touchscreen (egui turns the
    /// first finger into a pointer), so they don't count for the touchpad.
    touch_until: f64,
}

impl Default for TouchTest {
    fn default() -> Self {
        let (screen, touchpad) = detect();
        Self { cells: vec![false; COLS * ROWS], fingers: HashMap::new(), max_fingers: 0, pad: PadChecks::default(), fullscreen: false, screen, touchpad, touch_until: 0.0 }
    }
}

impl TouchTest {
    pub fn coverage(&self) -> f32 {
        self.cells.iter().filter(|c| **c).count() as f32 / self.cells.len() as f32
    }

    fn screen_tested(&self) -> bool {
        self.max_fingers > 0
    }

    /// Forget the results (what hardware the computer has stays known).
    pub fn reset(&mut self) {
        self.cells.iter_mut().for_each(|c| *c = false);
        self.fingers.clear();
        self.max_fingers = 0;
        self.pad = PadChecks::default();
    }

    pub fn report(&self) -> Section {
        let screen_done = self.coverage() >= COVERED;
        let status = if !self.screen_tested() && !self.pad.tested() {
            Status::NotTested
        } else if screen_done || self.pad.done() {
            Status::Pass
        } else {
            Status::InProgress
        };
        let mut lines = Vec::new();
        if self.screen_tested() {
            lines.push(tr!("Touchscreen: touched {0}% of the area, up to {1} fingers at once", pct(self.coverage()), self.max_fingers));
        } else if self.screen == Found::No {
            lines.push(t("Touchscreen: none found").into());
        }
        if self.pad.tested() {
            let missing: Vec<&str> = self.pad.essentials().iter().filter(|(_, ok)| !ok).map(|(n, _)| t(n)).collect();
            let done = 5 - missing.len();
            lines.push(tr!("Touchpad: {0} of 5 checks passed", done));
            if !missing.is_empty() {
                lines.push(tr!("Not tried yet: {0}", missing.join(", ")));
            }
            if self.pad.smooth {
                lines.push(t("Smooth two-finger scrolling works").into());
            }
            if self.pad.pinch {
                lines.push(t("Pinch to zoom works").into());
            }
        } else if self.touchpad == Found::No {
            lines.push(t("Touchpad: none found").into());
        }
        Section { title: "Touch", jp: "タッチ", status, lines }
    }

    /// Take this frame's touches: fingers that land in the area paint the cells they pass over.
    fn take_touches(&mut self, ctx: &egui::Context, area: Rect) {
        let (events, touching, now) = ctx.input(|i| (i.events.clone(), i.any_touches(), i.time));
        for ev in events {
            if let egui::Event::Touch { id, phase, pos, .. } = ev {
                self.touch_until = now + 0.6;
                let n = Pos2::new((pos.x - area.left()) / area.width(), (pos.y - area.top()) / area.height());
                match phase {
                    // Only fingers that start inside the area take part.
                    egui::TouchPhase::Start if area.contains(pos) => {
                        self.fingers.insert(id.0, n);
                        self.fill(n);
                    }
                    egui::TouchPhase::Move => {
                        if let Some(from) = self.fingers.insert(id.0, n) {
                            self.fill_line(from, n);
                        } else {
                            self.fingers.remove(&id.0);
                        }
                    }
                    egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                        self.fingers.remove(&id.0);
                    }
                    _ => {}
                }
            }
        }
        // A lift the page didn't see (it happened on another page): egui still knows.
        if !touching {
            self.fingers.clear();
        } else {
            self.touch_until = now + 0.6;
        }
        self.max_fingers = self.max_fingers.max(self.fingers.len());
        if !self.fingers.is_empty() {
            ctx.request_repaint();
        }
    }

    /// Fill every cell along a finger's path, so a fast swipe leaves no gaps.
    fn fill_line(&mut self, from: Pos2, to: Pos2) {
        let cell = Vec2::new(1.0 / COLS as f32, 1.0 / ROWS as f32);
        let steps = ((to.x - from.x).abs() / cell.x).max((to.y - from.y).abs() / cell.y);
        let steps = (steps * 3.0).ceil().clamp(1.0, 200.0) as usize;
        for k in 0..=steps {
            self.fill(from.lerp(to, k as f32 / steps as f32));
        }
    }

    /// Fill the cell at a position (0..1).
    fn fill(&mut self, n: Pos2) {
        if !(0.0..=1.0).contains(&n.x) || !(0.0..=1.0).contains(&n.y) {
            return;
        }
        let (c, r) = (((n.x * COLS as f32) as usize).min(COLS - 1), ((n.y * ROWS as f32) as usize).min(ROWS - 1));
        self.cells[r * COLS + c] = true;
    }

    /// Draw the touch area: the grid with touched cells filled, and each finger.
    fn paint_area(&self, p: &egui::Painter, area: Rect) {
        p.rect_filled(area, 12.0, Color32::from_rgba_unmultiplied(8, 8, 10, 235));
        let cell = Vec2::new(area.width() / COLS as f32, area.height() / ROWS as f32);
        for r in 0..ROWS {
            for c in 0..COLS {
                let rect = Rect::from_min_size(area.min + Vec2::new(c as f32 * cell.x, r as f32 * cell.y), cell).shrink(2.0);
                if self.cells[r * COLS + c] {
                    p.rect_filled(rect, 4.0, alpha(Color32::WHITE, 0.22));
                } else {
                    p.rect_stroke(rect, 4.0, Stroke::new(1.0, alpha(theme::LIGHT, 0.08)), egui::StrokeKind::Inside);
                }
            }
        }
        let p = &p.with_clip_rect(area.intersect(p.clip_rect()));
        let mut ids: Vec<&u64> = self.fingers.keys().collect();
        ids.sort();
        for (i, id) in ids.into_iter().enumerate() {
            let n = self.fingers[id];
            let pos = area.min + Vec2::new(n.x * area.width(), n.y * area.height());
            theme::glow(p, pos, 46.0, alpha(Color32::WHITE, 0.25));
            p.circle_stroke(pos, 30.0, Stroke::new(2.5, Color32::WHITE));
            p.text(pos, Align2::CENTER_CENTER, format!("{}", i + 1), theme::bold(18.0), Color32::WHITE);
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, mascot: &mut Mascot, cjk: bool) {
        if !self.fingers.is_empty() {
            mascot.say(tr!("{0} finger(s) on the screen~ ♪", self.fingers.len()));
        } else if self.coverage() >= COVERED {
            mascot.say(t("The whole screen responds to touch! ＼(^o^)／"));
        } else if self.pad.done() {
            mascot.say(t("Your touchpad works nicely~ (≧▽≦)"));
        } else {
            mascot.say(t("Touch the screen, or try the touchpad gestures~"));
        }
        // No touchscreen (most laptops): the touchpad test comes first.
        if self.screen == Found::No && !self.screen_tested() {
            self.touchpad_card(ui, cjk);
            ui.add_space(12.0);
            self.touchscreen_card(ui, cjk);
        } else {
            self.touchscreen_card(ui, cjk);
            ui.add_space(12.0);
            self.touchpad_card(ui, cjk);
        }
    }

    fn touchscreen_card(&mut self, ui: &mut egui::Ui, cjk: bool) {
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::card_title(ui, "Touchscreen", "タッチスクリーン", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::fancy_button(ui, t("↺ Reset"), Vec2::new(100.0, 32.0), theme::SILVER, theme::STEEL, true).clicked() {
                        self.cells.iter_mut().for_each(|c| *c = false);
                        self.max_fingers = 0;
                    }
                    ui.add_space(6.0);
                    if theme::fancy_button(ui, t("⛶ Fullscreen touch test"), Vec2::new(220.0, 32.0), theme::ACCENT, theme::SILVER, true).clicked() {
                        self.fullscreen = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                    }
                });
            });
            found_line(ui, &self.screen, t("No touchscreen found on this computer"));
            theme::note(ui, t("Paint the whole box with your fingers: every square should light up. Squares that stay dark are spots that don't respond. Put several fingers down at once to see how many it detects. The fullscreen test checks the edges too."), 13.0);
            ui.add_space(8.0);
            let (area, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 300.0), Sense::click_and_drag());
            self.take_touches(ui.ctx(), area);
            self.paint_area(ui.painter(), area);
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(tr!(
                    "Touched {0}% · fingers now {1} · most at once {2}",
                    pct(self.coverage()),
                    self.fingers.len(),
                    self.max_fingers
                ))
                .font(theme::bold(13.5))
                .color(Color32::WHITE),
            );
        });
    }

    fn touchpad_card(&mut self, ui: &mut egui::Ui, cjk: bool) {
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::card_title(ui, "Touchpad", "タッチパッド", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::fancy_button(ui, t("↺ Reset"), Vec2::new(100.0, 32.0), theme::SILVER, theme::STEEL, true).clicked() {
                        self.pad = PadChecks::default();
                    }
                });
            });
            found_line(ui, &self.touchpad, t("No touchpad found on this computer"));
            ui.horizontal_top(|ui| {
                // The pad: every gesture made over it counts.
                let (pad, resp) = ui.allocate_exact_size(Vec2::new(360.0, 210.0), Sense::click());
                let hovered = resp.hovered();
                let from_touchscreen = ui.input(|i| i.time < self.touch_until || i.any_touches() || i.events.iter().any(|e| matches!(e, egui::Event::Touch { .. })));
                if hovered && !from_touchscreen {
                    let (moved, zoom, events) = ui.input(|i| (i.pointer.delta().length() > 0.5, i.zoom_delta(), i.events.clone()));
                    self.pad.moved |= moved;
                    self.pad.pinch |= (zoom - 1.0).abs() > 0.01;
                    for ev in events {
                        if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = ev {
                            if modifiers.ctrl || modifiers.command {
                                self.pad.pinch = true; // pinching arrives as Ctrl + scroll on some systems
                                continue;
                            }
                            let dirs = [delta.y > 0.0, delta.y < 0.0, delta.x > 0.0, delta.x < 0.0];
                            for (i, d) in dirs.into_iter().enumerate() {
                                self.pad.scroll[i] |= d;
                            }
                            let fractional = |v: f32| v != 0.0 && (v.fract().abs() > 0.01);
                            if unit == egui::MouseWheelUnit::Point || fractional(delta.x) || fractional(delta.y) {
                                self.pad.smooth = true;
                            }
                        }
                    }
                    // Scrolling over the pad mustn't scroll the page.
                    ui.input_mut(|i| {
                        i.smooth_scroll_delta = Vec2::ZERO;
                    });
                }
                if resp.clicked() && !from_touchscreen {
                    self.pad.tap = true;
                }
                if resp.secondary_clicked() && !from_touchscreen {
                    self.pad.right = true;
                }
                let p = ui.painter();
                p.rect_filled(pad, 18.0, Color32::from_rgba_unmultiplied(8, 8, 10, 235));
                p.rect_stroke(pad, 18.0, Stroke::new(if hovered { 2.0 } else { 1.0 }, alpha(theme::LIGHT, if hovered { 0.6 } else { 0.25 })), egui::StrokeKind::Inside);
                theme::icon(p, theme::Icon::Touch, pad.center() - Vec2::new(0.0, 18.0), 42.0, alpha(theme::LIGHT, 0.6));
                p.text(pad.center() + Vec2::new(0.0, 30.0), Align2::CENTER_CENTER, t("Use the touchpad over this box"), theme::bold(14.0), theme::TEXT_DIM);
                ui.add_space(18.0);

                ui.vertical(|ui| {
                    theme::note(ui, t("Use the touchpad, not a mouse. Move over the box, tap it, tap with two fingers, and scroll with two fingers every way. Pinch to zoom if your system supports it."), 13.0);
                    ui.add_space(6.0);
                    let p = self.pad;
                    ui.horizontal_wrapped(|ui| {
                        for (name, ok) in p.essentials() {
                            theme::chip(ui, t(name), ok, 12.5);
                        }
                        theme::chip(ui, t("Two-finger scroll ←"), p.scroll[3], 12.5);
                        theme::chip(ui, t("Two-finger scroll →"), p.scroll[2], 12.5);
                        theme::chip(ui, t("Smooth scrolling"), p.smooth, 12.5);
                        theme::chip(ui, t("Pinch to zoom"), p.pinch, 12.5);
                    });
                    ui.add_space(4.0);
                    theme::note(ui, t("Sideways scrolling and pinch depend on the touchpad and system settings; the first five checks are the ones that matter."), 12.0);
                });
            });
        });
    }

    /// The fullscreen touch test: the whole screen is the touch area. Esc or ✕ Done ends it.
    pub fn fullscreen_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let screen = ctx.content_rect();
        let (_, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
        self.take_touches(ctx, screen);
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("touch-full")));
        p.rect_filled(screen, 0.0, Color32::from_rgb(6, 6, 8));
        self.paint_area(&p, screen);
        let info = tr!("Touched {0}% · fingers now {1} · most at once {2}", pct(self.coverage()), self.fingers.len(), self.max_fingers);
        p.text(screen.center_top() + Vec2::new(0.0, 28.0), Align2::CENTER_CENTER, info, theme::bold(18.0), Color32::WHITE);
        p.text(screen.center_bottom() - Vec2::new(0.0, 28.0), Align2::CENTER_CENTER, t("Paint every square, including the edges · Esc or ✕ Done to finish"), theme::bold(14.0), theme::TEXT_DIM);
        // A big Done button for touch-only devices.
        let done = Rect::from_min_size(screen.right_top() + Vec2::new(-150.0, 14.0), Vec2::new(136.0, 48.0));
        let done_resp = ui.interact(done, egui::Id::unique("touch-done"), Sense::click());
        p.rect_filled(done, 24.0, Color32::WHITE);
        p.text(done.center(), Align2::CENTER_CENTER, t("✕ Done"), theme::bold(17.0), theme::INK);
        if done_resp.clicked() || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.fullscreen = false;
            self.fingers.clear();
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }

    /// Dev: NYANSPECT_TOUCH_DEMO fills part of the screen and the touchpad checks.
    pub fn apply_demo(&mut self) {
        if std::env::var("NYANSPECT_TOUCH_DEMO").is_err() {
            return;
        }
        for (i, c) in self.cells.iter_mut().enumerate() {
            let (col, row) = (i % COLS, i / COLS);
            *c = (col + row * 2) % 7 < 5 && col < 13;
        }
        self.fingers.insert(1, Pos2::new(0.32, 0.45));
        self.fingers.insert(2, Pos2::new(0.47, 0.62));
        self.fingers.insert(3, Pos2::new(0.6, 0.38));
        self.max_fingers = 5;
        self.pad = PadChecks { moved: true, tap: true, right: true, scroll: [true, true, false, false], smooth: true, pinch: false };
    }
}

/// "Found: ELAN1200 Touchpad" / "No touchpad found…" under a card title.
fn found_line(ui: &mut egui::Ui, found: &Found, none: &str) {
    let text = match found {
        Found::Yes(name) => format!("✔ {name}"),
        Found::No => none.to_string(),
        Found::Unknown => return,
    };
    ui.label(egui::RichText::new(text).size(12.5).color(theme::TEXT_DIM));
    ui.add_space(2.0);
}

fn pct(x: f32) -> u32 {
    (x * 100.0).round() as u32
}

// ---------------------------------------------------------------- what the computer has

#[cfg(target_os = "linux")]
fn detect() -> (Found, Found) {
    // udev tags input devices; its database is readable without special permissions.
    let (mut screen, mut pad) = (Found::No, Found::No);
    let Ok(dir) = std::fs::read_dir("/sys/class/input") else { return (Found::Unknown, Found::Unknown) };
    for e in dir.flatten() {
        if !e.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(dev) = std::fs::read_to_string(e.path().join("dev")) else { continue };
        let Ok(props) = std::fs::read_to_string(format!("/run/udev/data/c{}", dev.trim())) else { continue };
        let name = tidy_name(&std::fs::read_to_string(e.path().join("device/name")).unwrap_or_default());
        if props.lines().any(|l| l == "E:ID_INPUT_TOUCHSCREEN=1") && screen == Found::No {
            screen = Found::Yes(name.clone());
        }
        if props.lines().any(|l| l == "E:ID_INPUT_TOUCHPAD=1") && pad == Found::No {
            pad = Found::Yes(name);
        }
    }
    if !std::path::Path::new("/run/udev/data").exists() {
        return (Found::Unknown, Found::Unknown);
    }
    (screen, pad)
}

/// "ELAN1200:00 04F3:309F Touchpad" → "ELAN1200 Touchpad": drop the bus and USB id codes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn tidy_name(raw: &str) -> String {
    let is_id = |w: &str| w.split_once(':').is_some_and(|(a, b)| a.len() == 4 && b.len() == 4 && w.chars().all(|c| c == ':' || c.is_ascii_hexdigit()));
    let words: Vec<String> = raw
        .split_whitespace()
        .filter(|w| !is_id(w))
        .map(|w| w.strip_suffix(":00").or_else(|| w.strip_suffix(":01")).unwrap_or(w).to_string())
        .collect();
    if words.is_empty() { raw.trim().to_string() } else { words.join(" ") }
}

#[cfg(windows)]
fn detect() -> (Found, Found) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_DIGITIZER, SM_MAXIMUMTOUCHES};
    // SAFETY: plain queries with no pointers.
    let (digitizer, points) = unsafe { (GetSystemMetrics(SM_DIGITIZER), GetSystemMetrics(SM_MAXIMUMTOUCHES)) };
    const INTEGRATED_TOUCH: i32 = 0x01;
    const EXTERNAL_TOUCH: i32 = 0x02;
    let screen = if digitizer & (INTEGRATED_TOUCH | EXTERNAL_TOUCH) != 0 {
        Found::Yes(tr!("Touchscreen ({0} touch points)", points))
    } else {
        Found::No
    };
    // Windows has no simple "is there a touchpad" query.
    (screen, Found::Unknown)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn detect() -> (Found, Found) {
    (Found::Unknown, Found::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_fills_cells_and_counts_coverage() {
        let mut t = TouchTest::default();
        t.fill(Pos2::new(0.0, 0.0));
        t.fill(Pos2::new(0.999, 0.999));
        t.fill(Pos2::new(1.5, 0.5)); // outside: ignored
        assert_eq!(t.cells.iter().filter(|c| **c).count(), 2);
        for r in 0..ROWS {
            for c in 0..COLS {
                t.fill(Pos2::new((c as f32 + 0.5) / COLS as f32, (r as f32 + 0.5) / ROWS as f32));
            }
        }
        assert!((t.coverage() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_fast_swipe_fills_every_cell_on_its_path() {
        let mut t = TouchTest::default();
        let y = 0.5 / ROWS as f32;
        t.fill_line(Pos2::new(0.01, y), Pos2::new(0.99, y));
        assert!(t.cells[..COLS].iter().all(|c| *c), "the whole top row");
        assert_eq!(t.cells.iter().filter(|c| **c).count(), COLS);
    }

    #[test]
    fn device_names_lose_their_id_codes() {
        assert_eq!(tidy_name("ELAN1200:00 04F3:309F Touchpad\n"), "ELAN1200 Touchpad");
        assert_eq!(tidy_name("SynPS/2 Synaptics TouchPad"), "SynPS/2 Synaptics TouchPad");
        assert_eq!(tidy_name("ELAN2514:00 04F3:2A1C"), "ELAN2514");
    }

    #[test]
    fn touchpad_essentials() {
        let mut p = PadChecks::default();
        assert!(!p.tested() && !p.done());
        p.moved = true;
        p.tap = true;
        p.right = true;
        p.scroll = [true, true, false, false];
        assert!(p.done(), "sideways scroll and pinch are optional");
    }
}
