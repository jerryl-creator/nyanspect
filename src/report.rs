//! Report tab: a summary of every test, which can be copied or saved as text or an image.

use crate::i18n::t;
use crate::theme::{self, alpha, Mascot};
use eframe::egui::{self, Color32, Vec2};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Frames to let the page settle after scrolling, before photographing it.
const SETTLE_FRAMES: u32 = 24;
/// Give up if a screenshot hasn't arrived after this many frames.
const GIVE_UP_FRAMES: u32 = 600;
/// Blank border above and below the saved image, in points.
const PAD: f32 = 16.0;

/// "Save as image" in progress: the page is scrolled one screenful at a time, each
/// screenful is photographed, and the pieces are joined into one picture.
struct Capture {
    path: PathBuf,
    /// Where the page is scrolled to for the current piece.
    offset: f32,
    frames: u32,
    requested: bool,
    shot: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
    canvas: Option<image::RgbaImage>,
    /// All pieces are in: scroll back to the top, then stop.
    done: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    NotTested,
    InProgress,
    Pass,
    Issue,
}

impl Status {
    fn badge(self) -> &'static str {
        t(match self {
            Status::NotTested => "– Not tested",
            Status::InProgress => "… In progress",
            Status::Pass => "✔ Pass",
            Status::Issue => "⚠ Issue found",
        })
    }
}

pub struct Section {
    pub title: &'static str,
    pub jp: &'static str,
    pub status: Status,
    pub lines: Vec<String>,
}

/// Info about this computer for the report header.
pub struct Header {
    pub renderer: String,
}

pub fn to_text(header: &Header, sections: &[Section]) -> String {
    let mut out = String::new();
    out.push_str(&tr!("Nyanspect {0} hardware report", env!("CARGO_PKG_VERSION")));
    out.push('\n');
    out.push_str(&format!("{} {}\n", t("Date:"), now_utc()));
    out.push_str(&format!("{} {} ({})\n", t("System:"), os_name(), std::env::consts::ARCH));
    out.push_str(&format!("{} {}\n", t("Graphics:"), header.renderer));
    out.push_str(&"=".repeat(48));
    out.push('\n');
    for s in sections {
        out.push_str(&format!("\n{}  {}\n", t(s.title), s.status.badge()));
        for l in &s.lines {
            out.push_str(&format!("  - {l}\n"));
        }
    }
    out.push_str(&format!("\n{} https://github.com/jerryl-creator/nyanspect\n", t("Made with Nyanspect:")));
    out
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        other => other,
    }
}

/// "YYYY-MM-DD HH:MM UTC" without pulling in a date library.
pub fn now_utc() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, (rem % 3600) / 60)
}

fn stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Copy the `[left, top, right, bottom]` part of a screenshot onto `canvas`, starting at row `at`.
fn paste(canvas: &mut image::RgbaImage, img: &egui::ColorImage, [left, top, right, bottom]: [usize; 4], at: usize) {
    for (row, y) in (top..bottom).enumerate() {
        for (col, x) in (left..right).enumerate() {
            let (cx, cy) = (col as u32, (at + row) as u32);
            if cx < canvas.width() && cy < canvas.height() {
                canvas.put_pixel(cx, cy, image::Rgba(img.pixels[y * img.size[0] + x].to_array()));
            }
        }
    }
}

/// Where saved reports go: Downloads, else Documents, else the home folder.
fn save_dir() -> PathBuf {
    dirs::download_dir().or_else(dirs::document_dir).or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Default)]
pub struct ReportTab {
    /// Feedback after copy/save, and when it happened.
    message: Option<(String, f64)>,
    capture: Option<Capture>,
    dev_saved: bool,
    /// Set when a quick check finishes: the steps that were skipped (English names).
    pub quick_done: Option<Vec<&'static str>>,
}

impl ReportTab {
    fn start_capture(&mut self, path: PathBuf) {
        // A message appearing or vanishing midway would move everything down.
        self.message = None;
        self.capture = Some(Capture { path, offset: 0.0, frames: 0, requested: false, shot: Default::default(), canvas: None, done: false });
    }

    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// Where the page must be scrolled while saving the image.
    pub fn capture_offset(&self) -> Option<f32> {
        self.capture.as_ref().map(|c| c.offset)
    }

