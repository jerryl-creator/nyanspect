//! Battery test: watch the battery for a few minutes to see how it really behaves.
//!
//! On battery it measures how fast the charge drops and the average power, and so how long
//! a full charge would last; it also catches the sudden percentage drops of a failing
//! battery. With the charger in, it shows how many watts go into the battery.

use crate::i18n::t;
use crate::system::{duration_text, Battery};
use crate::theme::{self, alpha};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Shape, Stroke, Vec2};

/// How often the battery is read while the test runs, in seconds.
pub const EVERY_SECS: f64 = 5.0;
/// Readings this far apart mean the computer slept: start the stretch again.
const GAP_SECS: f64 = 60.0;
/// Power readings settle for a moment after the charger is plugged in or out.
const SETTLE_SECS: f64 = 15.0;
/// The shortest stretch that gives a result, and the length that makes it a solid one.
const MIN_SECS: f64 = 60.0;
const GOOD_SECS: f64 = 300.0;
/// A drop this big between two readings isn't normal use.
const JUMP: f32 = 0.04;
/// Readings kept (an hour at one every 5 s).
const KEEP: usize = 720;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Drain,
    Charge,
    /// Full, or held at a charge limit: nothing to measure.
    Idle,
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// Wall-clock seconds.
    at: f64,
    /// Charge, 0..1.
    level: f32,
    watts: Option<f32>,
    volts: Option<f32>,
    temp: Option<f32>,
}

/// The finer points of a stretch.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Details {
    pub readings: usize,
    /// Lowest and highest power, in watts.
    pub power: Option<(f32, f32)>,
    /// Voltage at the start and at the end.
    pub volts: Option<(f32, f32)>,
    /// Hottest reading, in °C.
    pub hottest: Option<f32>,
    /// Energy that went out of (or into) the battery, in Wh.
    pub wh: Option<f32>,
}

/// What a stretch on battery showed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drain {
    pub secs: f64,
    pub from: f32,
    pub to: f32,
    pub watts: Option<f32>,
    /// How long a full charge would last at this rate, in minutes.
    pub full_minutes: Option<f32>,
    /// The same for the battery when it was new.
    pub new_minutes: Option<f32>,
    pub details: Details,
}

/// What a stretch on the charger showed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Charging {
    pub secs: f64,
    pub from: f32,
    pub to: f32,
    pub watts: Option<f32>,
    /// The system's own estimate of the time until full, in minutes.
    pub until_full: Option<u32>,
    pub details: Details,
}

#[derive(Default)]
pub struct BatteryTest {
    pub running: bool,
    mode: Option<Mode>,
    samples: Vec<Sample>,
    full_wh: f32,
    design_wh: f32,
    until_full: Option<u32>,
    pub drain: Option<Drain>,
    pub charging: Option<Charging>,
    /// The biggest sudden drop seen: (before, after).
    pub jump: Option<(f32, f32)>,
}

/// All batteries as one: (mode, charge 0..1, watts, full capacity in Wh).
fn combine(batteries: &[Battery]) -> Option<(Mode, f32, Option<f32>, f32)> {
    let first = batteries.first()?;
    let full: f32 = batteries.iter().map(|b| b.full_wh).sum();
    let level = if full > 0.0 { batteries.iter().map(|b| b.charge * b.full_wh).sum::<f32>() / full } else { first.charge };
    let mode = if batteries.iter().any(|b| matches!(b.state, "On battery" | "Empty")) {
        Mode::Drain
    } else if batteries.iter().any(|b| b.state == "Charging") {
        Mode::Charge
    } else {
        Mode::Idle
    };
    let watts: Vec<f32> = batteries.iter().filter_map(|b| b.power_w).collect();
    Some((mode, level, (!watts.is_empty()).then(|| watts.iter().sum()), full))
}

impl BatteryTest {
    pub fn start(&mut self) {
        *self = Self { running: true, ..Self::default() };
    }

