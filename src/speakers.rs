use crate::sfx_audio::{self, SfxSound, Voice};
use crate::i18n::{t, tc};
use crate::theme::{self, alpha, lerp_color, Mascot};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use std::collections::HashMap;
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// How often to try again while there's no working output, in seconds.
const RETRY_SECS: f64 = 1.5;
/// Tones fade in and out over this long: starting or stopping one abruptly makes a click.
const FADE_SECS: f32 = 0.006;
/// Pause the output after this long without anything to play, in seconds.
const REST_SECS: f64 = 4.0;

/// The "Heard it?" answers of outputs used before, by device name and channel count, so
/// going back to the speakers after trying headphones doesn't lose them.
#[derive(Default)]
struct Answers(HashMap<(String, usize), (Vec<Option<bool>>, Vec<bool>)>);

impl Answers {
    fn save(&mut self, device: &str, heard: &[Option<bool>], played: &[bool]) {
        if heard.iter().any(|h| h.is_some()) || played.contains(&true) {
            self.0.insert((device.to_string(), heard.len()), (heard.to_vec(), played.to_vec()));
        }
    }

    fn restore(&self, device: &str, heard: &mut Vec<Option<bool>>, played: &mut Vec<bool>) {
        if let Some((h, p)) = self.0.get(&(device.to_string(), heard.len())) {
            heard.clone_from(h);
            played.clone_from(p);
        }
    }
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Wave {
    Sine,
    Square,
    Noise,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Off,
    /// Steady tone on the selected channels.
    Tone,
    /// Bounce left → right every second.
    Alternate,
    /// Logarithmic sweep 20 Hz → 20 kHz over `sweep_secs`.
    Sweep,
}

/// State shared between the UI thread and the audio callback.
struct Shared {
    mode: Mode,
    wave: Wave,
    freq: f32,
    volume: f32,
    /// Channels the user selected.
    mask: Vec<bool>,
    /// Channels actually sounding right now (differs from `mask` in Alternate mode).
    live: Vec<bool>,
    /// Each channel's loudness right now, on its way to 0 or `volume`.
    gain: Vec<f32>,
    sweep_secs: f32,
    phase: f32,
    elapsed: f32,
    rng: u32,
    current_freq: f32,
    /// Sound-effect voices currently playing (key-press SFX), mixed on top of the test tone.
    voices: Vec<Voice>,
    /// A recorded clip being played back (mic test), already at the output sample rate.
    clip: Vec<f32>,
    clip_pos: usize,
}

/// What the sliders control.
#[derive(Clone, Copy, PartialEq)]
struct ToneSettings {
    wave: Wave,
    freq: f32,
    volume: f32,
    sweep_secs: f32,
}

pub struct SpeakerTest {
    /// Per channel: did the user hear it? (None = not answered yet)
    pub heard: Vec<Option<bool>>,
    /// Per channel: has it been played at least once?
    played: Vec<bool>,
    shared: Arc<Mutex<Shared>>,
    _stream: Option<cpal::Stream>,
    /// Set by the stream when its device goes away (unplugged, or the default changed).
    lost: Arc<AtomicBool>,
    retry_at: f64,
    answers: Answers,
    dev_lost: bool,
    /// The output is paused because nothing needs it, and when something last did.
    resting: bool,
    used_at: f64,
    channels: usize,
    sample_rate: u32,
    device_name: String,
    error: Option<String>,
}

fn channel_name(i: usize, n: usize) -> String {
    let names: &[&str] = match n {
        1 => &["Mono"],
        2 => &["Left", "Right"],
        4 => &["Front L", "Front R", "Rear L", "Rear R"],
        6 => &["Front L", "Front R", "Center", "Subwoofer", "Rear L", "Rear R"],
        8 => &["Front L", "Front R", "Center", "Subwoofer", "Rear L", "Rear R", "Side L", "Side R"],
        _ => &[],
    };
    names.get(i).map(|s| tc("speaker", s).to_string()).unwrap_or(tr!("Ch {0}", i + 1))
}

impl SpeakerTest {
    pub fn new() -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            mode: Mode::Off,
            wave: Wave::Sine,
            freq: 440.0,
            volume: 0.3,
            mask: vec![],
            live: vec![],
            gain: vec![],
            sweep_secs: 10.0,
            phase: 0.0,
            elapsed: 0.0,
            rng: 0x1234_5678,
            current_freq: 440.0,
            voices: Vec::with_capacity(32),
            clip: Vec::new(),
            clip_pos: 0,
        }));
        let mut me = Self { heard: vec![], played: vec![], shared, _stream: None, lost: Default::default(), retry_at: 0.0, answers: Default::default(), dev_lost: false, resting: false, used_at: 0.0, channels: 0, sample_rate: 0, device_name: String::new(), error: None };
        if let Err(e) = me.open() {
            me.error = Some(e);
        }
        me
    }

    fn open(&mut self) -> Result<(), String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("No audio output device found")?;
        self.device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default output".into());
        let config = device.default_output_config().map_err(|e| e.to_string())?;
        let stream_config: cpal::StreamConfig = config.clone().into();
        self.channels = stream_config.channels as usize;
        self.heard = vec![None; self.channels];
        self.played = vec![false; self.channels];
        self.sample_rate = stream_config.sample_rate;
        {
            let mut s = self.shared.lock().unwrap();
            s.mask = vec![true; self.channels];
            s.live = vec![false; self.channels];
            s.gain = vec![0.0; self.channels];
        }

        let shared = self.shared.clone();
        let channels = self.channels;
        let sr = self.sample_rate as f32;
        let lost = Arc::new(AtomicBool::new(false));
        self.lost = lost.clone();
        let err_fn = move |e: cpal::Error| {
            eprintln!("audio stream error: {e}");
            if matches!(e.kind(), cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated) {
                lost.store(true, Ordering::Relaxed);
            }
        };

        macro_rules! build {
            ($t:ty) => {
                device.build_output_stream(
                    stream_config.clone(),
                    move |data: &mut [$t], _| {
                        // Wait for the lock (the window only ever holds it for a moment).
                        // Skipping a block instead was heard as a crackle in the test tone.
                        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                        for frame in data.chunks_mut(channels) {
                            let v = next_sample(&mut s, sr);
                            let mut fx = sfx_audio::mix(&mut s.voices, 1.0 / sr);
                            if s.clip_pos < s.clip.len() {
                                fx += s.clip[s.clip_pos];
                                s.clip_pos += 1;
                            }
                            for (c, out) in frame.iter_mut().enumerate() {
                                let mut x = v * s.gain.get(c).copied().unwrap_or(0.0);
                                // Sound effects play on the front left/right (or mono) speakers.
                                if fx != 0.0 && c < 2 {
                                    x = (x + fx).clamp(-1.0, 1.0);
                                }
                                *out = <$t as cpal::FromSample<f32>>::from_sample_(x);
                            }
                        }
                    },
                    err_fn,
                    None,
                )
            };
        }

        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::U16 => build!(u16),
            cpal::SampleFormat::I32 => build!(i32),
            f => return Err(format!("Unsupported sample format {f:?}")),
        }
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        self._stream = Some(stream);
        Ok(())
    }

    /// Move to the current output when the old one went away, or appeared only now.
    /// Called every frame. (Without this, Windows stayed silent after headphones were
    /// plugged in or out until the app was restarted.)
    pub fn follow_device(&mut self, now: f64) {
        // Dev check: NYANSPECT_AUDIO_LOST pretends the device went away after a second.
        if !self.dev_lost && now > 1.0 && std::env::var("NYANSPECT_AUDIO_LOST").is_ok() {
            self.dev_lost = true;
            self.lost.store(true, Ordering::Relaxed);
        }
        let lost = self.lost.load(Ordering::Relaxed);
        if !(lost || self._stream.is_none()) || now < self.retry_at {
            return;
        }
        self.retry_at = now + RETRY_SECS;
        self.lost.store(false, Ordering::Relaxed);
        self.answers.save(&self.device_name, &self.heard, &self.played);
        self._stream = None;
        // Never carry a test tone over to another device: it might be headphones on someone's ears.
        if let Ok(mut s) = self.shared.lock() {
            s.mode = Mode::Off;
            s.voices.clear();
            s.clip.clear();
            s.clip_pos = 0;
        }
        self.error = self.open().err();
        self.resting = false;
        self.used_at = now;
        if self.error.is_none() {
            self.answers.restore(&self.device_name, &mut self.heard, &mut self.played);
        }
    }

    /// Let the sound card rest when no page needs it (an open stream keeps it awake, which
    /// costs battery). `wanted`: a page that makes sounds is showing.
    pub fn rest_when_idle(&mut self, wanted: bool, now: f64) {
        let sounding = self.shared.lock().is_ok_and(|s| s.mode != Mode::Off || !s.voices.is_empty() || s.clip_pos < s.clip.len());
        if wanted || sounding {
            self.used_at = now;
            if self.resting {
                self.resting = false;
                if self._stream.as_ref().is_some_and(|s| s.play().is_err()) {
                    self.lost.store(true, Ordering::Relaxed); // reopen it
                }
            }
        } else if !self.resting && now - self.used_at > REST_SECS {
            self.resting = true;
            // Not every output can pause; then it simply keeps running.
            if let Some(s) = &self._stream {
                let _ = s.pause();
            }
        }
    }

    fn tone_settings(&self) -> ToneSettings {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        ToneSettings { wave: s.wave, freq: s.freq, volume: s.volume, sweep_secs: s.sweep_secs }
    }

    fn set_tone(&self, t: ToneSettings) {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        (s.wave, s.freq, s.volume, s.sweep_secs) = (t.wave, t.freq, t.volume, t.sweep_secs);
    }

    pub fn load_settings(&mut self, s: &crate::settings::Settings) {
        self.set_tone(ToneSettings {
            wave: s.wave,
            freq: s.freq.clamp(20.0, 20_000.0),
            volume: s.volume.clamp(0.0, 1.0),
            sweep_secs: s.sweep_secs.clamp(3.0, 30.0),
        });
    }

    pub fn store_settings(&self, s: &mut crate::settings::Settings) {
        let t = self.tone_settings();
        (s.wave, s.freq, s.volume, s.sweep_secs) = (t.wave, t.freq, t.volume, t.sweep_secs);
    }

    /// Play a key-press sound effect (no-op if there's no audio device).
    pub fn play_sfx(&self, sound: SfxSound) {
        if self._stream.is_none() {
            return;
        }
        if let Ok(mut s) = self.shared.lock() {
            // Keep it light: drop the oldest voices if many keys are mashed at once.
            let new = sfx_audio::voices_for(sound);
            let len = s.voices.len();
            let excess = (len + new.len()).saturating_sub(24).min(len);
            s.voices.drain(..excess);
            s.voices.extend(new);
        }
    }

    /// Play a mono clip (e.g. a mic recording) recorded at `rate` Hz on the front speakers.
    pub fn play_clip(&self, samples: &[f32], rate: u32) {
        if self._stream.is_none() || samples.is_empty() || rate == 0 {
            return;
        }
        let clip = resample(samples, rate, self.sample_rate);
        if let Ok(mut s) = self.shared.lock() {
            s.clip = clip;
            s.clip_pos = 0;
        }
    }

    pub fn clip_playing(&self) -> bool {
        self.shared.lock().map(|s| s.clip_pos < s.clip.len()).unwrap_or(false)
    }

    /// Forget which speakers were heard.
    pub fn clear_results(&mut self) {
        self.stop();
        self.answers = Default::default();
        self.heard = vec![None; self.channels];
        self.played = vec![false; self.channels];
    }

    pub fn report(&self) -> crate::report::Section {
        use crate::report::{Section, Status};
        if let Some(e) = &self.error {
            return Section { title: "Speakers", jp: "スピーカー", status: Status::Issue, lines: vec![tr!("No audio output: {0}", e)] };
        }
        let answered = self.heard.iter().filter(|h| h.is_some()).count();
        let bad = self.heard.iter().any(|h| *h == Some(false));
        let status = if bad {
            Status::Issue
        } else if answered == 0 {
            Status::NotTested
        } else if answered == self.heard.len() {
            Status::Pass
        } else {
            Status::InProgress
        };
        let mut lines = vec![tr!("Output: {0} ({1} channels)", self.device_name, self.channels)];
        for (c, h) in self.heard.iter().enumerate() {
            let what = t(match h {
                Some(true) => "heard ✔",
                Some(false) => "NOT heard (or distorted)",
                None => "not checked",
            });
            lines.push(format!("{}: {what}", channel_name(c, self.channels)));
        }
        Section { title: "Speakers", jp: "スピーカー", status, lines }
    }

    /// Stop the test tone and any recording being played back.
    pub fn stop(&mut self) {
        if let Ok(mut s) = self.shared.lock() {
            s.mode = Mode::Off;
            s.clip_pos = s.clip.len();
        }
    }

    fn start(&self, mode: Mode, mask: Vec<bool>) {
        let mut s = self.shared.lock().unwrap();
        s.mode = mode;
        s.mask = mask;
        s.elapsed = 0.0;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, mascot: &mut Mascot, cjk: bool) {
        if let Some(e) = &self.error {
            theme::card().show(ui, |ui| {
                theme::card_title(ui, "Speaker test", "スピーカーテスト", cjk);
                ui.colored_label(theme::ACCENT, tr!("Audio unavailable: {0}", e));
            });
            mascot.say(t("Hmm… I can't find any speakers (；ω；)"));
            return;
        }

        let n = self.channels;
        let (mode, current, live, wave, volume) = {
            let s = self.shared.lock().unwrap();
            (s.mode, s.current_freq, s.live.clone(), s.wave, s.volume)
        };
        let playing = mode != Mode::Off;
        if playing {
            // The waveform and sweep readout animate while a tone plays. In the Focus layout
            // only the readouts change.
            if theme::focus() {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            } else {
                ui.ctx().request_repaint();
            }
        }
        match mode {
            Mode::Off => mascot.say(t("Turn your volume down a bit first, ne~ (・ω・)")),
            Mode::Sweep => mascot.say(t("Listen for buzzing or rattling~ (｀・ω・´)")),
            Mode::Alternate => mascot.say(t("Left… right… left… right~ ♪")),
            Mode::Tone => mascot.say(t("Can you hear it? La la la~ ♫")),
        }
        if playing {
            mascot.cheer();
        }

        theme::card().show(ui, |ui| {
            ui.horizontal(|ui| {
                theme::card_title(ui, "Speaker test", "スピーカーテスト", cjk);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{}  ·  {} ch  ·  {} Hz", self.device_name, n, self.sample_rate))
                            .size(12.5)
                            .color(theme::TEXT_DIM),
                    );
                });
            });

            // Speaker orbs
            // Many channels (5.1, 7.1) shrink to fit a narrow window.
            let (orb, spacing) = orb_size(ui.available_width(), n);
            let row_w = n as f32 * orb + (n.saturating_sub(1)) as f32 * spacing;
            let (area, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), orb + 82.0), Sense::hover());
            let start_x = area.center().x - row_w / 2.0;
            let time = theme::decor_time(ui);
            for c in 0..n {
                let center = Pos2::new(start_x + orb / 2.0 + c as f32 * (orb + spacing), area.top() + orb / 2.0 + 10.0);
                let r = Rect::from_center_size(center, Vec2::splat(orb));
                let resp = ui.interact(r, ui.scope_id().with(("orb", c)), Sense::CLICK).on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    let mut mask = vec![false; n];
                    mask[c] = true;
                    self.start(Mode::Tone, mask);
                    self.played[c] = true;
                }
                let on = playing && live.get(c).copied().unwrap_or(false);
                let a = ui.ctx().animate_bool_with_time(resp.id.with("on"), on, 0.2);
                let h = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.15);
                draw_orb(ui.painter(), center, orb / 2.0, a, h, time, &channel_name(c, n));

                // Result badge and the "Heard it?" Yes/No buttons once this speaker has played.
                if let Some(ok) = self.heard[c] {
                    let b = center + Vec2::new(orb * 0.33, -orb * 0.33);
                    ui.painter().circle(b, 11.0, if ok { Color32::WHITE } else { theme::STEEL }, Stroke::new(1.5, theme::INK));
                    ui.painter().text(b, Align2::CENTER_CENTER, if ok { "✔" } else { "!" }, theme::bold(12.0), if ok { theme::INK } else { Color32::WHITE });
                }
                if self.played[c] {
                    let opts = [
                        (Some(true), t("Yes"), t("I heard this speaker")),
                        (Some(false), t("No"), t("No sound (or crackling) from this speaker")),
                    ];
                    let r = Rect::from_center_size(Pos2::new(center.x, area.top() + orb + 58.0), Vec2::new(orb + spacing, 34.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
                        let w = 86.0;
                        ui.add_space(((r.width() - w) / 2.0).max(0.0));
                        theme::segmented(ui, &format!("heard-{c}"), &opts, &mut self.heard[c]);
                    });
                }
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let total = 4.0 * 186.0 + 3.0 * 10.0;
                ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
                let b = Vec2::new(186.0, 42.0);
                if theme::fancy_button(ui, t("♫  All channels"), b, theme::ACCENT, theme::SILVER, true).clicked() {
                    self.start(Mode::Tone, vec![true; n]);
                    self.played.iter_mut().for_each(|p| *p = true);
                }
                if theme::fancy_button(ui, t("⇄  Left / Right"), b, theme::SILVER, theme::STEEL, n >= 2).clicked() {
                    self.start(Mode::Alternate, vec![true; n]);
                }
                if theme::fancy_button(ui, t("~  Sweep 20 Hz – 20 kHz"), b, theme::LIGHT, theme::SILVER, true).clicked() {
                    self.start(Mode::Sweep, vec![true; n]);
                }
                if theme::fancy_button(ui, t("■  Stop"), b, Color32::from_rgb(120, 120, 126), theme::STEEL, playing).clicked() {
                    self.stop();
                }
            });
        });

        ui.add_space(14.0);
        ui.columns(2, |cols| {
            theme::card().show(&mut cols[0], |ui| {
                theme::card_title(ui, "Waveform", "波形", cjk);
                let freq = if mode == Mode::Sweep { current } else { self.shared.lock().unwrap().freq };
                visualizer(ui, playing, wave, freq, volume, theme::decor_time(ui));
                ui.add_space(6.0);
                let status = match mode {
                    Mode::Off => t("Stopped").to_string(),
                    Mode::Tone => {
                        let on: Vec<_> = live.iter().enumerate().filter(|(_, b)| **b).map(|(i, _)| channel_name(i, n)).collect();
                        tr!("Playing  ·  {0}", on.join(", "))
                    }
                    Mode::Alternate => {
                        let side = if live.first().copied().unwrap_or(false) { t("LEFT") } else { t("RIGHT") };
                        tr!("Alternating  ·  {0}", side)
                    }
                    Mode::Sweep => tr!("Sweeping  ·  {0} Hz", format!("{current:.0}")),
                };
                ui.label(egui::RichText::new(status).font(theme::bold(18.0)).color(if playing { theme::GLOW } else { theme::TEXT_DIM }));
            });

            theme::card().show(&mut cols[1], |ui| {
                theme::card_title(ui, "Settings", "設定", cjk);
                // Work on copies: holding the lock while drawing would stall the sound.
                let mut s = self.tone_settings();
                let before = s;
                ui.horizontal(|ui| {
                    ui.label(t("Wave"));
                    ui.selectable_value(&mut s.wave, Wave::Sine, t("Sine"));
                    ui.selectable_value(&mut s.wave, Wave::Square, tc("wave", "Square"));
                    ui.selectable_value(&mut s.wave, Wave::Noise, t("White noise"));
                });
                theme::fit_sliders(ui, &[t("Frequency"), t("Volume"), t("Sweep length")]);
                ui.add(egui::Slider::new(&mut s.freq, 20.0..=20000.0).logarithmic(true).suffix(" Hz").text(t("Frequency")));
                ui.add(egui::Slider::new(&mut s.volume, 0.0..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)).text(t("Volume")));
                ui.add(egui::Slider::new(&mut s.sweep_secs, 3.0..=30.0).suffix(" s").text(t("Sweep length")));
                if s != before {
                    self.set_tone(s);
                }
                ui.add_space(6.0);
                ui.label(egui::RichText::new(t("⚠ Start with the volume low — test tones can be loud.")).size(12.5).color(theme::GLINT));
            });
        });
    }
}

