//! System page: which computer this is (model, serial number, specs) and how healthy its
//! battery is. Everything is read in a background thread, so the window never stalls.
//!
//! Model and serial number come from the firmware (SMBIOS/DMI): sysfs on Linux, the raw
//! SMBIOS table on Windows. CPU, memory and OS come from `sysinfo`, drives and their health
//! from drives.rs, batteries from `starship-battery`.

use crate::drives::{self, Drive, Verdict};
use crate::i18n::t;
use crate::report::{Section, Status};
use crate::theme::{self, alpha, Mascot};
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Below this share of its original capacity a battery counts as worn (the usual threshold
/// for "consider replacing it").
pub const GOOD_HEALTH: f32 = 0.80;

#[derive(Clone, Debug, PartialEq)]
pub enum Serial {
    Known(String),
    /// Linux only lets administrators read it.
    NeedsAdmin,
    NotSet,
}

#[derive(Clone, Debug)]
pub struct Info {
    pub model: Option<String>,
    pub serial: Serial,
    pub bios: Option<String>,
    pub os: String,
    pub cpu: Option<String>,
    pub cores: Option<usize>,
    pub threads: usize,
    pub ram_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Battery {
    pub name: String,
    /// Full-charge capacity ÷ design capacity (None if the battery doesn't say).
    pub health: Option<f32>,
    pub full_wh: f32,
    pub design_wh: f32,
    /// 0..1
    pub charge: f32,
    pub state: &'static str,
    pub cycles: Option<u32>,
    pub vendor: Option<String>,
    /// The model name: on many laptops this is the battery's part number (e.g. "L19M3PF4").
    pub model: Option<String>,
    pub serial: Option<String>,
    /// "Li-ion", "Li-polymer"…
    pub chemistry: Option<&'static str>,
    pub voltage: Option<f32>,
    /// Watts flowing in (charging) or out (on battery).
    pub power_w: Option<f32>,
    pub temperature_c: Option<f32>,
    /// Minutes until full (charging) or empty (on battery).
    pub minutes_left: Option<u32>,
    /// The laptop stops charging at this percentage (a battery-care setting).
    pub charge_limit: Option<u32>,
}

impl Battery {
    pub fn worn(&self) -> bool {
        self.health.is_some_and(|h| h < GOOD_HEALTH)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuKind {
    Integrated,
    Discrete,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gpu {
    pub name: String,
    pub kind: GpuKind,
}

/// Every GPU the graphics library found at startup (filled in while the app picks one to draw with).
pub static GPUS: std::sync::OnceLock<Vec<Gpu>> = std::sync::OnceLock::new();

/// One adapter as the graphics library reports it: name, PCI vendor and device IDs, kind,
/// and whether it's the OpenGL backend (whose names and IDs are less reliable).
pub struct AdapterSeen {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub kind: Option<GpuKind>,
    pub gl: bool,
}

/// The same GPU shows up once per graphics API (Vulkan, OpenGL, DirectX…): keep one entry each,
/// preferring the non-OpenGL name. Software renderers (kind None) are left out.
pub fn unique_gpus(seen: &[AdapterSeen]) -> Vec<Gpu> {
    let mut out: Vec<(u32, u32, Gpu)> = Vec::new();
    let mut ordered: Vec<&AdapterSeen> = seen.iter().filter(|a| a.kind.is_some()).collect();
    ordered.sort_by_key(|a| a.gl);
    for a in ordered {
        let same = |(v, d, g): &(u32, u32, Gpu)| {
            if a.vendor != 0 && *v != 0 {
                *v == a.vendor && (a.device == 0 || *d == 0 || *d == a.device)
            } else {
                g.name == a.name
            }
        };
        if !out.iter().any(same) {
            let name = a.name.replace("(R)", "").replace("(TM)", "").split_whitespace().collect::<Vec<_>>().join(" ");
            out.push((a.vendor, a.device, Gpu { name, kind: a.kind.unwrap_or(GpuKind::Other) }));
        }
    }
    out.into_iter().map(|(_, _, g)| g).collect()
}

/// The GPUs to list: what the graphics library found, plus (Linux) any GPU it couldn't use
/// because no driver is loaded. Falls back to the renderer's own name.
fn gpu_list(renderer: &str) -> Vec<Gpu> {
    let mut gpus = GPUS.get().cloned().unwrap_or_default();
    // Looked up once: this scans every PCI device, and the report is built on every frame.
    static DRIVERLESS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    let vendors = DRIVERLESS.get_or_init(|| driverless_gpus(&gpus));
    gpus.extend(vendors.iter().map(|v| Gpu {
        name: tr!("{0} GPU (no driver loaded)", v),
        kind: if *v == "Intel" { GpuKind::Integrated } else { GpuKind::Discrete },
    }));
    if gpus.is_empty() && !renderer.is_empty() && renderer != "?" {
        gpus.push(Gpu { name: renderer.split(" · ").next().unwrap_or(renderer).to_string(), kind: GpuKind::Other });
    }
    gpus
}

/// Rows for the Specs card and report: "Integrated GPU" / "Discrete GPU" when the computer has
/// both kinds, otherwise just "GPU".
pub fn gpu_rows(gpus: &[Gpu]) -> Vec<(&'static str, String)> {
    let both = gpus.iter().any(|g| g.kind == GpuKind::Integrated) && gpus.iter().any(|g| g.kind == GpuKind::Discrete);
    let mut sorted: Vec<&Gpu> = gpus.iter().collect();
    sorted.sort_by_key(|g| match g.kind {
        GpuKind::Integrated => 0,
        GpuKind::Discrete => 1,
        GpuKind::Other => 2,
    });
    sorted
        .into_iter()
        .map(|g| {
            let label = match (both, g.kind) {
                (true, GpuKind::Integrated) => "Integrated GPU",
                (true, GpuKind::Discrete) => "Discrete GPU",
                _ => "GPU",
            };
            (label, g.name.clone())
        })
        .collect()
}

/// Makers of the GPUs that have no driver.
#[cfg(target_os = "linux")]
fn driverless_gpus(known: &[Gpu]) -> Vec<&'static str> {
    // A display controller with no kernel driver bound never reaches the graphics library.
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/sys/bus/pci/devices") else { return out };
    for e in dir.flatten() {
        let read = |f: &str| std::fs::read_to_string(e.path().join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
        // PCI class 0x03xxxx = display controller.
        if !read("class").starts_with("0x03") || e.path().join("driver").exists() {
            continue;
        }
        let vendor = match read("vendor").as_str() {
            "0x10de" => "NVIDIA",
            "0x1002" => "AMD",
            "0x8086" => "Intel",
            _ => "",
        };
        if vendor.is_empty() || known.iter().any(|g| g.name.to_ascii_lowercase().contains(&vendor.to_ascii_lowercase())) {
            continue;
        }
        out.push(vendor);
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn driverless_gpus(_known: &[Gpu]) -> Vec<&'static str> {
    Vec::new()
}

enum Msg {
    Info(Info),
    Drives(Vec<Drive>),
    Batteries(Result<Vec<Battery>, String>),
    /// A battery test reading, with the wall-clock time it was taken.
    Sample(f64, Vec<Battery>),
}

pub struct SystemPage {
    info: Option<Info>,
    batteries: Option<Result<Vec<Battery>, String>>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// When the battery was last asked for (it's re-read every few seconds on this page).
    battery_asked: f64,
    battery_pending: bool,
    /// None until they've been read.
    drives: Option<Vec<Drive>>,
    drives_asked: f64,
    drives_pending: bool,
    /// The page has been opened: until then it doesn't count as checked.
    viewed: bool,
    copied_at: Option<f64>,
    pub test: crate::battery_test::BatteryTest,
    /// Tells the battery test's reading thread to stop.
    sampler: Option<Arc<AtomicBool>>,
}

impl SystemPage {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        let worker = tx.clone();
        std::thread::Builder::new()
            .name("system-info".into())
            .spawn(move || {
                let _ = worker.send(Msg::Batteries(read_batteries()));
                let _ = worker.send(Msg::Info(collect()));
                let _ = worker.send(Msg::Drives(drives::read()));
            })
            .ok();
        let mut test = crate::battery_test::BatteryTest::default();
        test.apply_demo();
        Self { info: None, batteries: None, tx, rx, battery_asked: 0.0, battery_pending: true, drives: None, drives_asked: 0.0, drives_pending: true, viewed: false, copied_at: None, test, sampler: None }
    }

    /// Pick up results from the background thread (called every frame, so the report has them
    /// even if this page was never opened).
    pub fn pull(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Info(i) => self.info = Some(i),
                Msg::Drives(d) => {
                    self.drives = Some(d);
                    self.drives_pending = false;
                }
                Msg::Batteries(b) => {
                    self.batteries = Some(b);
                    self.battery_pending = false;
                }
                Msg::Sample(at, b) => {
                    self.test.feed(at, &b);
                    self.batteries = Some(Ok(b));
                }
            }
        }
    }

    /// Start or stop the battery test's reading thread to match the test. Called every
    /// frame, on every page. Reading on its own thread means a minimised window (which
    /// stops drawing) misses nothing.
    pub fn tick(&mut self, ctx: &egui::Context) {
        if !self.test.running {
            if let Some(stop) = self.sampler.take() {
                stop.store(true, Ordering::Relaxed);
            }
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        if self.sampler.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.sampler = Some(stop.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(b) = read_batteries() {
                    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                    if tx.send(Msg::Sample(at, b)).is_err() {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs_f64(crate::battery_test::EVERY_SECS));
            }
        });
    }

    fn refresh_battery(&mut self, now: f64) {
        if self.battery_pending {
            return;
        }
        self.battery_pending = true;
        self.battery_asked = now;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Batteries(read_batteries()));
        });
    }

    fn refresh_drives(&mut self, now: f64) {
        if self.drives_pending {
            return;
        }
        self.drives_pending = true;
        self.drives_asked = now;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Drives(drives::read()));
        });
    }

    fn drives(&self) -> &[Drive] {
        self.drives.as_deref().unwrap_or_default()
    }

    pub fn clear_results(&mut self) {
        self.viewed = false;
        self.test = Default::default();
    }

    fn batteries(&self) -> &[Battery] {
        match &self.batteries {
            Some(Ok(b)) => b,
            _ => &[],
        }
    }

    /// The serial number for the Home page: the number itself, or why there isn't one.
    pub fn serial_text(&self) -> Option<(String, bool)> {
        self.info.as_ref().map(|i| match &i.serial {
            Serial::Known(s) => (s.clone(), true),
            Serial::NeedsAdmin => (t("needs administrator rights to read").to_string(), false),
            Serial::NotSet => (t("not set by the maker").to_string(), false),
        })
    }

    /// A pill that copies the serial number, reading "Copied!" for a moment afterwards.
    pub fn copy_serial_button(&mut self, ui: &mut egui::Ui, label: &str, size: Vec2) {
        let now = ui.input(|i| i.time);
        let Some(Serial::Known(serial)) = self.info.as_ref().map(|i| i.serial.clone()) else { return };
        let copied = self.copied_at.is_some_and(|at| now - at < 2.5);
        let text = if copied { t("Copied!") } else { label };
        if theme::fancy_button(ui, text, size, theme::LIGHT, theme::SILVER, true).clicked() {
            ui.ctx().copy_text(serial);
            self.copied_at = Some(now);
        }
        if copied {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
        }
    }

    /// The model name for the Home page, once known.
    pub fn model(&mut self) -> Option<String> {
        self.pull();
        self.info.as_ref().and_then(|i| i.model.clone())
    }

    pub fn report(&self) -> Section {
        let worn = self.batteries().iter().any(Battery::worn);
        let status = if !self.viewed {
            Status::NotTested
        } else if self.info.is_none() || self.drives.is_none() {
            Status::InProgress
        } else if worn || self.drives().iter().any(|d| d.verdict().bad()) || self.test.jump.is_some() {
            Status::Issue
        } else {
            Status::Pass
        };
        let mut lines = Vec::new();
        if let Some(i) = &self.info {
            lines.push(tr!("Model: {0}", i.model.as_deref().unwrap_or(t("unknown"))));
            lines.push(serial_line(&i.serial));
            lines.push(tr!("Processor: {0}", cpu_text(i)));
            lines.push(tr!("Memory: {0}", ram_text(i.ram_bytes)));
            for (label, name) in gpu_rows(&gpu_list("")) {
                lines.push(format!("{}: {name}", t(label)));
            }
            for d in self.drives() {
                lines.push(tr!("Drive: {0}", d.text()));
                lines.extend(d.report_line());
                if d.verdict() == Verdict::Failing {
                    lines.push(t("This drive reports that it is failing: back up everything on it now.").into());
                }
            }
            lines.push(tr!("Operating system: {0}", i.os));
            if let Some(b) = &i.bios {
                lines.push(tr!("BIOS: {0}", b));
            }
        }
        match &self.batteries {
            Some(Ok(bs)) if bs.is_empty() => lines.push(t("Battery: none found (desktop PC?)").into()),
            Some(Ok(bs)) => {
                for b in bs {
                    lines.push(match b.health {
                        Some(h) => tr!("Battery health: {0}% ({1} of {2} Wh when new)", pct(h), wh(b.full_wh), wh(b.design_wh)),
                        None => t("Battery health: not reported by the battery").into(),
                    });
                    if let Some(c) = b.cycles {
                        lines.push(tr!("Charge cycles: {0}", c));
                    }
                    let id: Vec<String> = [b.vendor.clone(), b.model.clone(), b.chemistry.map(str::to_string)].into_iter().flatten().collect();
                    if !id.is_empty() {
                        lines.push(tr!("Battery: {0}", id.join(" · ")));
                    }
                    if let Some(sn) = &b.serial {
                        lines.push(tr!("Battery serial number: {0}", sn));
                    }
                    if b.worn() {
                        lines.push(t("The battery holds under 80% of its original charge: expect noticeably shorter battery life.").into());
                    }
                }
            }
            Some(Err(e)) => lines.push(tr!("Battery: couldn't read it ({0})", e)),
            None => {}
        }
        lines.extend(self.test.report_lines());
        Section { title: "System", jp: "システム", status, lines }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, mascot: &mut Mascot, cjk: bool, renderer: &str) {
        let now = ui.input(|i| i.time);
        self.viewed = true;
        self.pull();
        if now - self.battery_asked > 10.0 {
            self.refresh_battery(now);
        }
        if now - self.drives_asked > 30.0 {
            self.refresh_drives(now);
        }
        // Battery charge changes slowly: a repaint every couple of seconds keeps it current.
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));

        let worn = self.batteries().iter().any(Battery::worn);
        if self.info.is_none() {
            mascot.say(t("Peeking inside this computer…"));
        } else if self.drives().iter().any(|d| d.verdict() == Verdict::Failing) {
            mascot.say(t("Back up your files, this drive is failing! (>_<)"));
        } else if worn {
            mascot.say(t("This battery is getting tired… (；ω；)"));
        } else {
            mascot.say(t("Here's what's inside this computer~ ♪"));
        }

        let Some(info) = self.info.clone() else {
            theme::card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(t("Reading the computer's details…"));
                });
            });
            return;
        };

        // Big model name.
        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new(t("This computer")).font(theme::bold(13.0)).color(theme::TEXT_DIM));
            ui.label(egui::RichText::new(info.model.as_deref().unwrap_or(t("Unknown model"))).font(theme::bold(26.0)).color(Color32::WHITE));
            ui.add_space(2.0);
            ui.label(egui::RichText::new(&info.os).size(14.0).color(theme::TEXT));
        });
        ui.add_space(12.0);

        let screen = ui.ctx().input(|i| i.viewport().monitor_size).map(|s| s * ui.ctx().pixels_per_point());
        ui.columns(2, |cols| {
            theme::card().show(&mut cols[0], |ui| {
                ui.set_min_width(ui.available_width());
                theme::card_title(ui, "Identity", "本体情報", cjk);
                let mut rows: Vec<(&str, String)> = vec![(t("Model"), info.model.clone().unwrap_or_else(|| t("unknown").into()))];
                let serial = match &info.serial {
                    Serial::Known(s) => s.clone(),
                    Serial::NeedsAdmin => t("needs administrator rights to read").into(),
                    Serial::NotSet => t("not set by the maker").into(),
                };
                rows.push((t("Serial number"), serial));
                if let Some(b) = &info.bios {
                    rows.push((t("BIOS"), b.clone()));
                }
                rows.push((t("Operating system"), info.os.clone()));
                grid(ui, "sys-id", &rows);
                if matches!(info.serial, Serial::Known(_)) {
                    ui.add_space(10.0);
                    ui.vertical_centered(|ui| self.copy_serial_button(ui, t("Copy serial number"), Vec2::new(200.0, 32.0)));
                }
            });
            theme::card().show(&mut cols[1], |ui| {
                ui.set_min_width(ui.available_width());
                theme::card_title(ui, "Specs", "スペック", cjk);
                let mut rows = vec![(t("Processor"), cpu_text(&info)), (t("Memory"), ram_text(info.ram_bytes))];
                for (label, name) in gpu_rows(&gpu_list(renderer)) {
                    rows.push((t(label), name));
                }
                rows.push((t("Screen"), screen.map_or("?".into(), |s| format!("{:.0} × {:.0}", s.x, s.y))));
                match self.drives.as_deref() {
                    None => rows.push((t("Drives"), "…".into())),
                    Some([]) => rows.push((t("Drives"), t("none found").into())),
                    Some(list) => rows.extend(list.iter().enumerate().map(|(i, d)| (if i == 0 { t("Drives") } else { "" }, d.text()))),
                }
                grid(ui, "sys-specs", &rows);
            });
        });
        if !self.drives().is_empty() {
            ui.add_space(12.0);
            theme::card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                theme::card_title(ui, "Drive health", "ドライブの状態", cjk);
                for (i, d) in self.drives().iter().enumerate() {
                    if i > 0 {
                        ui.add_space(12.0);
                    }
                    drive_ui(ui, i, d);
                }
                ui.add_space(8.0);
                theme::note(ui, t("Life left is the drive's own estimate from how much has been written to it. Hard drives don't wear that way: for them, bad sectors are the warning sign."), 12.5);
            });
        }
        ui.add_space(12.0);

        theme::card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::card_title(ui, "Battery", "バッテリー", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::fancy_button(ui, t("↻ Refresh"), Vec2::new(110.0, 32.0), theme::SILVER, theme::STEEL, !self.battery_pending).clicked() {
                        self.refresh_battery(now);
                    }
                });
            });
            match self.batteries.clone() {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.label(tr!("Couldn't read the battery: {0}", e));
                }
                Some(Ok(bs)) if bs.is_empty() => {
                    ui.label(egui::RichText::new(t("No battery found: this looks like a desktop PC.")).size(14.0).color(theme::TEXT));
                }
                Some(Ok(bs)) => {
                    for (i, b) in bs.iter().enumerate() {
                        if i > 0 {
                            ui.add_space(14.0);
                        }
                        battery_ui(ui, b);
                    }
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(t(
                            "Health compares how much charge the battery holds now with when it was new. Under 80% means noticeably shorter battery life.",
                        ))
                        .size(12.5)
                        .color(theme::TEXT_DIM),
                    );
                }
            }
        });
        if !self.batteries().is_empty() {
            ui.add_space(12.0);
            self.test.ui(ui, cjk);
        }
    }
}