    pub fn stop(&mut self) {
        self.running = false;
    }

    /// Take a reading. `now` is wall-clock seconds.
    pub fn feed(&mut self, now: f64, batteries: &[Battery]) {
        if !self.running {
            return;
        }
        let Some((mode, level, watts, full)) = combine(batteries) else { return };
        let volts = batteries.iter().find_map(|b| b.voltage);
        let temp = batteries.iter().filter_map(|b| b.temperature_c).reduce(f32::max);
        let slept = self.samples.last().is_some_and(|s| now - s.at > GAP_SECS);
        // Plugging in or out starts a new stretch; earlier results stay.
        if self.mode != Some(mode) || slept {
            self.samples.clear();
            self.mode = Some(mode);
        }
        self.full_wh = full;
        self.design_wh = batteries.iter().map(|b| b.design_wh).sum();
        self.until_full = batteries.iter().filter_map(|b| b.minutes_left).max();
        if mode == Mode::Idle {
            return;
        }
        if let Some(prev) = self.samples.last() {
            if now - prev.at < 1.0 {
                return;
            }
            let fell = prev.level - level;
            if mode == Mode::Drain && fell >= JUMP && now - prev.at <= 30.0 && self.jump.is_none_or(|(a, b)| fell > a - b) {
                self.jump = Some((prev.level, level));
            }
        }
        self.samples.push(Sample { at: now, level, watts, volts, temp });
        if self.samples.len() > KEEP {
            self.samples.remove(0);
        }
        self.measure();
    }

    fn measure(&mut self) {
        let (Some(first), Some(last)) = (self.samples.first(), self.samples.last()) else { return };
        let secs = last.at - first.at;
        if secs < MIN_SECS {
            return;
        }
        let settled: Vec<f32> = self.samples.iter().filter(|s| s.at - first.at >= SETTLE_SECS).filter_map(|s| s.watts).collect();
        let watts = (!settled.is_empty()).then(|| settled.iter().sum::<f32>() / settled.len() as f32);
        let (from, to) = (first.level, last.level);
        let range = settled.iter().copied().fold(None, |r: Option<(f32, f32)>, w| Some(r.map_or((w, w), |(l, h)| (l.min(w), h.max(w)))));
        let changed = (from - to).abs();
        let details = Details {
            readings: self.samples.len(),
            power: range,
            volts: first.volts.zip(last.volts),
            hottest: self.samples.iter().filter_map(|s| s.temp).reduce(f32::max),
            wh: match watts {
                Some(w) => Some(w * (secs / 3600.0) as f32),
                None => (changed >= 0.01 && self.full_wh > 0.0).then(|| changed * self.full_wh),
            },
        };
        match self.mode {
            Some(Mode::Drain) => {
                // Power gives a precise figure quickly; the percentage alone needs a real drop.
                let full_minutes = match watts {
                    Some(w) if w > 0.3 && self.full_wh > 0.0 => Some(self.full_wh / w * 60.0),
                    _ => (from - to >= 0.02).then(|| (secs / 60.0) as f32 / (from - to)),
                };
                let worn = self.design_wh > self.full_wh && self.full_wh > 0.0;
                let new_minutes = full_minutes.filter(|_| worn).map(|m| m * self.design_wh / self.full_wh);
                self.drain = Some(Drain { secs, from, to, watts, full_minutes, new_minutes, details });
            }
            Some(Mode::Charge) => self.charging = Some(Charging { secs, from, to, watts, until_full: self.until_full, details }),
            _ => {}
        }
    }

