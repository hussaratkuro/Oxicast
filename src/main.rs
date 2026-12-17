// Oxicast: a small egui front end for the `catt` command line tool.
mod sysfont;

use eframe::egui;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const MEDIA_EXT: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp", "ogv",
    "mp3", "m4a", "flac", "ogg", "wav", "aac", "opus",
];

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let shot = args
        .iter()
        .position(|a| a == "--screenshot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Oxicast")
        .with_app_id(env!("CARGO_PKG_NAME"))
        .with_icon(std::sync::Arc::new(
            eframe::icon_data::from_png_bytes(include_bytes!("../oxicast.png")).unwrap_or_default(),
        ))
        .with_inner_size([960.0, 640.0])
        .with_min_inner_size([620.0, 420.0])
        .with_drag_and_drop(true);
    if shot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(windows)]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, ..Default::default() };
    #[cfg(target_os = "macos")]
    if shot.is_some() {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        options.event_loop_builder = Some(Box::new(|b| {
            b.with_activate_ignoring_other_apps(false);
        }));
    }
    eframe::run_native("Oxicast", options, Box::new(move |cc| {
        sysfont::install(&cc.egui_ctx, eframe::egui::FontDefinitions::default());
        Ok(Box::new(App::new(shot)))
    }))
}

#[derive(Default, Clone)]
struct Status {
    title: String,
    state: String, // PLAYING, PAUSED, BUFFERING, IDLE...
    pos: f64,
    dur: f64,
    rate: f64,
    volume: f32, // 0..100
    muted: bool,
}

enum Msg {
    Devices(Vec<(String, String)>),
    Status(Option<Status>),
    Log(String),
}

struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    devices: Vec<(String, String)>, // (name, host)
    device: Option<usize>,          // None = catt's default device
    scanning: bool,
    dir: PathBuf,
    dir_edit: String,
    entries: Vec<(PathBuf, bool)>,
    show_all: bool,
    selected: Option<PathBuf>,
    url: String,
    status: Status,
    status_at: Instant,
    polling: bool,
    last_poll: Instant,
    seek_sent: Instant,
    pending_seek: Option<(f64, Instant)>,
    vol_edit: Option<f32>,
    server: Option<Child>,
    log: String,
    shot: Option<PathBuf>,
    frames: u32,
    progress: HashMap<String, (f64, f64)>, // cast target -> (position, duration) in seconds
    current: Option<String>,               // what we cast last, for saving its position
    last_save: Instant,
}

fn progress_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("oxicast/progress.tsv"))
}

/// One line per cast: `position<TAB>duration<TAB>file path or link`.
fn parse_progress(text: &str) -> HashMap<String, (f64, f64)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            let pos = it.next()?.parse().ok()?;
            let dur = it.next()?.parse().ok()?;
            Some((it.next()?.to_string(), (pos, dur)))
        })
        .collect()
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn is_media(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA_EXT.contains(&e.to_ascii_lowercase().as_str()))
}

fn parse_status(v: &serde_json::Value) -> Status {
    let f = |k: &str| v.get(k).and_then(|x| x.as_f64());
    Status {
        title: v
            .pointer("/media_metadata/title")
            .and_then(|x| x.as_str())
            .map(String::from)
            .or_else(|| {
                v.get("content_id")
                    .and_then(|x| x.as_str())
                    .map(|s| s.rsplit('/').next().unwrap_or(s).to_string())
            })
            .unwrap_or_default(),
        state: v.get("player_state").and_then(|x| x.as_str()).unwrap_or("IDLE").to_string(),
        pos: f("current_time").unwrap_or(0.0),
        dur: f("duration").unwrap_or(0.0),
        rate: f("playback_rate").unwrap_or(1.0),
        volume: (f("volume_level").unwrap_or(0.0) * 100.0).round() as f32,
        muted: v.get("volume_muted").and_then(|x| x.as_bool()).unwrap_or(false),
    }
}