/// A big figure with what it is and a verdict pill beside it.
fn health_head(ui: &mut egui::Ui, big: &str, size: f32, label: &str, verdict: &str, bad: bool, known: bool) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(big).font(theme::bold(size)).color(Color32::WHITE));
        ui.vertical(|ui| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(label).font(theme::bold(14.0)).color(theme::TEXT_DIM));
            egui::Frame::new()
                .fill(if bad { theme::GLINT } else { alpha(theme::SILVER, 0.2) })
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(8, 1))
                .show(ui, |ui| {
                    let ink = if bad { theme::INK } else if known { Color32::WHITE } else { theme::TEXT_DIM };
                    let text = if bad { format!("⚠ {verdict}") } else { verdict.to_string() };
                    ui.label(egui::RichText::new(text).font(theme::bold(13.0)).color(ink));
                });
        });
    });
}

fn drive_ui(ui: &mut egui::Ui, index: usize, d: &Drive) {
    let verdict = d.verdict();
    let health = d.health.clone().unwrap_or_default();
    let big = match (health.life_left(), verdict) {
        (Some(l), _) => format!("{l}%"),
        (None, Verdict::Unknown) => "?".into(),
        (None, v) if v.bad() => "⚠".into(),
        (None, _) => "✔".into(),
    };
    let mut wear = Vec::new();
    if let Some(l) = health.life_left() {
        wear.push((t("Life left"), format!("{l}%")));
    }
    if let Some(b) = health.written_bytes {
        wear.push((t("Written so far"), drives::size_text(b)));
    }
    if let Some(n) = health.media_errors {
        wear.push((t("Data errors"), if n == 0 { t("none").into() } else { n.to_string() }));
    }
    if let Some(n) = health.bad_sectors {
        wear.push((t("Bad sectors"), if n == 0 { t("none").into() } else { n.to_string() }));
    }
    let mut used = Vec::new();
    if let Some(n) = health.hours {
        used.push((t("Hours used"), tr!("{0} (about {1} days)", n, n / 24)));
    }
    if let Some(n) = health.power_cycles {
        used.push((t("Times switched on"), n.to_string()));
    }
    if let Some(c) = health.temperature_c {
        used.push((t("Temperature"), format!("{c:.0} °C")));
    }
    let head = |ui: &mut egui::Ui| health_head(ui, &big, 34.0, &d.text(), verdict.text(), verdict.bad(), verdict != Verdict::Unknown);
    // The details sit beside the name if a long one fits, otherwise under it.
    let beside = ui.available_width() > 1200.0;
    if !beside {
        head(ui);
        if wear.is_empty() && used.is_empty() {
            return;
        }
        ui.add_space(4.0);
    }
    ui.columns(if beside { 3 } else { 2 }, |cols| {
        if beside {
            head(&mut cols[0]);
        }
        let n = cols.len();
        grid(&mut cols[n - 2], ("sys-drive-wear", index), &wear);
        grid(&mut cols[n - 1], ("sys-drive-use", index), &used);
    });
}