    /// Lines for the report.
    pub fn report_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(d) = self.drain {
            lines.push(tr!("Battery drain test: {0}, from {1}% to {2}%", span(d.secs), pct(d.from), pct(d.to)));
            if let Some(w) = d.watts {
                lines.push(tr!("Average use while testing: {0} W", format!("{w:.1}")));
            }
            if let Some(m) = d.full_minutes {
                lines.push(tr!("A full charge would last about {0}", duration_text(m.round() as u32)));
            }
            if let Some(m) = d.new_minutes {
                lines.push(tr!("When the battery was new it would have lasted about {0}", duration_text(m.round() as u32)));
            }
            if let Some((lo, hi)) = d.details.power {
                lines.push(tr!("Power while testing: {0} to {1} W", format!("{lo:.1}"), format!("{hi:.1}")));
            }
            if let Some(c) = d.details.hottest {
                lines.push(tr!("Hottest battery temperature: {0} °C", format!("{c:.0}")));
            }
        }
        if let Some((w, secs)) = self.charging.and_then(|c| c.watts.map(|w| (w, c.secs))) {
            lines.push(tr!("Charging test: {0} W on average over {1}", format!("{w:.1}"), span(secs)));
        }
        if let Some((a, b)) = self.jump {
            lines.push(tr!("Sudden drop from {0}% to {1}%: the battery may be failing", pct(a), pct(b)));
        }
        lines
    }

    /// The card on the System page.
    pub fn ui(&mut self, ui: &mut egui::Ui, cjk: bool) {
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::card_title(ui, "Battery test", "バッテリーテスト", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.running { t("■ Stop") } else { t("▶ Start") };
                    if theme::fancy_button(ui, label, Vec2::new(110.0, 32.0), theme::ACCENT, theme::SILVER, true).clicked() {
                        if self.running {
                            self.stop();
                        } else {
                            self.start();
                        }
                    }
                });
            });
            theme::note(ui, t("Unplug the charger, press Start and leave it running for 5 to 10 minutes while using the computer as usual. Plug the charger in during the test to see how fast it charges."), 13.0);
            if self.running {
                let so_far = self.samples.first().zip(self.samples.last()).map_or(0.0, |(a, b)| b.at - a.at);
                let status = match self.mode {
                    Some(Mode::Drain) => tr!("● Testing on battery · {0}", span(so_far)),
                    Some(Mode::Charge) => tr!("● Charging · {0}", span(so_far)),
                    Some(Mode::Idle) => t("The battery is full or not charging: unplug the charger to test it.").into(),
                    None => t("Reading the battery…").into(),
                };
                ui.add_space(6.0);
                ui.label(egui::RichText::new(status).font(theme::bold(14.0)).color(Color32::WHITE));
            }
            self.results(ui);
            if self.samples.len() >= 2 {
                ui.add_space(8.0);
                ui.columns(2, |cols| {
                    let start = self.samples[0].at;
                    let levels: Vec<(f64, f32)> = self.samples.iter().map(|s| (s.at - start, s.level * 100.0)).collect();
                    chart(&mut cols[0], t("Charge"), "%", &levels, 5.0);
                    let watts: Vec<(f64, f32)> = self.samples.iter().filter_map(|s| s.watts.map(|w| (s.at - start, w))).collect();
                    if watts.len() >= 2 {
                        chart(&mut cols[1], t("Power"), "W", &watts, 4.0);
                    } else {
                        theme::note(&mut cols[1], t("This battery doesn't report its power."), 12.5);
                    }
                });
            }
        });
    }

    fn results(&self, ui: &mut egui::Ui) {
        if let Some(d) = self.drain {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(m) = d.full_minutes {
                    stat(ui, t("A full charge lasts about"), &duration_text(m.round() as u32));
                    stat(ui, t("Drain"), &tr!("{0}% per hour", format!("{:.0}", 6000.0 / m)));
                }
                if let Some(w) = d.watts {
                    stat(ui, t("Average use"), &format!("{w:.1} W"));
                }
                stat(ui, t("Measured"), &format!("{}% → {}%", pct(d.from), pct(d.to)));
            });
            if d.full_minutes.is_none() {
                theme::note(ui, t("The charge hasn't dropped enough to estimate yet: let it run longer."), 12.5);
            } else if d.secs < GOOD_SECS {
                theme::note(ui, t("Early estimate: run at least 5 minutes for a steadier figure."), 12.5);
            }
            let mut left = Vec::new();
            if let Some(m) = d.full_minutes {
                left.push((t("Time left from here"), tr!("about {0}", duration_text((m * d.to).round() as u32))));
            }
            if let Some(m) = d.new_minutes {
                left.push((t("When the battery was new"), tr!("about {0}", duration_text(m.round() as u32))));
            }
            if let Some(wh) = d.details.wh {
                left.push((t("Energy used"), format!("{wh:.2} Wh")));
            }
            details_grid(ui, "drain", left, d.secs, d.details);
        }
        if let Some(c) = self.charging {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(w) = c.watts {
                    stat(ui, t("Charging at"), &format!("{w:.1} W"));
                }
                stat(ui, t("Charged"), &format!("{}% → {}%", pct(c.from), pct(c.to)));
            });
            theme::note(ui, t("Charging slows down as the battery fills, so a low figure near full is normal."), 12.5);
            let mut left = Vec::new();
            if let Some(m) = c.until_full {
                left.push((t("Full in"), tr!("about {0}", duration_text(m))));
            }
            if let Some(wh) = c.details.wh {
                left.push((t("Energy added"), format!("{wh:.2} Wh")));
            }
            details_grid(ui, "charge", left, c.secs, c.details);
        }
        if let Some((a, b)) = self.jump {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(tr!("⚠ Sudden drop from {0}% to {1}%: a sign of a failing battery.", pct(a), pct(b)))
                    .font(theme::bold(14.0))
                    .color(theme::GLINT),
            );
        }
    }

    /// Dev: NYANSPECT_BATTEST_DEMO=drain|jump|charge fills in a finished test.
    pub fn apply_demo(&mut self) {
        let Ok(kind) = std::env::var("NYANSPECT_BATTEST_DEMO") else { return };
        self.start();
        // "live": start a real test (to check readings arrive).
        if kind == "live" {
            return;
        }
        let charging = kind == "charge";
        for i in 0..=72 {
            let x = i as f32 / 72.0;
            let mut level = if charging { 0.41 + 0.14 * x } else { 0.82 - 0.035 * x };
            if kind == "jump" && i > 40 {
                level -= 0.11;
            }
            let wobble = (i as f32 * 0.7).sin() * 1.1 + (i as f32 * 0.23).cos() * 0.8;
            let battery = Battery {
                charge: level,
                full_wh: 34.1,
                power_w: Some(if charging { 28.0 - 4.0 * x + wobble * 0.5 } else { 9.4 + wobble }),
                state: if charging { "Charging" } else { "On battery" },
                voltage: Some(if charging { 11.9 + 0.3 * x } else { 11.8 - 0.25 * x }),
                temperature_c: Some(30.0 + 4.0 * x),
                minutes_left: Some(48),
                ..crate::system::demo_battery()
            };
            self.feed(i as f64 * EVERY_SECS, &[battery]);
        }
        self.stop();
    }
}