/// Speaker circle diameter and gap so `n` of them fit in `width`.
fn orb_size(width: f32, n: usize) -> (f32, f32) {
    let unit = (width / n.max(1) as f32).min(118.0);
    let orb = (unit - 10.0).min(92.0);
    (orb, unit - orb)
}

fn draw_orb(p: &egui::Painter, c: Pos2, r: f32, on: f32, hover: f32, t: f32, name: &str) {
    // sound-wave rings
    if on > 0.01 {
        for k in 0..3 {
            let ph = ((t * 1.2 + k as f32 / 3.0) % 1.0) as f32;
            p.circle_stroke(c, r * (0.8 + ph * 0.7), Stroke::new(3.0 * (1.0 - ph), alpha(theme::GLOW, on * (1.0 - ph))));
        }
        theme::glow(p, c, r * 1.6, alpha(theme::GLOW, 0.35 * on));
    }
    theme::glow(p, c, r * 1.2, alpha(theme::ACCENT, 0.15 + 0.2 * hover));
    let pulse = 1.0 + on * 0.05 * (t * 8.0).sin();
    let rr = r * 0.78 * pulse * (1.0 + hover * 0.04);
    let top = lerp_color(Color32::from_rgb(62, 62, 66), Color32::from_rgb(255, 255, 255), on);
    let bot = lerp_color(Color32::from_rgb(30, 30, 33), Color32::from_rgb(190, 190, 196), on);
    theme::vgradient(p, Rect::from_center_size(c, Vec2::splat(rr * 2.0)), rr, top, bot);
    p.circle_stroke(c, rr, Stroke::new(1.5, alpha(Color32::WHITE, 0.25 + 0.5 * hover.max(on))));
    // speaker cone
    p.circle_stroke(c, rr * 0.55, Stroke::new(2.0, lerp_color(alpha(Color32::WHITE, 0.45), theme::INK, on)));
    p.circle_filled(c, rr * 0.22 * (1.0 + on * 0.15 * (t * 20.0).sin()), lerp_color(alpha(Color32::WHITE, 0.6), theme::INK, on));
    p.text(c + Vec2::new(0.0, r + 16.0), Align2::CENTER_CENTER, name, theme::bold(13.5), lerp_color(theme::TEXT_DIM, Color32::WHITE, on.max(hover)));
}