fn battery_ui(ui: &mut egui::Ui, b: &Battery) {
    let verdict = match b.health {
        Some(h) if h >= GOOD_HEALTH => t("Good"),
        Some(h) if h >= 0.6 => t("Worn"),
        Some(_) => t("Replace soon"),
        None => t("Not reported"),
    };
    let big = b.health.map_or("?".to_string(), |h| format!("{}%", pct(h)));
    health_head(ui, &big, 40.0, t("Battery health"), verdict, b.worn(), b.health.is_some());
    // Gauge: capacity now against capacity when new, with the 80% line marked.
    if let Some(h) = b.health {
        ui.add_space(4.0);
        let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 14.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(bar, 7.0, Color32::from_rgb(34, 34, 38));
        let fill = Rect::from_min_size(bar.min, Vec2::new(bar.width() * h.clamp(0.0, 1.0), bar.height()));
        if fill.width() > 2.0 {
            theme::hgradient(p, fill, 7.0, theme::STEEL, if b.worn() { theme::SILVER } else { Color32::WHITE });
        }
        let x = bar.left() + bar.width() * GOOD_HEALTH;
        p.line_segment([Pos2::new(x, bar.top() - 3.0), Pos2::new(x, bar.bottom() + 3.0)], Stroke::new(1.5, alpha(theme::LIGHT, 0.7)));
        p.text(Pos2::new(x, bar.bottom() + 4.0), egui::Align2::CENTER_TOP, "80%", egui::FontId::proportional(11.0), theme::TEXT_DIM);
        ui.add_space(14.0);
    }
    let not_reported = || t("not reported").to_string();
    let mut now_rows = Vec::new();
    if b.design_wh > 0.0 {
        now_rows.push((t("Holds now"), format!("{} Wh", wh(b.full_wh))));
        now_rows.push((t("When new"), format!("{} Wh", wh(b.design_wh))));
    }
    now_rows.push((t("Charge cycles"), b.cycles.map_or_else(not_reported, |c| c.to_string())));
    now_rows.push((t("Charge now"), format!("{}% · {}", pct(b.charge), t(b.state))));
    if let Some(w) = b.power_w {
        let text = if b.state == "Charging" { tr!("charging at {0} W", format!("{w:.1}")) } else { tr!("using {0} W", format!("{w:.1}")) };
        now_rows.push((t("Power"), text));
    }
    if let Some(m) = b.minutes_left {
        let time = duration_text(m);
        now_rows.push((t("Time left"), if b.state == "Charging" { tr!("{0} until full", time) } else { tr!("{0} until empty", time) }));
    }
    if let Some(l) = b.charge_limit {
        now_rows.push((t("Charge limit"), tr!("stops at {0}% (battery-care setting)", l)));
    }

    let mut id_rows = vec![
        (t("Maker"), b.vendor.clone().unwrap_or_else(not_reported)),
        (t("Model / part number"), b.model.clone().unwrap_or_else(not_reported)),
        (t("Serial number"), b.serial.clone().unwrap_or_else(not_reported)),
        (t("Chemistry"), b.chemistry.map_or_else(not_reported, str::to_string)),
    ];
    if let Some(v) = b.voltage {
        id_rows.push((t("Voltage"), format!("{v:.2} V")));
    }
    if let Some(c) = b.temperature_c {
        id_rows.push((t("Temperature"), format!("{c:.0} °C")));
    }
    ui.columns(2, |cols| {
        grid(&mut cols[0], ("sys-bat-now", b.name.as_str()), &now_rows);
        grid(&mut cols[1], ("sys-bat-id", b.name.as_str()), &id_rows);
    });
}