/// The finer points under the headline figures, in two columns.
fn details_grid(ui: &mut egui::Ui, id: &str, left: Vec<(&str, String)>, secs: f64, d: Details) {
    let mut right = vec![(t("Test length"), tr!("{0} · {1} readings", span(secs), d.readings))];
    if let Some((lo, hi)) = d.power {
        right.push((t("Power range"), format!("{lo:.1} – {hi:.1} W")));
    }
    if let Some((a, b)) = d.volts {
        right.push((t("Voltage"), format!("{a:.2} V → {b:.2} V")));
    }
    if let Some(c) = d.hottest {
        right.push((t("Hottest"), format!("{c:.0} °C")));
    }
    ui.add_space(6.0);
    ui.columns(2, |cols| {
        for (i, rows) in [left, right].into_iter().enumerate() {
            egui::Grid::new(("bat-test", id, i)).num_columns(2).spacing([16.0, 4.0]).show(&mut cols[i], |ui| {
                for (k, v) in rows {
                    ui.label(egui::RichText::new(k).size(13.0).color(theme::TEXT_DIM));
                    ui.label(egui::RichText::new(v).size(13.0).color(Color32::WHITE));
                    ui.end_row();
                }
            });
        }
    });
}

/// One headline figure with its label.
fn stat(ui: &mut egui::Ui, label: &str, value: &str) {
    egui::Frame::new().fill(alpha(theme::SILVER, 0.10)).corner_radius(10).inner_margin(egui::Margin::symmetric(12, 6)).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.add(egui::Label::new(egui::RichText::new(label).size(12.0).color(theme::TEXT_DIM)).extend());
            ui.add(egui::Label::new(egui::RichText::new(value).font(theme::bold(18.0)).color(Color32::WHITE)).extend());
        });
    });
}

