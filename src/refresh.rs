//! Refresh rate & motion: measure how often the screen actually updates, and show moving
//! cats at a few speeds so smearing (ghosting) and stutter are easy to see.
//!
//! The app normally slows its redraws to save power; while this test runs it redraws on
//! every screen refresh, so the time between frames is the screen's refresh interval.

use crate::i18n::t;
use crate::theme::{self, alpha};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Shape, Stroke, Vec2};
use std::collections::VecDeque;

/// How many recent frame intervals the live reading uses (about 2 s at 144 Hz).
const WINDOW: usize = 288;
/// A gap this long means the test was paused (another page, hidden window): start over.
const PAUSED: f64 = 0.25;
/// Frames right after Start don't count as late: the app may still be loading (at launch it
/// runs at half speed for about a second).
const WARM_UP: f64 = 1.5;
/// Speeds of the three lanes, in screen pixels per second.
const SPEEDS: [f32; 3] = [480.0, 960.0, 1920.0];
/// Refresh rates screens are sold with; a reading this close to one snaps to it.
const COMMON_HZ: [f32; 22] = [24.0, 30.0, 48.0, 50.0, 60.0, 72.0, 75.0, 85.0, 90.0, 100.0, 120.0, 144.0, 160.0, 165.0, 170.0, 175.0, 180.0, 200.0, 240.0, 280.0, 360.0, 480.0];
/// Above this the frames aren't waiting for the screen (vsync is off), so there's nothing to measure.
const NO_VSYNC_HZ: f32 = 600.0;

/// The result of a run, for the report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    /// Measured refresh rate (median frame interval).
    pub hz: f32,
    /// The common rate it matches, if any.
    pub nominal: Option<f32>,
    /// Share of frames that came late (missed one or more refreshes).
    pub late: f32,
    pub late_frames: usize,
    pub frames: usize,
}

impl Reading {
    /// Work out the rate from frame intervals (seconds). `None` until there are enough.
    pub fn from_intervals(dts: &[f64]) -> Option<Reading> {
        if dts.len() < 30 {
            return None;
        }
        let mut sorted = dts.to_vec();
        sorted.sort_by(f64::total_cmp);
        let median = sorted[sorted.len() / 2];
        if median <= 0.0 {
            return None;
        }
        let hz = (1.0 / median) as f32;
        let nominal = COMMON_HZ.iter().copied().find(|c| (hz - c).abs() / c < 0.025);
        let late_frames = dts.iter().filter(|d| **d > median * 1.6).count();
        let late = late_frames as f32 / dts.len() as f32;
        Some(Reading { hz, nominal, late, late_frames, frames: dts.len() })
    }

    pub fn vsync_off(&self) -> bool {
        self.hz > NO_VSYNC_HZ
    }

    /// "144 Hz" (a known rate) or "143.2 Hz".
    pub fn label(&self) -> String {
        match self.nominal {
            Some(n) => format!("{n:.0} Hz"),
            None => format!("{:.1} Hz", self.hz),
        }
    }

    /// Under 2% late, or just a couple of one-off hiccups (switching windows, a short run).
    pub fn smooth(&self) -> bool {
        self.late < 0.02 || self.late_frames <= 2
    }
}

#[derive(Default)]
pub struct RefreshTest {
    pub running: bool,
    last: Option<f64>,
    /// When this run (or resumed run) began.
    since: Option<f64>,
    /// Recent frame intervals (for the live reading).
    recent: VecDeque<f64>,
    /// The screen's refresh interval that frames are judged against.
    base: Option<f64>,
    /// Frames counted in this run, and how many of them came late.
    frames: usize,
    late: usize,
    /// The best reading so far, kept after stopping.
    pub result: Option<Reading>,
}

impl RefreshTest {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn start(&mut self) {
        self.running = true;
        self.last = None;
        self.since = None;
        self.recent.clear();
        self.base = None;
        self.frames = 0;
        self.late = 0;
    }

    /// Count this frame.
    fn tick(&mut self, now: f64) {
        if let Some(last) = self.last {
            let dt = now - last;
            if dt > PAUSED {
                // Paused: keep what was measured, but don't count the gap.
                self.recent.clear();
                self.since = Some(now);
            } else if dt > 0.0 && now - self.since.unwrap_or(now) > WARM_UP {
                self.recent.push_back(dt);
                if self.recent.len() > WINDOW {
                    self.recent.pop_front();
                }
                self.count(dt);
            }
        }
        self.last = Some(now);
        self.since.get_or_insert(now);
        // The rate from the recent window; late frames from the whole run.
        let recent: Vec<f64> = self.recent.iter().copied().collect();
        if let Some(mut r) = Reading::from_intervals(&recent) {
            if self.frames > 0 {
                r.late = self.late as f32 / self.frames as f32;
                r.late_frames = self.late;
                r.frames = self.frames;
            }
            self.result = Some(r);
        }
    }