/// "2 h 15 min" / "48 min".
pub(crate) fn duration_text(minutes: u32) -> String {
    let (h, m) = (minutes / 60, minutes % 60);
    if h == 0 { tr!("{0} min", m) } else { tr!("{0} h {1} min", h, m) }
}

fn grid(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, rows: &[(&str, String)]) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(egui::RichText::new(*k).size(13.5).color(theme::TEXT_DIM));
            ui.add(egui::Label::new(egui::RichText::new(v).size(13.5).color(Color32::WHITE)).wrap());
            ui.end_row();
        }
    });
}

fn serial_line(s: &Serial) -> String {
    match s {
        Serial::Known(s) => tr!("Serial number: {0}", s),
        Serial::NeedsAdmin => t("Serial number: needs administrator rights to read").into(),
        Serial::NotSet => t("Serial number: not set by the maker").into(),
    }
}

fn cpu_text(i: &Info) -> String {
    let name = i.cpu.clone().unwrap_or_else(|| t("unknown").into());
    match i.cores {
        Some(c) if c != i.threads => tr!("{0} ({1} cores, {2} threads)", name, c, i.threads),
        Some(c) => tr!("{0} ({1} cores)", name, c),
        None => name,
    }
}

/// Installed memory, rounded up to a size you can actually buy (some is reserved for
/// graphics and firmware), plus what the OS can use.
fn ram_text(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    tr!("{0} GB ({1} GB usable)", installed_gb(gib), format!("{gib:.1}"))
}