/// A small line chart of one measure over time; hover to read a point.
fn chart(ui: &mut egui::Ui, title: &str, unit: &str, points: &[(f64, f32)], min_span: f32) {
    ui.label(egui::RichText::new(format!("{title} ({unit})")).font(theme::bold(13.0)).color(Color32::WHITE));
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 110.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 10.0, Color32::from_rgb(10, 10, 12));
    let plot = Rect::from_min_max(rect.min + Vec2::new(40.0, 10.0), rect.max - Vec2::new(10.0, 18.0));
    let (lo, hi) = points.iter().fold((f32::MAX, f32::MIN), |(l, h), (_, v)| (l.min(*v), h.max(*v)));
    // Never zoom in so far that small noise looks like a cliff.
    let pad = ((min_span - (hi - lo)) / 2.0).max((hi - lo) * 0.08);
    let (lo, hi) = ((lo - pad).max(0.0), hi + pad);
    let end = points.last().map_or(1.0, |(t, _)| *t).max(1.0);
    let at = |(time, v): (f64, f32)| Pos2::new(plot.left() + (time / end) as f32 * plot.width(), plot.bottom() - (v - lo) / (hi - lo) * plot.height());
    for v in [lo, (lo + hi) / 2.0, hi] {
        let y = at((0.0, v)).y;
        p.line_segment([Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)], Stroke::new(1.0, alpha(theme::LIGHT, 0.08)));
        p.text(Pos2::new(plot.left() - 6.0, y), Align2::RIGHT_CENTER, format!("{v:.0}"), egui::FontId::proportional(11.0), theme::TEXT_DIM);
    }
    p.text(Pos2::new(plot.left(), rect.bottom() - 3.0), Align2::LEFT_BOTTOM, "0", egui::FontId::proportional(11.0), theme::TEXT_DIM);
    p.text(Pos2::new(plot.right(), rect.bottom() - 3.0), Align2::RIGHT_BOTTOM, span(end), egui::FontId::proportional(11.0), theme::TEXT_DIM);
    p.add(Shape::line(points.iter().map(|pt| at(*pt)).collect(), Stroke::new(2.0, theme::LIGHT)));
    if let Some(&last) = points.last() {
        p.circle_filled(at(last), 4.0, Color32::WHITE);
    }
    if let Some(pos) = resp.hover_pos() {
        let time = f64::from(((pos.x - plot.left()) / plot.width()).clamp(0.0, 1.0)) * end;
        if let Some(&near) = points.iter().min_by(|a, b| (a.0 - time).abs().total_cmp(&(b.0 - time).abs())) {
            let q = at(near);
            p.line_segment([Pos2::new(q.x, plot.top()), Pos2::new(q.x, plot.bottom())], Stroke::new(1.0, alpha(theme::LIGHT, 0.35)));
            p.circle_filled(q, 4.0, Color32::WHITE);
            resp.on_hover_ui_at_pointer(|ui| {
                ui.label(egui::RichText::new(format!("{:.1} {unit}", near.1)).font(theme::bold(13.0)));
                ui.label(egui::RichText::new(span(near.0)).size(12.0));
            });
        }
    }
}