    /// Add one interval to the run's late-frame count.
    fn count(&mut self, dt: f64) {
        if self.recent.len() < 30 {
            if self.base.is_some() {
                self.frames += 1;
                self.late += self.base.is_some_and(|b| dt > b * 1.6) as usize;
            }
            return;
        }
        let mut sorted: Vec<f64> = self.recent.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let median = sorted[sorted.len() / 2];
        // A different screen (the window was moved, or the rate changed) starts the count again.
        // Exactly 2×, 3×… slower is stutter on the same screen, not a new rate.
        let changed = self.base.is_none_or(|b| {
            let ratio = median / b;
            ratio < 0.85 || (ratio > 1.15 && (ratio - ratio.round()).abs() > 0.08)
        });
        if changed {
            self.base = Some(median);
            self.frames = sorted.len();
            self.late = sorted.iter().filter(|d| **d > median * 1.6).count();
        } else {
            self.frames += 1;
            self.late += self.base.is_some_and(|b| dt > b * 1.6) as usize;
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cjk: bool) {
        if self.running {
            let now = ui.input(|i| i.time);
            self.tick(now);
            // Draw again as soon as the screen can show it.
            ui.ctx().request_repaint();
        }
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::card_title(ui, "Refresh rate & motion", "リフレッシュレートと動き", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.running { t("■ Stop") } else { t("▶ Start") };
                    if theme::fancy_button(ui, label, Vec2::new(110.0, 32.0), theme::ACCENT, theme::SILVER, true).clicked() {
                        if self.running {
                            self.running = false;
                        } else {
                            self.start();
                        }
                    }
                });
            });
            theme::note(ui, t("Measures how often your screen really updates, and moves cats at three speeds. Watch for blurry trails behind them (smearing) and jerky movement (stutter). Keep the window on the screen you want to test."), 13.0);
            ui.add_space(10.0);

            ui.horizontal_top(|ui| {
                self.readout(ui);
                ui.add_space(16.0);
                ui.vertical(|ui| self.lanes(ui));
            });
            if self.result.is_some_and(|r| !r.smooth() && !r.vsync_off()) {
                ui.add_space(8.0);
                theme::note(ui, t("Late frames usually mean the computer was busy, not that the screen is faulty. Close other apps and press Start again."), 12.5);
            }
        });
    }

    /// The big number and what it means.
    fn readout(&self, ui: &mut egui::Ui) {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(230.0, 3.0 * 62.0 - 8.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 14.0, alpha(theme::SILVER, 0.08));
        let big = match &self.result {
            Some(r) if r.vsync_off() => t("Unlimited").to_string(),
            Some(r) => r.label(),
            None if self.running => t("Measuring…").to_string(),
            None => "— Hz".into(),
        };
        p.text(rect.center_top() + Vec2::new(0.0, 46.0), Align2::CENTER_CENTER, big, theme::bold(34.0), Color32::WHITE);
        let mut lines: Vec<(String, Color32)> = Vec::new();
        match &self.result {
            Some(r) if r.vsync_off() => lines.push((t("Frames aren't synced to the screen, so the rate can't be measured").into(), theme::TEXT_DIM)),
            Some(r) => {
                lines.push((tr!("measured {0} Hz", format!("{:.1}", r.hz)), theme::TEXT_DIM));
                lines.push((tr!("{0} ms per frame", format!("{:.2}", 1000.0 / r.hz)), theme::TEXT_DIM));
                if r.smooth() {
                    lines.push((t("✔ Smooth: no frames came late").into(), Color32::WHITE));
                } else {
                    lines.push((tr!("⚠ {0}% of frames came late (stutter)", format!("{:.1}", r.late * 100.0)), theme::GLINT));
                }
            }
            None if self.running => lines.push((t("Hold still for a couple of seconds~").into(), theme::TEXT_DIM)),
            None => lines.push((t("Press Start to measure").into(), theme::TEXT_DIM)),
        }
        let mut y = rect.top() + 84.0;
        for (text, color) in lines {
            let galley = p.layout(text, egui::FontId::proportional(12.5), color, rect.width() - 24.0);
            let h = galley.size().y;
            p.galley(Pos2::new(rect.center().x - galley.size().x / 2.0, y), galley, color);
            y += h + 4.0;
        }
    }

    /// Three lanes, each with a cat moving at a fixed speed in screen pixels.
    fn lanes(&self, ui: &mut egui::Ui) {
        let (time, ppp) = ui.input(|i| (i.time, i.pixels_per_point));
        for speed in SPEEDS {
            let (lane, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 54.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(lane, 12.0, Color32::from_rgb(10, 10, 12));
            // Fixed ticks to compare against.
            let mut x = lane.left() + 20.0;
            while x < lane.right() {
                p.line_segment([Pos2::new(x, lane.top() + 8.0), Pos2::new(x, lane.top() + 14.0)], Stroke::new(1.0, alpha(theme::LIGHT, 0.18)));
                x += 40.0;
            }
            p.text(lane.left_bottom() + Vec2::new(12.0, -8.0), Align2::LEFT_BOTTOM, format!("{speed:.0} px/s"), theme::bold(11.5), alpha(theme::LIGHT, 0.45));
            let travel = lane.width() + 60.0;
            let pos = if self.running { ((time * f64::from(speed / ppp)) % f64::from(travel)) as f32 - 30.0 } else { lane.width() * 0.35 };
            let center = Pos2::new(lane.left() + pos, lane.center().y + 2.0);
            let clipped = p.with_clip_rect(lane.intersect(p.clip_rect()));
            cat(&clipped, center, 15.0);
        }
    }

    /// Dev: NYANSPECT_REFRESH starts the test (for screenshots).
    pub fn apply_demo(&mut self) {
        if std::env::var("NYANSPECT_REFRESH").is_ok() {
            self.start();
        }
    }
}