fn installed_gb(gib: f64) -> u32 {
    const SIZES: [u32; 14] = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128];
    SIZES.iter().copied().find(|s| f64::from(*s) >= gib - 0.05).unwrap_or_else(|| gib.ceil() as u32)
}

fn pct(x: f32) -> u32 {
    (x * 100.0).round().max(0.0) as u32
}

fn wh(x: f32) -> String {
    format!("{x:.1}")
}

// ---------------------------------------------------------------- reading the details

/// Firmware (SMBIOS/DMI) strings.
#[derive(Default, Debug, PartialEq)]
struct Dmi {
    vendor: Option<String>,
    product: Option<String>,
    version: Option<String>,
    serial: Option<String>,
    board_vendor: Option<String>,
    board_name: Option<String>,
    board_serial: Option<String>,
    bios_version: Option<String>,
    bios_date: Option<String>,
    /// The serial couldn't be read (Linux without root).
    serial_denied: bool,
}

/// Placeholder text makers leave in the firmware.
fn clean(s: &str) -> Option<String> {
    let s = s.trim().trim_matches(char::from(0)).trim();
    let l = s.to_ascii_lowercase();
    const JUNK: [&str; 16] = [
        "",
        "to be filled by o.e.m.",
        "default string",
        "system product name",
        "system manufacturer",
        "system serial number",
        "system version",
        "not applicable",
        "not specified",
        "none",
        "n/a",
        "invalid",
        "0123456789",
        "123456789",
        "o.e.m.",
        "oem",
    ];
    if JUNK.contains(&l.as_str()) || l.chars().all(|c| c == '0' || c == ' ' || c == '.' || c == 'x') {
        None
    } else {
        Some(s.to_string())
    }
}

fn short_vendor(v: &str) -> String {
    let l = v.to_ascii_lowercase();
    let known = [
        ("asustek", "ASUS"),
        ("hewlett-packard", "HP"),
        ("hp", "HP"),
        ("lenovo", "Lenovo"),
        ("dell", "Dell"),
        ("micro-star", "MSI"),
        ("acer", "Acer"),
        ("gigabyte", "Gigabyte"),
        ("microsoft", "Microsoft"),
        ("samsung", "Samsung"),
        ("apple", "Apple"),
        ("huawei", "Huawei"),
        ("xiaomi", "Xiaomi"),
        ("toshiba", "Toshiba"),
        ("dynabook", "Dynabook"),
        ("fujitsu", "Fujitsu"),
        ("razer", "Razer"),
        ("asrock", "ASRock"),
        ("framework", "Framework"),
    ];
    known.iter().find(|(k, _)| l.starts_with(k)).map_or_else(|| v.to_string(), |(_, n)| n.to_string())
}