/// "45 s", "3 min 20 s".
fn span(secs: f64) -> String {
    let s = secs.round() as u32;
    if s < 60 {
        tr!("{0} s", s)
    } else {
        tr!("{0} min {1} s", s / 60, s % 60)
    }
}

fn pct(x: f32) -> u32 {
    (x * 100.0).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(level: f32, state: &'static str, watts: Option<f32>) -> Battery {
        Battery { charge: level, state, power_w: watts, full_wh: 40.0, ..crate::system::demo_battery() }
    }

    fn run(test: &mut BatteryTest, from: f64, secs: f64, level: impl Fn(f64) -> f32, state: &'static str, watts: Option<f32>) {
        let mut t = 0.0;
        while t <= secs {
            test.feed(from + t, &[battery(level(t), state, watts)]);
            t += EVERY_SECS;
        }
    }

    #[test]
    fn power_gives_the_running_time() {
        let mut t = BatteryTest::default();
        t.start();
        run(&mut t, 0.0, 300.0, |s| 0.80 - (s as f32 / 300.0) * 0.02, "On battery", Some(10.0));
        let d = t.drain.unwrap();
        assert_eq!(d.watts, Some(10.0));
        assert!((d.full_minutes.unwrap() - 240.0).abs() < 0.1, "40 Wh at 10 W is 4 hours");
        assert!(t.jump.is_none() && t.charging.is_none());
        // demo battery: 50 Wh when new, 40 Wh now in this test.
        assert!((d.new_minutes.unwrap() - 300.0).abs() < 0.1);
        assert_eq!(d.details.power, Some((10.0, 10.0)));
        assert_eq!(d.details.readings, 61);
        assert!((d.details.wh.unwrap() - 10.0 * 300.0 / 3600.0).abs() < 0.001);
    }

    #[test]
    fn without_power_the_percentage_drop_is_used_once_big_enough() {
        let mut t = BatteryTest::default();
        t.start();
        run(&mut t, 0.0, 100.0, |_| 0.80, "On battery", None);
        assert_eq!(t.drain.unwrap().full_minutes, None);
        t.start();
        run(&mut t, 0.0, 600.0, |s| 0.80 - (s as f32 / 600.0) * 0.05, "On battery", None);
        assert!((t.drain.unwrap().full_minutes.unwrap() - 200.0).abs() < 1.0, "5% in 10 min");
    }

    #[test]
    fn plugging_in_measures_the_charger_and_keeps_the_drain_result() {
        let mut t = BatteryTest::default();
        t.start();
        run(&mut t, 0.0, 120.0, |_| 0.5, "On battery", Some(8.0));
        run(&mut t, 125.0, 120.0, |_| 0.5, "Charging", Some(30.0));
        assert_eq!(t.drain.unwrap().watts, Some(8.0));
        assert_eq!(t.charging.unwrap().watts, Some(30.0));
        // Full: nothing more to measure.
        t.feed(300.0, &[battery(1.0, "Fully charged", None)]);
        assert_eq!(t.mode, Some(Mode::Idle));
        assert!(t.charging.is_some());
    }

    #[test]
    fn sudden_drops_are_caught_but_sleep_is_not_one() {
        let mut t = BatteryTest::default();
        t.start();
        run(&mut t, 0.0, 60.0, |_| 0.60, "On battery", Some(9.0));
        t.feed(65.0, &[battery(0.45, "On battery", Some(9.0))]);
        assert_eq!(t.jump.map(|(a, b)| (pct(a), pct(b))), Some((60, 45)));
        t.start();
        run(&mut t, 0.0, 60.0, |_| 0.60, "On battery", Some(9.0));
        t.feed(4000.0, &[battery(0.40, "On battery", Some(9.0))]);
        assert!(t.jump.is_none(), "the computer slept");
        assert_eq!(t.samples.len(), 1);
    }
}