fn visualizer(ui: &mut egui::Ui, playing: bool, wave: Wave, freq: f32, volume: f32, t: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 130.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 14.0, Color32::from_rgba_unmultiplied(6, 6, 8, 210));
    // grid
    for i in 1..4 {
        let y = rect.top() + rect.height() * i as f32 / 4.0;
        p.line_segment([Pos2::new(rect.left() + 8.0, y), Pos2::new(rect.right() - 8.0, y)], Stroke::new(1.0, alpha(theme::SILVER, 0.08)));
    }
    let amp_target = if playing { (0.25 + volume * 0.75).min(1.0) } else { 0.04 };
    let amp = ui.ctx().animate_value_with_time(ui.scope_id().with("viz-amp"), amp_target, 0.25);
    // Visual cycles across the view: log-scale so 20 Hz..20 kHz all look reasonable.
    let cycles = 1.5 + (freq.max(20.0) / 20.0).log10() * 3.0;
    let steps = 220;
    let mut rng = 0x2468_ACE1u32 ^ ((t * 30.0) as u32);
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let x = i as f32 / (steps - 1) as f32;
        let ph = (x * cycles - t * 1.5).rem_euclid(1.0);
        let y = match wave {
            Wave::Sine => (ph * TAU).sin(),
            Wave::Square => if ph < 0.5 { 0.8 } else { -0.8 },
            Wave::Noise => {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                (rng % 2000) as f32 / 1000.0 - 1.0
            }
        };
        // taper the ends
        let taper = (x * std::f32::consts::PI).sin().max(0.0).sqrt();
        pts.push(Pos2::new(rect.left() + 12.0 + x * (rect.width() - 24.0), rect.center().y - y * amp * taper * rect.height() * 0.38));
    }
    for (w, a) in [(9.0, 0.10), (5.0, 0.22)] {
        p.add(egui::Shape::line(pts.clone(), Stroke::new(w, alpha(theme::ACCENT, a))));
    }
    // gradient-coloured core line
    for (i, seg) in pts.windows(2).enumerate() {
        let c = lerp_color(theme::ACCENT, theme::GLOW, i as f32 / steps as f32);
        p.line_segment([seg[0], seg[1]], Stroke::new(2.2, c));
    }
}