impl Dmi {
    fn model(&self) -> Option<String> {
        let vendor = self.vendor.as_deref().or(self.board_vendor.as_deref()).map(short_vendor);
        let with_vendor = |name: &str| match &vendor {
            Some(v) if !name.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => format!("{v} {name}"),
            _ => name.to_string(),
        };
        // Lenovo puts the machine type in the product name and the real name in the version.
        if vendor.as_deref() == Some("Lenovo") {
            if let (Some(p), Some(v)) = (&self.product, &self.version) {
                return Some(format!("{} ({p})", with_vendor(v)));
            }
        }
        if let Some(p) = &self.product {
            return Some(with_vendor(&p.replace('_', " ")));
        }
        // Self-built desktops: name the motherboard.
        self.board_name.as_ref().map(|b| tr!("{0} (motherboard)", with_vendor(b)))
    }

    fn serial(&self) -> Serial {
        match (&self.serial, &self.board_serial) {
            (Some(s), _) => Serial::Known(s.clone()),
            _ if self.serial_denied => Serial::NeedsAdmin,
            (None, Some(b)) => Serial::Known(b.clone()),
            (None, None) => Serial::NotSet,
        }
    }

    fn bios(&self) -> Option<String> {
        match (&self.bios_version, &self.bios_date) {
            (Some(v), Some(d)) => Some(format!("{v} ({d})")),
            (Some(v), None) => Some(v.clone()),
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
fn read_dmi() -> Dmi {
    let read = |f: &str| std::fs::read_to_string(format!("/sys/class/dmi/id/{f}")).ok().and_then(|s| clean(&s));
    let serial = std::fs::read_to_string("/sys/class/dmi/id/product_serial");
    let board_serial = std::fs::read_to_string("/sys/class/dmi/id/board_serial");
    let denied = |r: &std::io::Result<String>| matches!(r, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied);
    Dmi {
        vendor: read("sys_vendor"),
        product: read("product_name"),
        version: read("product_version"),
        serial_denied: denied(&serial),
        serial: serial.ok().and_then(|s| clean(&s)),
        board_vendor: read("board_vendor"),
        board_name: read("board_name"),
        board_serial: board_serial.ok().and_then(|s| clean(&s)),
        bios_version: read("bios_version"),
        bios_date: read("bios_date"),
    }
}

#[cfg(windows)]
fn read_dmi() -> Dmi {
    use windows_sys::Win32::System::SystemInformation::GetSystemFirmwareTable;
    let rsmb = u32::from_be_bytes(*b"RSMB");
    // SAFETY: a null buffer of size 0 only asks for the size; then the buffer has that size.
    let size = unsafe { GetSystemFirmwareTable(rsmb, 0, std::ptr::null_mut(), 0) };
    if size == 0 {
        return Dmi::default();
    }
    let mut buf = vec![0u8; size as usize];
    let got = unsafe { GetSystemFirmwareTable(rsmb, 0, buf.as_mut_ptr().cast(), size) };
    if got == 0 || got > size {
        return Dmi::default();
    }
    // RawSMBIOSData: 8 header bytes (version, table length), then the structures.
    parse_smbios(buf.get(8..).unwrap_or(&[]))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_dmi() -> Dmi {
    Dmi::default()
}

/// Read the BIOS (type 0), system (type 1) and baseboard (type 2) strings from a raw SMBIOS table.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_smbios(data: &[u8]) -> Dmi {
    let mut dmi = Dmi::default();
    let mut i = 0;
    while i + 4 <= data.len() {
        let kind = data[i];
        let len = data[i + 1] as usize;
        if len < 4 || i + len > data.len() {
            break;
        }
        let formatted = &data[i..i + len];
        // The strings follow the formatted area, each null-terminated, ending with an extra null.
        let mut strings = Vec::new();
        let mut j = i + len;
        if data.get(j) == Some(&0) && data.get(j + 1) == Some(&0) {
            j += 2;
        } else {
            while j < data.len() {
                let end = data[j..].iter().position(|b| *b == 0).map_or(data.len(), |p| j + p);
                strings.push(String::from_utf8_lossy(&data[j..end]).into_owned());
                j = end + 1;
                if data.get(j) == Some(&0) {
                    j += 1;
                    break;
                }
            }
        }
        let s = |offset: usize| -> Option<String> {
            let idx = *formatted.get(offset)? as usize;
            if idx == 0 { None } else { strings.get(idx - 1).and_then(|v| clean(v)) }
        };
        match kind {
            0 => {
                dmi.bios_version = dmi.bios_version.take().or_else(|| s(0x05));
                dmi.bios_date = dmi.bios_date.take().or_else(|| s(0x08));
            }
            1 => {
                dmi.vendor = dmi.vendor.take().or_else(|| s(0x04));
                dmi.product = dmi.product.take().or_else(|| s(0x05));
                dmi.version = dmi.version.take().or_else(|| s(0x06));
                dmi.serial = dmi.serial.take().or_else(|| s(0x07));
            }
            2 => {
                dmi.board_vendor = dmi.board_vendor.take().or_else(|| s(0x04));
                dmi.board_name = dmi.board_name.take().or_else(|| s(0x05));
                dmi.board_serial = dmi.board_serial.take().or_else(|| s(0x07));
            }
            127 => break,
            _ => {}
        }
        i = j;
    }
    dmi
}

fn collect() -> Info {
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
    let sys = System::new_with_specifics(
        RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing()).with_memory(MemoryRefreshKind::nothing().with_ram()),
    )
    .ok();
    let cpus = sys.as_ref().map_or(&[][..], |s| s.cpus());
    let dmi = read_dmi();
    let os = match (System::long_os_version().ok(), System::kernel_version().ok()) {
        (Some(l), Some(k)) => format!("{l} · {k}"),
        (Some(l), None) => l,
        (None, _) => std::env::consts::OS.to_string(),
    };
    Info {
        model: dmi.model(),
        // Dev: NYANSPECT_SERIAL_DEMO=<text> shows a serial number for screenshots.
        serial: std::env::var("NYANSPECT_SERIAL_DEMO").map_or_else(|_| dmi.serial(), Serial::Known),
        bios: dmi.bios(),
        os,
        cpu: cpus.first().map(|c| cpu_name(c.brand())).filter(|s| !s.is_empty()),
        cores: System::physical_core_count().ok(),
        threads: cpus.len(),
        ram_bytes: sys.as_ref().map_or(0, |s| s.total_memory()),
    }
}

/// A processor name without trademark marks, and without the ", 10 COMPUTE CORES 4C+6G" tail
/// some AMD chips add (it doesn't fit and the core count is shown separately).
fn cpu_name(brand: &str) -> String {
    let name = brand.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
    let name = match name.split_once(',') {
        Some((head, tail)) if tail.to_ascii_uppercase().contains("COMPUTE CORES") => head.to_string(),
        _ => name,
    };
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_batteries() -> Result<Vec<Battery>, String> {
    if let Ok(demo) = std::env::var("NYANSPECT_BATTERY_DEMO") {
        return Ok(demo_batteries(&demo));
    }
    use starship_battery::units::electric_potential::volt;
    use starship_battery::units::energy::watt_hour;
    use starship_battery::units::power::watt;
    use starship_battery::units::ratio::ratio;
    use starship_battery::units::thermodynamic_temperature::degree_celsius;
    use starship_battery::units::time::second;
    use starship_battery::State;
    let manager = starship_battery::Manager::new().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for b in manager.batteries().map_err(|e| e.to_string())? {
        let Ok(b) = b else { continue };
        let design = b.energy_full_design().get::<watt_hour>();
        let full = b.energy_full().get::<watt_hour>();
        // Wireless mice and headsets show up too, without any capacity: skip them.
        if design <= 0.0 && full <= 0.0 {
            continue;
        }
        let name = [b.vendor(), b.model()].iter().flatten().map(|s| s.trim()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        let text = |v: Option<&str>| v.and_then(clean);
        let state = b.state();
        let power = b.energy_rate().get::<watt>().abs();
        let minutes = match state {
            State::Charging => b.time_to_full(),
            State::Discharging => b.time_to_empty(),
            _ => None,
        }
        .map(|t| (t.get::<second>() / 60.0).round() as u32)
        .filter(|m| *m > 0 && *m < 24 * 60);
        let volts = b.voltage().get::<volt>();
        let temp = b.temperature().map(|t| t.get::<degree_celsius>()).filter(|c| *c > -30.0 && *c < 120.0);
        out.push(Battery {
            vendor: text(b.vendor()),
            model: text(b.model()),
            serial: text(b.serial_number()),
            chemistry: chemistry(b.technology()),
            voltage: (volts > 0.5).then_some(volts),
            power_w: (power > 0.05 && matches!(state, State::Charging | State::Discharging)).then_some(power),
            temperature_c: temp,
            minutes_left: minutes,
            charge_limit: None,
            name,
            health: (design > 0.1).then(|| full / design),
            full_wh: full,
            design_wh: design,
            charge: b.state_of_charge().get::<ratio>(),
            state: match state {
                State::Charging => "Charging",
                State::Discharging => "On battery",
                State::Full => "Fully charged",
                State::Empty => "Empty",
                // Plugged in and topped up, or held at a charge limit.
                _ if b.state_of_charge().get::<ratio>() >= 0.99 => "Fully charged",
                _ => "Plugged in, not charging",
            },
            cycles: b.cycle_count(),
        });
    }
    // The charge limit isn't in the battery's own data; Linux shows it in sysfs (only
    // matched up when there's exactly one battery).
    if out.len() == 1 {
        out[0].charge_limit = linux_charge_limit();
    }
    Ok(out)
}

fn chemistry(t: starship_battery::Technology) -> Option<&'static str> {
    use starship_battery::Technology as T;
    Some(match t {
        T::LithiumIon => "Li-ion",
        T::LithiumPolymer => "Li-polymer",
        T::LithiumIronPhosphate => "LiFePO4",
        T::NickelMetalHydride => "NiMH",
        T::NickelCadmium => "NiCd",
        T::NickelZinc => "NiZn",
        T::LeadAcid => "Lead-acid",
        T::RechargeableAlkalineManganese => "Alkaline",
        _ => return None,
    })
}

#[cfg(target_os = "linux")]
fn linux_charge_limit() -> Option<u32> {
    let dir = std::fs::read_dir("/sys/class/power_supply").ok()?;
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("BAT"))
        .find_map(|e| std::fs::read_to_string(e.path().join("charge_control_end_threshold")).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|l| *l > 0 && *l < 100)
}

#[cfg(not(target_os = "linux"))]
fn linux_charge_limit() -> Option<u32> {
    None
}

/// A made-up battery, for screenshots and tests.
pub(crate) fn demo_battery() -> Battery {
    demo_batteries("good").remove(0)
}

/// Dev: NYANSPECT_BATTERY_DEMO=good|worn|none for screenshots.
fn demo_batteries(kind: &str) -> Vec<Battery> {
    let (full, cycles) = match kind {
        "none" => return Vec::new(),
        "worn" => (34.1, 812),
        _ => (47.6, 213),
    };
    vec![Battery {
        name: "Demo Battery A32".into(),
        health: Some(full / 50.0),
        full_wh: full,
        design_wh: 50.0,
        charge: 0.64,
        state: "Charging",
        cycles: Some(cycles),
        vendor: Some("Demo Co.".into()),
        model: Some("A32N1A07".into()),
        serial: Some("0C2F-9917".into()),
        chemistry: Some("Li-polymer"),
        voltage: Some(11.55),
        power_w: Some(21.4),
        temperature_c: Some(31.0),
        minutes_left: Some(48),
        charge_limit: Some(80),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny SMBIOS table: BIOS, system and baseboard structures, then the end marker.
    fn table() -> Vec<u8> {
        let mut t = Vec::new();
        // Type 0: vendor=1, version=2, date=3.
        t.extend([0, 0x12, 0, 0, 1, 2, 0, 0, 3]);
        t.extend([0u8; 0x12 - 9]);
        t.extend(b"Acme BIOS\0X515JP.309\009/05/2022\0\0");
        // Type 1: manufacturer=1, product=2, version=3, serial=4.
        t.extend([1, 0x08, 1, 0, 1, 2, 3, 4]);
        t.extend(b"LENOVO\021AH00ABCD\0ThinkPad T14 Gen 3\0PF3ABCDE\0\0");
        // Type 2: placeholder board strings.
        t.extend([2, 0x08, 2, 0, 1, 2, 0, 3]);
        t.extend(b"LENOVO\021AH00ABCD\0Default string\0\0");
        // Type 3 with no strings, then the end.
        t.extend([3, 0x04, 3, 0, 0, 0]);
        t.extend([127, 0x04, 4, 0, 0, 0]);
        t
    }

    #[test]
    fn smbios_strings_are_read() {
        let d = parse_smbios(&table());
        assert_eq!(d.bios_version.as_deref(), Some("X515JP.309"));
        assert_eq!(d.bios_date.as_deref(), Some("09/05/2022"));
        assert_eq!(d.serial.as_deref(), Some("PF3ABCDE"));
        assert_eq!(d.board_serial, None, "placeholder text is dropped");
        assert_eq!(d.model().as_deref(), Some("Lenovo ThinkPad T14 Gen 3 (21AH00ABCD)"));
        assert_eq!(d.serial(), Serial::Known("PF3ABCDE".into()));
    }

    #[test]
    fn broken_tables_do_not_panic() {
        let t = table();
        for n in 0..t.len() {
            parse_smbios(&t[..n]);
        }
        parse_smbios(&[1, 0, 0, 0, 0]);
        parse_smbios(&[1, 200, 0, 0]);
    }

    #[test]
    fn model_names() {
        let asus = Dmi {
            vendor: clean("ASUSTeK COMPUTER INC."),
            product: clean("VivoBook_ASUSLaptop X515JP_A516JP"),
            version: clean("1.0       "),
            ..Dmi::default()
        };
        assert_eq!(asus.model().as_deref(), Some("ASUS VivoBook ASUSLaptop X515JP A516JP"));
        let desktop = Dmi {
            vendor: clean("System manufacturer"),
            product: clean("System Product Name"),
            board_vendor: clean("ASUSTeK COMPUTER INC."),
            board_name: clean("TUF GAMING B660-PLUS WIFI D4"),
            ..Dmi::default()
        };
        assert_eq!(desktop.model().as_deref(), Some("ASUS TUF GAMING B660-PLUS WIFI D4 (motherboard)"));
        let hp = Dmi { vendor: clean("HP"), product: clean("HP EliteBook 840 G8"), ..Dmi::default() };
        assert_eq!(hp.model().as_deref(), Some("HP EliteBook 840 G8"));
    }

    #[test]
    fn serial_fallbacks() {
        let denied = Dmi { serial_denied: true, board_serial: Some("B1".into()), ..Dmi::default() };
        assert_eq!(denied.serial(), Serial::NeedsAdmin);
        let board = Dmi { board_serial: Some("B1".into()), ..Dmi::default() };
        assert_eq!(board.serial(), Serial::Known("B1".into()));
        assert_eq!(Dmi::default().serial(), Serial::NotSet);
    }

    #[test]
    fn memory_rounds_to_a_real_size() {
        assert_eq!(installed_gb(15.5), 16);
        assert_eq!(installed_gb(7.7), 8);
        assert_eq!(installed_gb(16.0), 16);
        assert_eq!(installed_gb(9.6), 12);
        assert_eq!(installed_gb(31.2), 32);
    }

    fn seen(name: &str, vendor: u32, device: u32, kind: Option<GpuKind>, gl: bool) -> AdapterSeen {
        AdapterSeen { name: name.into(), vendor, device, kind, gl }
    }

    #[test]
    fn gpus_are_listed_once_each_with_their_kind() {
        let found = unique_gpus(&[
            seen("Mesa Intel(R) UHD Graphics (ICL GT1)", 0x8086, 0, Some(GpuKind::Integrated), true),
            seen("Intel(R) UHD Graphics (ICL GT1)", 0x8086, 0x8a56, Some(GpuKind::Integrated), false),
            seen("NVIDIA GeForce MX330", 0x10de, 0x1d16, Some(GpuKind::Discrete), false),
            seen("llvmpipe (LLVM 19.1.7, 256 bits)", 0x10005, 0, None, false),
        ]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "Intel UHD Graphics (ICL GT1)", "the Vulkan name wins over OpenGL's");
        let rows = gpu_rows(&found);
        assert_eq!(rows[0], ("Integrated GPU", "Intel UHD Graphics (ICL GT1)".to_string()));
        assert_eq!(rows[1], ("Discrete GPU", "NVIDIA GeForce MX330".to_string()));
    }

    #[test]
    fn a_single_gpu_is_just_gpu() {
        let one = unique_gpus(&[seen("AMD Radeon RX 7600", 0x1002, 0x7480, Some(GpuKind::Discrete), false)]);
        assert_eq!(gpu_rows(&one), vec![("GPU", "AMD Radeon RX 7600".to_string())]);
        let two_discrete = vec![
            Gpu { name: "NVIDIA GeForce RTX 4070".into(), kind: GpuKind::Discrete },
            Gpu { name: "NVIDIA GeForce RTX 4070".into(), kind: GpuKind::Discrete },
        ];
        assert!(gpu_rows(&two_discrete).iter().all(|(l, _)| *l == "GPU"));
    }

    #[test]
    fn cpu_names_are_tidied() {
        assert_eq!(cpu_name("AMD A8-9600 RADEON R7, 10 COMPUTE CORES 4C+6G   "), "AMD A8-9600 RADEON R7");
        assert_eq!(cpu_name("Intel(R) Core(TM) i5-1035G1 CPU @ 1.00GHz"), "Intel Core i5-1035G1 CPU @ 1.00GHz");
        assert_eq!(cpu_name("AMD Ryzen 7 5800X 8-Core Processor"), "AMD Ryzen 7 5800X 8-Core Processor");
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(48), "48 min");
        assert_eq!(duration_text(135), "2 h 15 min");
    }

    #[test]
    fn worn_below_eighty_percent() {
        let worn = &demo_batteries("worn")[0];
        let good = &demo_batteries("good")[0];
        assert!(worn.worn() && !good.worn());
    }
}