impl App {
    fn new(shot: Option<PathBuf>) -> Self {
        let (tx, rx) = channel();
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let videos = home.join("Videos");
        let dir = if videos.is_dir() { videos } else { home };
        let mut app = App {
            tx,
            rx,
            devices: vec![],
            device: None,
            scanning: false,
            dir_edit: dir.display().to_string(),
            dir,
            entries: vec![],
            show_all: false,
            selected: None,
            url: String::new(),
            status: Status::default(),
            status_at: Instant::now(),
            polling: false,
            last_poll: Instant::now() - Duration::from_secs(10),
            seek_sent: Instant::now() - Duration::from_secs(10),
            pending_seek: None,
            vol_edit: None,
            server: None,
            log: "Ready. Pick a movie and double-click it to cast.".into(),
            frames: 0,
            progress: if shot.is_none() {
                progress_file().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse_progress(&t)).unwrap_or_default()
            } else {
                HashMap::new()
            },
            shot,
            current: None,
            last_save: Instant::now(),
        };
        app.read_dir();
        if app.shot.is_none() {
            app.scan();
        }
        app
    }

    fn base_cmd(&self) -> Command {
        let mut c = Command::new("catt");
        if let Some((_, host)) = self.device.and_then(|i| self.devices.get(i)) {
            c.args(["-d", host]);
        }
        c.stdin(Stdio::null());
        c
    }

    /// Run a short catt command in the background; report failures in the log line.
    fn run(&mut self, args: &[&str]) {
        let mut c = self.base_cmd();
        c.args(args);
        let tx = self.tx.clone();
        let what = args.join(" ");
        self.log = format!("catt {what}");
        std::thread::spawn(move || {
            let msg = match c.output() {
                Ok(o) if o.status.success() => format!("catt {what}: ok"),
                Ok(o) => format!("catt {what}: {}", String::from_utf8_lossy(&o.stderr).trim()),
                Err(e) => format!("Could not run catt: {e}"),
            };
            let _ = tx.send(Msg::Log(msg));
        });
        self.last_poll = Instant::now() - Duration::from_millis(700); // refresh soon
    }

    fn scan(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let out = Command::new("catt").args(["scan", "-j"]).stdin(Stdio::null()).output();
            let mut list = vec![];
            if let Ok(o) = out {
                if let Ok(serde_json::Value::Object(m)) = serde_json::from_slice(&o.stdout) {
                    for (name, v) in m {
                        let host = v.get("host").and_then(|h| h.as_str()).unwrap_or("").to_string();
                        list.push((name, host));
                    }
                }
            }
            let _ = tx.send(Msg::Devices(list));
        });
    }

    fn poll(&mut self) {
        if self.polling || self.shot.is_some() || self.last_poll.elapsed() < Duration::from_millis(1500) {
            return;
        }
        self.polling = true;
        self.last_poll = Instant::now();
        let mut c = self.base_cmd();
        c.args(["info", "-j"]).stderr(Stdio::null());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let st = c
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
                .map(|v| parse_status(&v));
            let _ = tx.send(Msg::Status(st));
        });
    }

    fn stop_server(&mut self) {
        if let Some(mut c) = self.server.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Note where the current cast is, and write it to disk every few seconds (or now with `force`).
    fn remember(&mut self, force: bool) {
        let Some(cur) = self.current.clone() else { return };
        let (pos, dur) = (self.est_pos(), self.status.dur);
        if matches!(self.status.state.as_str(), "PLAYING" | "PAUSED") && dur > 0.0 {
            if pos > dur - 60.0 || pos > dur * 0.95 {
                self.progress.remove(&cur); // watched to the end: start fresh next time
            } else if pos > 10.0 {
                self.progress.insert(cur, (pos, dur));
            }
        }
        if (force || self.last_save.elapsed() > Duration::from_secs(5)) && self.shot.is_none() {
            self.last_save = Instant::now();
            if let Some(f) = progress_file() {
                let mut text = String::new();
                for (t, (p, d)) in &self.progress {
                    text += &format!("{:.0}\t{:.0}\t{t}\n", p, d);
                }
                let _ = std::fs::create_dir_all(f.parent().unwrap());
                let _ = std::fs::write(f, text);
            }
        }
    }

    fn resume_at(&self, target: &str) -> Option<f64> {
        self.progress.get(target).map(|p| p.0)
    }

    fn cast(&mut self, target: String, from_start: bool) {
        self.remember(true);
        self.stop_server();
        let start = if from_start { None } else { self.resume_at(&target) };
        let mut c = self.base_cmd();
        c.args(["cast", &target]).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(t) = start {
            c.args(["-t", &format!("{}", t as u64)]);
        }
        match c.spawn() {
            Ok(child) => {
                self.server = Some(child); // catt keeps serving local files until killed
                self.status.title = Path::new(&target)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(target.clone());
                self.status.state = "BUFFERING".into();
                self.status.pos = start.unwrap_or(0.0);
                self.status_at = Instant::now();
                self.seek_sent = Instant::now(); // ignore polls from before the new video loads
                self.log = match start {
                    Some(t) => format!("Resuming {} at {}…", self.status.title, fmt_time(t)),
                    None => format!("Casting {}…", self.status.title),
                };
                self.current = Some(target);
            }
            Err(e) => self.log = format!("Could not run catt: {e}"),
        }
        self.last_poll = Instant::now() - Duration::from_millis(500);
    }

    fn stop(&mut self) {
        self.remember(true);
        self.current = None;
        self.run(&["stop"]);
        self.stop_server();
        self.status.state = "IDLE".into();
    }

    fn est_pos(&self) -> f64 {
        let s = &self.status;
        let mut p = s.pos;
        if s.state == "PLAYING" {
            p += self.status_at.elapsed().as_secs_f64() * s.rate;
        }
        if s.dur > 0.0 { p.min(s.dur) } else { p }
    }

    /// VLC-style relative jump. Repeated presses add up and are sent as one seek.
    fn nudge(&mut self, delta: f64) {
        let base = self.pending_seek.map(|p| p.0).unwrap_or_else(|| self.est_pos());
        let mut t = (base + delta).max(0.0);
        if self.status.dur > 0.0 {
            t = t.min(self.status.dur - 1.0).max(0.0);
        }
        self.pending_seek = Some((t, Instant::now()));
    }

    fn seek_now(&mut self, t: f64) {
        self.pending_seek = None;
        self.status.pos = t;
        self.status_at = Instant::now();
        self.seek_sent = Instant::now();
        self.run(&["seek", &format!("{}", t.round() as u64)]);
    }

    fn toggle(&mut self) {
        self.run(&["play_toggle"]);
        let p = self.est_pos();
        self.status.pos = p;
        self.status_at = Instant::now();
        self.status.state = if self.status.state == "PLAYING" { "PAUSED".into() } else { "PLAYING".into() };
    }

    fn set_volume(&mut self, v: f32) {
        self.status.volume = v;
        self.run(&["volume", &format!("{}", v.round() as i32)]);
    }

    fn mute(&mut self) {
        self.status.muted = !self.status.muted;
        let m = if self.status.muted { "true" } else { "false" };
        self.run(&["volumemute", m]);
    }

    fn read_dir(&mut self) {
        self.entries.clear();
        match std::fs::read_dir(&self.dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let p = e.path();
                    let hidden = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'));
                    if hidden {
                        continue;
                    }
                    let is_dir = p.is_dir();
                    if is_dir || self.show_all || is_media(&p) {
                        self.entries.push((p, is_dir));
                    }
                }
                self.entries.sort_by_key(|(p, d)| {
                    (!*d, p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default())
                });
            }
            Err(e) => self.log = format!("Can't open folder: {e}"),
        }
        self.dir_edit = self.dir.display().to_string();
    }

    fn go(&mut self, d: PathBuf) {
        self.dir = d;
        self.selected = None;
        self.read_dir();
    }

    fn keys(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        use egui::{Key, Modifiers};
        let mut acts: Vec<Box<dyn FnOnce(&mut App)>> = vec![];
        ctx.input_mut(|i| {
            // Longest modifier combos first, like VLC: Shift 3s, plain 10s, Ctrl 1 min, Ctrl+Alt 5 min.
            for (key, sign) in [(Key::ArrowRight, 1.0), (Key::ArrowLeft, -1.0)] {
                let step = if i.consume_key(Modifiers::CTRL | Modifiers::ALT, key) {
                    300.0
                } else if i.consume_key(Modifiers::CTRL, key) {
                    60.0
                } else if i.consume_key(Modifiers::SHIFT, key) {
                    3.0
                } else if i.consume_key(Modifiers::NONE, key) {
                    10.0
                } else {
                    continue;
                };
                acts.push(Box::new(move |a| a.nudge(sign * step)));
            }
            if i.consume_key(Modifiers::NONE, Key::Space) {
                acts.push(Box::new(|a| a.toggle()));
            }
            if i.consume_key(Modifiers::NONE, Key::M) {
                acts.push(Box::new(|a| a.mute()));
            }
            if i.consume_key(Modifiers::NONE, Key::S) {
                acts.push(Box::new(|a| a.stop()));
            }
            for (key, d) in [(Key::ArrowUp, 5.0), (Key::ArrowDown, -5.0)] {
                if i.consume_key(Modifiers::NONE, key) {
                    acts.push(Box::new(move |a| {
                        let v = (a.status.volume + d).clamp(0.0, 100.0);
                        a.set_volume(v)
                    }));
                }
            }
        });
        for a in acts {
            a(self);
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let playing = self.status.state == "PLAYING";
        let title = if self.status.title.is_empty() { "Nothing playing" } else { &self.status.title };
        ui.horizontal(|ui| {
            ui.heading(egui::RichText::new(title).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let st = if self.status.state.is_empty() { "IDLE" } else { &self.status.state };
                ui.label(egui::RichText::new(st.to_lowercase()).weak());
            });
        });

        // Seek bar
        let dur = self.status.dur.max(0.0);
        let shown = self.pending_seek.map(|p| p.0).unwrap_or_else(|| self.est_pos());
        ui.horizontal(|ui| {
            ui.monospace(fmt_time(shown));
            let right = fmt_time(dur);
            let w = ui.available_width() - 12.0 - 8.0 * right.len() as f32;
            ui.spacing_mut().slider_width = w.max(80.0);
            let mut v = shown;
            let r = ui.add_enabled(
                dur > 0.0,
                egui::Slider::new(&mut v, 0.0..=dur.max(1.0)).show_value(false).trailing_fill(true),
            );
            if r.changed() {
                self.pending_seek = Some((v, Instant::now() + Duration::from_secs(3600)));
            }
            if self.pending_seek.is_some() && (r.drag_stopped() || (r.changed() && !r.dragged())) {
                self.seek_now(v);
            }
            ui.monospace(right);
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let big = |t: &str| egui::Button::new(egui::RichText::new(t).size(18.0)).min_size(egui::vec2(44.0, 34.0));
            for (lbl, d, tip) in [("⏪ 1m", -60.0, "Back 1 minute (Ctrl+←)"), ("◀ 10s", -10.0, "Back 10 seconds (←)")] {
                if ui.add(egui::Button::new(lbl).min_size(egui::vec2(56.0, 34.0))).on_hover_text(tip).clicked() {
                    self.nudge(d);
                }
            }
            if ui.add(big(if playing { "⏸" } else { "▶" })).on_hover_text("Play / pause (Space)").clicked() {
                self.toggle();
            }
            if ui.add(big("⏹")).on_hover_text("Stop (S)").clicked() {
                self.stop();
            }
            for (lbl, d, tip) in [("10s ▶", 10.0, "Forward 10 seconds (→)"), ("1m ⏩", 60.0, "Forward 1 minute (Ctrl+→)")] {
                if ui.add(egui::Button::new(lbl).min_size(egui::vec2(56.0, 34.0))).on_hover_text(tip).clicked() {
                    self.nudge(d);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().slider_width = 130.0;
                let mut vol = self.vol_edit.unwrap_or(self.status.volume);
                let r = ui.add(egui::Slider::new(&mut vol, 0.0..=100.0).suffix("%").integer());
                if r.changed() {
                    self.vol_edit = Some(vol);
                }
                if self.vol_edit.is_some() && !r.dragged() {
                    self.vol_edit = None;
                    self.set_volume(vol);
                }
                let icon = if self.status.muted { "🔇" } else { "🔊" };
                if ui.add(egui::Button::new(icon).min_size(egui::vec2(34.0, 34.0))).on_hover_text("Mute (M)").clicked() {
                    self.mute();
                }
            });
        });
        ui.add_space(2.0);
        ui.label(egui::RichText::new(&self.log).small().weak());
    }

    fn browser(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("⬆ Up").clicked() {
                if let Some(p) = self.dir.parent().map(Path::to_path_buf) {
                    self.go(p);
                }
            }
            if ui.button("🏠").on_hover_text("Home folder").clicked() {
                if let Some(h) = std::env::var_os("HOME") {
                    self.go(PathBuf::from(h));
                }
            }
            if ui.checkbox(&mut self.show_all, "All files").changed() {
                self.read_dir();
            }
            let r = ui.add(egui::TextEdit::singleline(&mut self.dir_edit).desired_width(f32::INFINITY));
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                let p = PathBuf::from(self.dir_edit.trim());
                if p.is_dir() {
                    self.go(p);
                } else {
                    self.log = "That folder doesn't exist.".into();
                }
            }
        });
        ui.separator();

        let mut open: Option<PathBuf> = None;
        let mut cast: Option<(PathBuf, bool)> = None; // (file, from start)
        let avail = ui.available_height() - 36.0;
        egui::ScrollArea::vertical().max_height(avail).auto_shrink([false, false]).show(ui, |ui| {
            if self.entries.is_empty() {
                ui.label(egui::RichText::new("No movies in this folder.").weak());
            }
            for (p, is_dir) in &self.entries {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let label = match self.progress.get(&p.display().to_string()) {
                    _ if *is_dir => format!("📁  {name}"),
                    Some((t, d)) => format!("🎬  {name}   ⏵ {} / {}", fmt_time(*t), fmt_time(*d)),
                    None => format!("🎬  {name}"),
                };
                let sel = self.selected.as_ref() == Some(p);
                let r = ui.add(egui::Button::selectable(sel, label).wrap_mode(egui::TextWrapMode::Truncate));
                if r.clicked() {
                    self.selected = Some(p.clone());
                }
                if r.double_clicked() {
                    if *is_dir { open = Some(p.clone()) } else { cast = Some((p.clone(), false)) }
                }
            }
        });
        if let Some(p) = open {
            self.go(p);
        }

        ui.horizontal(|ui| {
            let can = self.selected.as_ref().is_some_and(|p| !p.is_dir());
            let resume = self.selected.as_ref().and_then(|p| self.resume_at(&p.display().to_string()));
            let label = match resume {
                Some(t) => format!("📺 Resume at {}", fmt_time(t)),
                None => "📺 Cast selected".into(),
            };
            if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                cast = self.selected.clone().map(|p| (p, false));
            }
            if can && resume.is_some() && ui.button("⏮ From start").clicked() {
                cast = self.selected.clone().map(|p| (p, true));
            }
            ui.separator();
            ui.label("or link:");
            let btn_w = 60.0;
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .hint_text("https://… (YouTube, video URL)")
                    .desired_width(ui.available_width() - btn_w),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Cast").clicked() || enter) && !self.url.trim().is_empty() {
                self.cast(self.url.trim().to_string(), false);
            }
        });
        if let Some((p, from_start)) = cast {
            self.cast(p.display().to_string(), from_start);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Devices(d) => {
                    self.scanning = false;
                    self.log = format!("Found {} device(s).", d.len());
                    if self.device.is_none() && !d.is_empty() {
                        self.device = Some(0);
                    }
                    self.devices = d;
                }
                Msg::Status(s) => {
                    self.polling = false;
                    if let Some(mut s) = s {
                        // Don't let a stale reply undo a seek or volume change we just made.
                        if self.seek_sent.elapsed() < Duration::from_millis(2500) || self.pending_seek.is_some() {
                            s.pos = self.est_pos();
                            s.state = self.status.state.clone();
                        }
                        if s.title.is_empty() && s.state != "IDLE" {
                            s.title = self.status.title.clone();
                        }
                        self.status = s;
                        self.status_at = Instant::now();
                        self.remember(false);
                    }
                }
                Msg::Log(l) => self.log = l,
            }
        }
        if let Some((t, at)) = self.pending_seek {
            if at.elapsed() > Duration::from_millis(400) {
                self.seek_now(t);
            }
        }
        for f in ctx.input(|i| i.raw.dropped_files.clone()) {
            self.cast(f.path().display().to_string(), false);
        }
        self.keys(ctx);
        self.poll();

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("📡 Oxicast").strong().size(18.0));
                ui.separator();
                ui.label("Cast to:");
                let cur = match self.device.and_then(|i| self.devices.get(i)) {
                    Some((n, h)) => format!("{n}  ({h})"),
                    None => "Default device".into(),
                };
                egui::ComboBox::from_id_salt("dev").selected_text(cur).width(260.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.device, None, "Default device");
                    for (i, (n, h)) in self.devices.iter().enumerate() {
                        ui.selectable_value(&mut self.device, Some(i), format!("{n}  ({h})"));
                    }
                });
                if self.scanning {
                    ui.spinner();
                    ui.label("Scanning…");
                } else if ui.button("🔍 Scan").clicked() {
                    self.scan();
                }
            });
            ui.add_space(6.0);
        });

        egui::Panel::bottom("player").show(ui, |ui| {
            ui.add_space(8.0);
            self.controls(ui);
            ui.add_space(6.0);
        });

        egui::CentralPanel::default().show(ui, |ui| self.browser(ui));

        // Screenshot mode: draw ~120 frames, save the picture, quit.
        if let Some(path) = self.shot.clone() {
            self.frames += 1;
            if self.frames == 120 {
                let c = ctx.clone();
                ctx.request_screenshot(move |image| {
                    let [w, h] = image.resolution();
                    let px: Vec<u8> = image.pixels().iter().flat_map(|c| c.to_array()).collect();
                    if let Some(d) = path.parent() {
                        let _ = std::fs::create_dir_all(d);
                    }
                    if let Err(err) = image::save_buffer(&path, &px, w as u32, h as u32, image::ColorType::Rgba8) {
                        eprintln!("screenshot failed: {err}");
                    }
                    c.send_viewport_cmd(egui::ViewportCommand::Close);
                    c.request_repaint();
                });
            }
        }
        ctx.request_repaint_after(if self.shot.is_some() { Duration::ZERO } else { Duration::from_millis(250) });
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.remember(true);
        self.stop_server(); // closing the app ends catt's local file server too
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_catt_info() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"current_time":4.6,"duration":9141.7,"player_state":"PLAYING","playback_rate":1,
                "volume_level":0.35,"volume_muted":false,"media_metadata":{"title":"Movie"}}"#,
        )
        .unwrap();
        let s = parse_status(&v);
        assert_eq!((s.title.as_str(), s.state.as_str(), s.volume), ("Movie", "PLAYING", 35.0));
        assert_eq!(fmt_time(s.dur), "2:32:21");
        assert_eq!(fmt_time(65.0), "1:05");
        let p = parse_progress("120\t5400\t/v/a b.mkv\nbad line\n");
        assert_eq!(p.get("/v/a b.mkv"), Some(&(120.0, 5400.0)));
        assert_eq!(p.len(), 1);
        assert!(is_media(Path::new("a/B.MKV")) && !is_media(Path::new("a.txt")));
    }
}