/// Produce one full-scale sample, and update `s.live` (which channels sound) and `s.gain`
/// (how loud each one is).
fn next_sample(s: &mut Shared, sr: f32) -> f32 {
    let dt = 1.0 / sr;
    if s.mode == Mode::Off {
        s.live.iter_mut().for_each(|b| *b = false);
        if s.gain.iter().all(|g| *g == 0.0) {
            return 0.0;
        }
    }
    s.elapsed += dt;

    let freq = match s.mode {
        Mode::Sweep => {
            let t = (s.elapsed / s.sweep_secs).min(1.0);
            if t >= 1.0 {
                s.mode = Mode::Off;
            }
            20.0 * (1000.0f32).powf(t) // 20 Hz × 1000^t → 20 kHz
        }
        // Fading out: keep the pitch it had.
        Mode::Off => s.current_freq,
        _ => s.freq,
    };
    s.current_freq = freq;

    let left = (s.elapsed as u32) % 2 == 0;
    for i in 0..s.live.len() {
        s.live[i] = match s.mode {
            // Even channels = left side, odd = right (holds for 2.0 / 5.1 / 7.1 pairs).
            Mode::Alternate => (i % 2 == 0) == left,
            Mode::Off => false,
            _ => s.mask.get(i).copied().unwrap_or(false),
        };
    }

    let step = dt / FADE_SECS;
    for (g, on) in s.gain.iter_mut().zip(&s.live) {
        let target = if *on { s.volume } else { 0.0 };
        *g += (target - *g).clamp(-step, step);
    }

    s.phase = (s.phase + freq * dt) % 1.0;
    match s.wave {
        Wave::Sine => (s.phase * TAU).sin(),
        Wave::Square => if s.phase < 0.5 { 0.7 } else { -0.7 },
        Wave::Noise => {
            s.rng ^= s.rng << 13;
            s.rng ^= s.rng >> 17;
            s.rng ^= s.rng << 5;
            (s.rng as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }
}

/// Linear resampling from `from` Hz to `to` Hz.
fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if samples.is_empty() || from == 0 || to == 0 {
        return Vec::new();
    }
    let ratio = from as f64 / to as f64;
    let out_len = (samples.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let x = i as f64 * ratio;
            let j = x as usize;
            let f = (x - j as f64) as f32;
            let a = samples[j.min(samples.len() - 1)];
            let b = samples[(j + 1).min(samples.len() - 1)];
            a + (b - a) * f
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_come_back_with_their_device() {
        let mut a = super::Answers::default();
        a.save("Speakers", &[Some(true), Some(false)], &[true, true]);
        a.save("Headphones", &[None, None], &[false, false]); // nothing answered: not kept
        let (mut heard, mut played) = (vec![None; 2], vec![false; 2]);
        a.restore("Headphones", &mut heard, &mut played);
        assert_eq!(heard, [None, None]);
        a.restore("Speakers", &mut heard, &mut played);
        assert_eq!((heard, played), (vec![Some(true), Some(false)], vec![true, true]));
        // The same name with another channel count is a different output.
        let (mut heard, mut played) = (vec![None; 6], vec![false; 6]);
        a.restore("Speakers", &mut heard, &mut played);
        assert!(heard.iter().all(|h| h.is_none()));
    }

    #[test]
    fn tones_start_and_stop_without_a_click() {
        use super::*;
        let mut s = Shared {
            mode: Mode::Tone,
            wave: Wave::Square, // the harshest: full level from the first sample
            freq: 440.0,
            volume: 0.8,
            mask: vec![true, false],
            live: vec![false; 2],
            gain: vec![0.0; 2],
            sweep_secs: 10.0,
            phase: 0.0,
            elapsed: 0.0,
            rng: 1,
            current_freq: 440.0,
            voices: vec![],
            clip: vec![],
            clip_pos: 0,
        };
        next_sample(&mut s, 48_000.0);
        assert!(s.gain[0] > 0.0 && s.gain[0] < 0.01, "starts from silence");
        (0..1000).for_each(|_| { next_sample(&mut s, 48_000.0); });
        assert_eq!(s.gain, [0.8, 0.0], "full volume, on the chosen speaker only");
        s.mode = Mode::Off;
        next_sample(&mut s, 48_000.0);
        assert!(s.gain[0] > 0.75, "fades rather than cutting off");
        (0..1000).for_each(|_| { next_sample(&mut s, 48_000.0); });
        assert_eq!((s.gain[0], next_sample(&mut s, 48_000.0)), (0.0, 0.0));
    }

    use super::resample;

    #[test]
    fn resample_keeps_duration_and_shape() {
        // 1 second of a 100 Hz sine at 44.1 kHz → 48 kHz
        let src: Vec<f32> = (0..44_100).map(|i| (i as f32 / 44_100.0 * 100.0 * std::f32::consts::TAU).sin()).collect();
        let out = resample(&src, 44_100, 48_000);
        assert!((out.len() as i64 - 48_000).abs() <= 1);
        // Same instant (0.25 s) in both should have nearly the same value.
        assert!((out[12_000] - src[11_025]).abs() < 0.01);
        assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 1.0 + 1e-6));
    }

    #[test]
    fn resample_same_rate_is_identity() {
        let src = vec![0.1, -0.2, 0.3, -0.4];
        assert_eq!(resample(&src, 48_000, 48_000), src);
    }
}