    /// The user left the page: drop a half-taken picture.
    pub fn cancel_capture(&mut self) {
        self.capture = None;
    }

    /// Call after the page's scroll area is drawn: `view` is the visible part on screen,
    /// `height` the whole page, `offset` how far it's actually scrolled (all in points).
    pub fn capture_step(&mut self, ctx: &egui::Context, view: egui::Rect, height: f32, offset: f32) {
        let Some(c) = self.capture.as_mut() else { return };
        ctx.request_repaint();
        if c.done {
            self.capture = None;
            return;
        }
        c.frames += 1;
        if !c.requested {
            if c.frames >= SETTLE_FRAMES {
                c.requested = true;
                let (shot, ctx2) = (c.shot.clone(), ctx.clone());
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    if let Ok(mut s) = shot.lock() {
                        *s = Some(img);
                    }
                    ctx2.request_repaint();
                })));
            }
            return;
        }
        let Some(img) = c.shot.lock().ok().and_then(|mut s| s.take()) else {
            if c.frames > GIVE_UP_FRAMES {
                self.capture = None;
                self.message = Some((tr!("Couldn't save: {0}", "screenshot"), ctx.input(|i| i.time)));
            }
            return;
        };

        // Cut out the page (a little wider than the scroll area, for the card shadows)
        // and paste it where it belongs.
        let ppp = ctx.pixels_per_point();
        let px = |v: f32| (v * ppp).round().max(0.0) as usize;
        let (left, right) = (px(view.left() - PAD).min(img.size[0]), px(view.right() + PAD).min(img.size[0]));
        let (top, bottom) = (px(view.top()).min(img.size[1]), px(view.bottom().min(view.top() + height)).min(img.size[1]));
        let pad = px(PAD) as u32;
        let canvas = c.canvas.get_or_insert_with(|| {
            let corner = img.pixels.get(top * img.size[0] + left).map_or([0, 0, 0, 255], |p| p.to_array());
            image::RgbaImage::from_pixel((right - left) as u32, px(height) as u32 + 2 * pad, image::Rgba(corner))
        });
        paste(canvas, &img, [left, top, right, bottom], pad as usize + px(offset));

        let more = height - view.height() - offset > 0.5;
        if more {
            c.offset = (offset + view.height()).min(height - view.height());
            c.frames = 0;
            c.requested = false;
        } else {
            let text = match canvas.save(&c.path) {
                Ok(()) => tr!("Saved image to {0}", c.path.display()),
                Err(e) => tr!("Couldn't save: {0}", e),
            };
            c.done = true;
            c.offset = 0.0;
            self.message = Some((text, ctx.input(|i| i.time)));
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, mascot: &mut Mascot, cjk: bool, header: &Header, sections: &[Section]) {
        let now = ui.input(|i| i.time);
        // Dev check: NYANSPECT_SAVE_IMAGE=path saves the report image after a second.
        if let Ok(path) = std::env::var("NYANSPECT_SAVE_IMAGE") {
            if !self.dev_saved && now > 1.0 {
                self.dev_saved = true;
                self.start_capture(path.into());
            }
        }
        let count = |st: Status| sections.iter().filter(|s| s.status == st).count();
        let (pass, issue, tested) = (count(Status::Pass), count(Status::Issue), sections.len() - count(Status::NotTested));
        if tested == 0 {
            mascot.say(t("Run some tests and your report card appears here~"));
        } else if issue > 0 {
            mascot.say(tr!("{0} thing(s) need a look… see below (；ω；)", issue));
        } else {
            mascot.say(t("Here's your hardware report card~ ♪"));
        }

        let capturing = self.capturing();
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            // The saved picture gets a title where the buttons are on screen.
            if capturing {
                ui.label(egui::RichText::new(tr!("Nyanspect {0} hardware report", env!("CARGO_PKG_VERSION"))).font(theme::bold(20.0)).color(Color32::WHITE));
            }
            ui.horizontal(|ui| {
                if capturing {
                    return;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let b = Vec2::new(150.0, 34.0);
                    if theme::fancy_button(ui, t("Save as image"), b, theme::SILVER, theme::STEEL, true).clicked() {
                        self.start_capture(save_dir().join(format!("nyanspect-report-{}.png", stamp())));
                    }
                    ui.add_space(6.0);
                    if theme::fancy_button(ui, t("Save as text"), b, theme::LIGHT, theme::SILVER, true).clicked() {
                        let path = save_dir().join(format!("nyanspect-report-{}.txt", stamp()));
                        self.message = Some((
                            match std::fs::write(&path, to_text(header, sections)) {
                                Ok(()) => tr!("Saved to {0}", path.display()),
                                Err(e) => tr!("Couldn't save: {0}", e),
                            },
                            now,
                        ));
                    }
                    ui.add_space(6.0);
                    if theme::fancy_button(ui, t("Copy"), Vec2::new(100.0, 34.0), theme::ACCENT, theme::SILVER, true).clicked() {
                        ui.ctx().copy_text(to_text(header, sections));
                        self.message = Some((t("Copied! Paste it anywhere.").to_string(), now));
                    }
                });
            });
            ui.label(
                egui::RichText::new(format!(
                    "{}   ·   {} · {} · {}",
                    tr!("{0} passed · {1} with issues · {2} not tested", pass, issue, count(Status::NotTested)),
                    os_name(),
                    header.renderer,
                    now_utc()
                ))
                .color(theme::TEXT_DIM),
            );
            if let Some(skipped) = &self.quick_done {
                let text = if skipped.is_empty() {
                    t("✔ Quick check finished: every step was checked.").to_string()
                } else {
                    tr!("✔ Quick check finished. Skipped: {0}", skipped.iter().map(|s| t(s)).collect::<Vec<_>>().join(", "))
                };
                ui.label(egui::RichText::new(text).font(theme::bold(13.5)).color(Color32::WHITE));
            }
            if let Some((msg, at)) = &self.message {
                if now - at < 6.0 {
                    ui.label(egui::RichText::new(msg).font(theme::bold(13.0)).color(Color32::WHITE));
                }
            }
        });
        ui.add_space(12.0);

        // Two columns of section cards.
        ui.columns(2, |cols| {
            for (i, s) in sections.iter().enumerate() {
                let ui = &mut cols[i % 2];
                theme::card().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        theme::card_title(ui, s.title, s.jp, cjk);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (fill, text) = match s.status {
                                Status::Pass => (Color32::WHITE, theme::INK),
                                Status::Issue => (theme::GLINT, theme::INK),
                                Status::InProgress => (alpha(theme::SILVER, 0.35), Color32::WHITE),
                                Status::NotTested => (alpha(theme::SILVER, 0.15), theme::TEXT_DIM),
                            };
                            egui::Frame::new().fill(fill).corner_radius(12).inner_margin(egui::Margin::symmetric(10, 3)).show(ui, |ui| {
                                ui.label(egui::RichText::new(s.status.badge()).font(theme::bold(13.0)).color(text));
                            });
                        });
                    });
                    // Left-aligned (labels inside columns are justified, which spreads wrapped lines out).
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        for l in &s.lines {
                            ui.label(egui::RichText::new(format!("• {l}")).color(theme::TEXT));
                        }
                    });
                });
                ui.add_space(12.0);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_pieces_join_in_page_order() {
        // A 1-wide page of 5 rows seen through a 3-row window: rows 0-2, then 2-4.
        let piece = |rows: [u8; 3]| egui::ColorImage::new([1, 3], rows.iter().map(|v| Color32::from_gray(*v)).collect());
        let mut canvas = image::RgbaImage::new(1, 5);
        paste(&mut canvas, &piece([10, 11, 12]), [0, 0, 1, 3], 0);
        paste(&mut canvas, &piece([12, 13, 14]), [0, 0, 1, 3], 2);
        assert_eq!(canvas.pixels().map(|p| p.0[0]).collect::<Vec<_>>(), [10, 11, 12, 13, 14]);
    }

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_783), (2026, 11, 26));
    }

    #[test]
    fn text_report_lists_every_section() {
        let sections = vec![
            Section { title: "Keyboard", jp: "", status: Status::Pass, lines: vec!["104 / 104 keys".into()] },
            Section { title: "Mouse", jp: "", status: Status::NotTested, lines: vec![] },
        ];
        let t = to_text(&Header { renderer: "Test GPU".into() }, &sections);
        assert!(t.contains("Keyboard") && t.contains("✔ Pass") && t.contains("104 / 104 keys"));
        assert!(t.contains("Mouse") && t.contains("Not tested"));
        assert!(t.contains("Graphics: Test GPU"));
    }
}