/// A simple cat head: round face, two ears, two eyes. Its sharp edges show smearing well.
fn cat(p: &egui::Painter, c: Pos2, r: f32) {
    let ear = |dx: f32| {
        vec![Pos2::new(c.x + dx * 0.95 * r, c.y - 0.25 * r), Pos2::new(c.x + dx * 0.8 * r, c.y - 1.35 * r), Pos2::new(c.x + dx * 0.15 * r, c.y - 0.85 * r)]
    };
    p.add(Shape::convex_polygon(ear(-1.0), Color32::WHITE, Stroke::NONE));
    p.add(Shape::convex_polygon(ear(1.0), Color32::WHITE, Stroke::NONE));
    p.circle_filled(c, r, Color32::WHITE);
    for dx in [-0.38, 0.38] {
        p.add(Shape::Rect(egui::epaint::RectShape::filled(
            Rect::from_center_size(Pos2::new(c.x + dx * r, c.y - 0.05 * r), Vec2::new(0.16 * r, 0.42 * r)),
            1.0,
            theme::INK,
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steady(hz: f64, n: usize) -> Vec<f64> {
        vec![1.0 / hz; n]
    }

    #[test]
    fn steady_frames_give_the_screen_rate() {
        let r = Reading::from_intervals(&steady(143.9, 200)).unwrap();
        assert_eq!(r.nominal, Some(144.0));
        assert_eq!(r.label(), "144 Hz");
        assert!(r.smooth() && !r.vsync_off());
        let mut one_hiccup = steady(60.0, 40);
        one_hiccup.push(0.05);
        assert!(Reading::from_intervals(&one_hiccup).unwrap().smooth(), "one hiccup in a short run");
        assert_eq!(Reading::from_intervals(&steady(59.94, 100)).unwrap().label(), "60 Hz");
        assert_eq!(Reading::from_intervals(&steady(110.0, 100)).unwrap().label(), "110.0 Hz");
        assert!(Reading::from_intervals(&steady(60.0, 10)).is_none(), "too few frames");
    }

    #[test]
    fn late_frames_count_as_stutter() {
        let mut dts = steady(60.0, 90);
        dts.extend(steady(30.0, 10)); // 10 frames missed a refresh
        let r = Reading::from_intervals(&dts).unwrap();
        assert_eq!(r.nominal, Some(60.0));
        assert!((r.late - 0.1).abs() < 1e-6 && !r.smooth());
    }

    #[test]
    fn unsynced_frames_are_not_a_refresh_rate() {
        assert!(Reading::from_intervals(&steady(2000.0, 100)).unwrap().vsync_off());
    }

    #[test]
    fn moving_to_another_screen_is_not_stutter() {
        let mut t = RefreshTest::default();
        t.start();
        let mut now = 0.0;
        for hz in [144.0, 60.0] {
            for _ in 0..1000 {
                now += 1.0 / hz;
                t.tick(now);
            }
        }
        let r = t.result.unwrap();
        assert_eq!(r.nominal, Some(60.0));
        assert!(r.smooth(), "late {} of {}", r.late_frames, r.frames);
    }

    #[test]
    fn a_stretch_at_half_speed_is_stutter() {
        let mut t = RefreshTest::default();
        t.start();
        let mut now = 0.0;
        for (hz, n) in [(60.0, 300), (30.0, 300), (60.0, 300)] {
            for _ in 0..n {
                now += 1.0 / hz;
                t.tick(now);
            }
        }
        let r = t.result.unwrap();
        assert!(!r.smooth() && r.late_frames == 300, "late {}", r.late_frames);
    }

    #[test]
    fn a_pause_is_not_a_late_frame() {
        let mut t = RefreshTest::default();
        t.start();
        let mut now = 0.0;
        for _ in 0..200 {
            now += 1.0 / 60.0;
            t.tick(now);
        }
        now += 3.0; // went to another page
        for _ in 0..200 {
            now += 1.0 / 60.0;
            t.tick(now);
        }
        let r = t.result.unwrap();
        assert_eq!(r.nominal, Some(60.0));
        assert!(r.smooth());
    }
}
