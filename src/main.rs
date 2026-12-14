#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod audio;
mod live_relay;
mod net;
mod relay;
mod stream;
mod windows_list;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adb::{AdbDevice, AdbTunnel};
use eframe::egui;
use live_relay::LiveRelayServer;
use net::LocalAddr;
use relay::RelayServer;
use stream::{
    build_low_latency_receive_args, build_low_latency_send_args, build_receive_args,
    build_send_args, build_usb_live_args, build_usb_send_args, probe_capabilities, Capabilities,
    CaptureBackend, Mode, Settings, Source, Streamer, Transport, VideoEncoder, MAX_LOG_LINES,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UsbMode {
    UltraLowLatency,
    Compatible,
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([580.0, 960.0])
            .with_min_inner_size([500.0, 700.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Streamlet",
        options,
        Box::new(|cc| {
            install_theme(&cc.egui_ctx);
            Ok(Box::new(Studio::new()))
        }),
    )
}

const FPS: [u32; 2] = [30, 60];
const HEIGHTS: [u32; 4] = [0, 1080, 720, 480];

// Palette: near-black backdrop, raised cards, one green accent.
const BG: egui::Color32 = egui::Color32::from_rgb(14, 16, 20);
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(23, 26, 33);
const WELL_BG: egui::Color32 = egui::Color32::from_rgb(11, 13, 17);
const BORDER: egui::Color32 = egui::Color32::from_rgb(40, 45, 54);
const TEXT: egui::Color32 = egui::Color32::from_rgb(231, 235, 242);
const MUTED: egui::Color32 = egui::Color32::from_rgb(148, 156, 169);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(64, 205, 137);
const ACCENT_INK: egui::Color32 = egui::Color32::from_rgb(10, 26, 18);
const DANGER: egui::Color32 = egui::Color32::from_rgb(235, 96, 106);
const WARN: egui::Color32 = egui::Color32::from_rgb(235, 176, 80);

fn install_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        let visuals = &mut style.visuals;
        visuals.panel_fill = BG;
        visuals.window_fill = BG;
        visuals.extreme_bg_color = WELL_BG;
        visuals.faint_bg_color = egui::Color32::from_rgb(27, 30, 37);
        visuals.override_text_color = Some(TEXT);
        visuals.selection.bg_fill = egui::Color32::from_rgb(38, 92, 66);
        visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
        visuals.hyperlink_color = ACCENT;

        let radius = egui::CornerRadius::same(6);
        for widgets in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
            &mut visuals.widgets.noninteractive,
        ] {
            widgets.corner_radius = radius;
        }
        visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(34, 38, 46);
        visuals.widgets.inactive.bg_stroke =
            egui::Stroke::new(1.0, egui::Color32::from_rgb(48, 54, 64));
        visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(44, 50, 60);
        visuals.widgets.hovered.bg_stroke =
            egui::Stroke::new(1.0, egui::Color32::from_rgb(74, 84, 98));
        visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(54, 62, 74);
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);

        style.spacing.item_spacing = egui::vec2(9.0, 6.0);
        style.spacing.button_padding = egui::vec2(11.0, 6.0);
        style.spacing.slider_width = 180.0;
        style.spacing.combo_width = 130.0;
        style.spacing.scroll.bar_width = 7.0;

        use egui::{FontFamily, FontId, TextStyle};
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(14.5, FontFamily::Proportional));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::new(14.0, FontFamily::Proportional));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::new(11.5, FontFamily::Proportional));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace));
    });
}

/// A raised, rounded section with a small all-caps title.
fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(13, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(title.to_uppercase())
                    .size(10.5)
                    .strong()
                    .color(MUTED),
            );
            ui.add_space(5.0);
            add(ui)
        })
        .inner
}

fn engine_badge(ui: &mut egui::Ui, name: &str, path: Option<&PathBuf>) {
    match path {
        Some(p) => {
            ui.label(
                egui::RichText::new(format!("● {name} ready"))
                    .size(11.0)
                    .color(ACCENT),
            )
            .on_hover_text(p.display().to_string());
        }
        None => {
            ui.label(
                egui::RichText::new(format!("● {name} missing"))
                    .size(11.0)
                    .color(DANGER),
            );
        }
    }
}

fn accent_button(text: &str, min_width: f32) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .strong()
            .size(14.5)
            .color(ACCENT_INK),
    )
    .fill(ACCENT)
    .corner_radius(8)
    .min_size(egui::vec2(min_width, 38.0))
}

fn danger_button(text: &str, min_width: f32) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .strong()
            .color(egui::Color32::from_rgb(255, 240, 240)),
    )
    .fill(egui::Color32::from_rgb(145, 40, 50))
    .corner_radius(8)
    .min_size(egui::vec2(min_width, 38.0))
}

fn error_banner(ui: &mut egui::Ui, message: &str) {
    egui::Frame::new()
        .fill(egui::Color32::from_rgb(48, 22, 27))
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(112, 46, 54)))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("!").strong().color(DANGER));
                ui.label(
                    egui::RichText::new(message)
                        .size(13.0)
                        .color(egui::Color32::from_rgb(255, 176, 182)),
                );
            });
        });
}

/// Painted by hand so the pill is exactly as tall as its text, regardless of
/// the height of the row it sits in.
fn status_pill(ui: &mut egui::Ui, label: &str, fg: egui::Color32, bg: egui::Color32) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(11.5),
        fg,
    );
    let padding = egui::vec2(11.0, 5.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + padding * 2.0, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(20), bg);
    ui.painter().galley(rect.min + padding, galley, fg);
}

fn find_program(name: &str) -> Option<PathBuf> {
    let exe = format!("{name}.exe");
    let mut next_to_exe = Vec::new();
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            next_to_exe.push(dir.join(&exe));
        }
    }
    next_to_exe.push(PathBuf::from(&exe));
    if let Some(found) = next_to_exe.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let on_path = std::process::Command::new(name)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    on_path.then(|| PathBuf::from(name))
}

struct Studio {
    ffmpeg: Option<PathBuf>,
    ffplay: Option<PathBuf>,
    adb: Option<PathBuf>,
    mode: Mode,
    transport: Transport,
    low_latency: bool,
    source: Source,
    titles: Vec<String>,
    picked: Option<String>,
    adb_devices: Vec<AdbDevice>,
    adb_probed: bool,
    adb_error: Option<String>,
    picked_serial: Option<String>,
    auto_open_on_device: bool,
    usb_mode: UsbMode,
    local_addrs: Vec<LocalAddr>,
    fps: u32,
    height: u32,
    kbps: u32,
    port: u16,
    host: String,
    audio: bool,
    mic: bool,
    mic_device: Option<String>,
    mics: Vec<String>,
    /// Capture levels shared with the running audio thread, so sliders work live.
    volumes: Arc<audio::Volumes>,
    hw_accel: bool,
    caps: Capabilities,
    caps_rx: Option<std::sync::mpsc::Receiver<Capabilities>>,
    streamer: Option<Streamer>,
    relay: Option<RelayServer>,
    live_relay: Option<LiveRelayServer>,
    tunnel: Option<AdbTunnel>,
    started: Option<Instant>,
    log: Arc<Mutex<Vec<String>>>,
    error: Option<String>,
}

impl Studio {
    fn new() -> Self {
        let ffmpeg = find_program("ffmpeg");
        let caps_rx = ffmpeg.as_ref().map(|path| {
            let (tx, rx) = std::sync::mpsc::channel();
            let path = path.clone();
            std::thread::spawn(move || {
                let _ = tx.send(probe_capabilities(&path));
            });
            rx
        });
        let mics = audio::input_names();
        let mic_device = audio::preferred_input(&mics);
        Self {
            ffmpeg,
            ffplay: find_program("ffplay"),
            adb: adb::find_adb(),
            mode: Mode::Send,
            transport: Transport::Network,
            low_latency: false,
            source: Source::Desktop,
            titles: windows_list::window_titles(),
            picked: None,
            adb_devices: Vec::new(),
            adb_probed: false,
            adb_error: None,
            picked_serial: None,
            auto_open_on_device: true,
            usb_mode: UsbMode::UltraLowLatency,
            local_addrs: net::local_ipv4_addrs(),
            fps: 30,
            height: 720,
            kbps: 4000,
            port: 5000,
            host: String::new(),
            audio: true,
            mic: false,
            mic_device,
            mics,
            volumes: Arc::new(audio::Volumes::default()),
            hw_accel: true,
            caps: Capabilities::default(),
            caps_rx,
            streamer: None,
            relay: None,
            live_relay: None,
            tunnel: None,
            started: None,
            log: Arc::new(Mutex::new(Vec::new())),
            error: None,
        }
    }

    fn refresh_ips(&mut self) {
        self.local_addrs = net::local_ipv4_addrs();
    }

    fn refresh_adb(&mut self) {
        self.adb_probed = true;
        self.adb_error = None;
        if self.adb.is_none() {
            self.adb = adb::find_adb();
        }
        let Some(adb) = &self.adb else {
            self.adb_devices.clear();
            self.picked_serial = None;
            return;
        };
        match adb::list_devices(adb) {
            Ok(list) => {
                let keep = self
                    .picked_serial
                    .as_ref()
                    .filter(|sel| list.iter().any(|d| &d.serial == *sel))
                    .cloned();
                self.picked_serial = keep.or_else(|| {
                    list.iter()
                        .find(|d| d.is_ready())
                        .or_else(|| list.first())
                        .map(|d| d.serial.clone())
                });
                self.adb_devices = list;
            }
            Err(e) => {
                self.adb_devices.clear();
                self.picked_serial = None;
                self.adb_error = Some(e);
            }
        }
    }

    fn selected_adb_device(&self) -> Option<&AdbDevice> {
        let serial = self.picked_serial.as_deref()?;
        self.adb_devices.iter().find(|d| d.serial == serial)
    }

    fn push_log(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        if log.len() >= MAX_LOG_LINES {
            log.remove(0);
        }
        log.push(line);
    }

    fn stop(&mut self) {
        self.streamer = None;
        self.relay = None;
        self.live_relay = None;
        self.tunnel = None;
        self.started = None;
    }

    fn open_on_device(&self, adb: PathBuf, serial: String, port: u16) {
        let log = self.log.clone();
        let url = format!("http://127.0.0.1:{port}");
        std::thread::spawn(move || {
            if let Err(e) = adb::open_url_on_device(&adb, &serial, &url) {
                let mut lines = log.lock().unwrap();
                if lines.len() >= MAX_LOG_LINES {
                    lines.remove(0);
                }
                lines.push(format!("Could not auto-open browser on device: {e}"));
            }
        });
    }

    fn start(&mut self) {
        self.error = None;
        if let Some(rx) = &self.caps_rx {
            if let Ok(c) = rx.try_recv() {
                self.caps = c;
                self.caps_rx = None;
            }
        }
        let (capture, encoder) = if self.hw_accel {
            (self.caps.capture, self.caps.encoder)
        } else {
            (CaptureBackend::Gdigrab, VideoEncoder::Libx264)
        };
        let settings = Settings {
            mode: self.mode,
            source: self.source,
            window_title: self.picked.clone().unwrap_or_default(),
            fps: self.fps,
            height: self.height,
            kbps: self.kbps,
            port: self.port,
            host: self.host.trim().to_string(),
            audio: self.audio,
            mic: self.mic,
            mic_device: self.mic_device.clone(),
            capture,
            encoder,
        };
        if settings.port == 0 {
            self.error = Some("Port must be between 1 and 65535.".into());
            return;
        }

        match settings.mode {
            Mode::Receive => {
                if !self.low_latency && settings.host.is_empty() {
                    self.error = Some("Enter the sender's IP address.".into());
                    return;
                }
                let Some(ffplay) = self.ffplay.clone() else {
                    self.error = Some(
                        "ffplay not found (it ships with ffmpeg). Put ffplay.exe next to this app or on PATH.".into(),
                    );
                    return;
                };
                let args = if self.low_latency {
                    build_low_latency_receive_args(settings.port)
                } else {
                    build_receive_args(&settings.host, settings.port)
                };
                self.push_log(format!("> {} {}", ffplay.display(), args.join(" ")));
                match Streamer::spawn(&ffplay, &args, self.log.clone()) {
                    Ok(s) => {
                        self.streamer = Some(s);
                        self.started = Some(Instant::now());
                    }
                    Err(e) => self.error = Some(format!("Could not start ffplay: {e}")),
                }
            }
            Mode::Send => {
                if settings.source == Source::Window && settings.window_title.is_empty() {
                    self.error = Some("Pick the window you want to capture.".into());
                    return;
                }
                let Some(ffmpeg) = self.ffmpeg.clone() else {
                    self.error = Some(
                        "ffmpeg not found. Put ffmpeg.exe next to this app or on PATH.".into(),
                    );
                    return;
                };

                if self.transport == Transport::UsbCable {
                    self.start_usb_send(ffmpeg, settings);
                } else if self.low_latency {
                    if settings.host.is_empty() {
                        self.error = Some(
                            "Low latency (UDP) sends straight to the receiver — enter its IP.".into(),
                        );
                        return;
                    }
                    let args = build_low_latency_send_args(&settings);
                    self.start_network_send(ffmpeg, settings, args);
                } else {
                    let args = build_send_args(&settings);
                    self.start_network_send(ffmpeg, settings, args);
                }
            }
        }
    }

    fn open_audio_pipe(
        &mut self,
        source: audio::Source,
    ) -> Result<std::sync::mpsc::Sender<std::process::ChildStdin>, ()> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stdin_tx, stdin_rx) = std::sync::mpsc::channel();
        let log = self.log.clone();
        let volumes = self.volumes.clone();
        std::thread::spawn(move || audio::run(ready_tx, stdin_rx, log, source, volumes));
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(stdin_tx),
            Ok(Err(e)) => {
                self.error = Some(format!("Audio unavailable: {e}"));
                Err(())
            }
            Err(_) => {
                self.error = Some("Audio: timed out opening the capture device.".into());
                Err(())
            }
        }
    }

    fn start_network_send(&mut self, ffmpeg: PathBuf, settings: Settings, args: Vec<String>) {
        let audio_out = if settings.audio || settings.mic {
            match self.open_audio_pipe(audio_source(&settings)) {
                Ok(tx) => Some(tx),
                Err(()) => return,
            }
        } else {
            None
        };

        self.push_log(format!("> {} {}", ffmpeg.display(), args.join(" ")));
        let spawned = if audio_out.is_some() {
            Streamer::spawn_with_stdin(&ffmpeg, &args, self.log.clone())
        } else {
            Streamer::spawn(&ffmpeg, &args, self.log.clone())
        };
        match spawned {
            Ok(mut s) => {
                if let (Some(tx), Some(stdin)) = (audio_out, s.take_stdin()) {
                    let _ = tx.send(stdin);
                }
                self.streamer = Some(s);
                self.started = Some(Instant::now());
            }
            Err(e) => self.error = Some(format!("Could not start ffmpeg: {e}")),
        }
    }

    fn start_usb_send(&mut self, ffmpeg: PathBuf, settings: Settings) {
        let mut tunnel = None;
        if self.adb.is_some() && !self.adb_probed {
            self.refresh_adb();
        }
        if let Some(dev) = self.selected_adb_device().cloned() {
            if !dev.is_ready() {
                self.error = Some(format!(
                    "Android device {} is '{}'. Unlock the phone, allow USB debugging, and click Refresh.",
                    dev.serial, dev.state
                ));
                return;
            }
            if let Some(adb) = &self.adb {
                match AdbTunnel::open(adb, &dev.serial, settings.port, settings.port) {
                    Ok(t) => {
                        self.push_log(format!(
                            "USB tunnel ready: adb reverse tcp:{} -> tcp:{} ({})",
                            settings.port, settings.port, dev.serial
                        ));
                        tunnel = Some(t);
                    }
                    Err(e) => {
                        self.error = Some(e);
                        return;
                    }
                }
            }
        } else {
            self.refresh_ips();
            self.push_log(format!(
                "No ADB device selected — serving HTTP stream on port {} for USB Tethering / LAN.",
                settings.port
            ));
        }

        if self.usb_mode == UsbMode::UltraLowLatency {
            let (listener, mut live_relay) = match LiveRelayServer::bind(settings.port, settings.audio) {
                Ok(v) => v,
                Err(e) => {
                    self.error = Some(format!("Could not bind port {}: {e}", settings.port));
                    return;
                }
            };

            if settings.audio || settings.mic {
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let pcm_tx = live_relay.pcm_sender();
                let log = self.log.clone();
                let source = audio_source(&settings);
                let volumes = self.volumes.clone();
                std::thread::spawn(move || {
                    audio::run_pcm(ready_tx, log, source, volumes, move |pcm| pcm_tx.send(pcm))
                });
                match ready_rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        self.error = Some(format!("Audio unavailable: {e}"));
                        return;
                    }
                    Err(_) => {
                        self.error = Some("Audio: timed out opening the capture device.".into());
                        return;
                    }
                }
            }

            let args = build_usb_live_args(&settings);
            self.push_log(format!("> {} {}", ffmpeg.display(), args.join(" ")));
            match Streamer::spawn_piped_stdout(&ffmpeg, &args, self.log.clone(), false) {
                Ok(mut s) => {
                    let Some(stdout) = s.take_stdout() else {
                        self.error = Some("Internal error: ffmpeg stdout was not piped.".into());
                        return;
                    };
                    live_relay.start(listener, stdout, self.log.clone());
                    if self.auto_open_on_device {
                        if let (Some(adb), Some(t)) = (self.adb.clone(), tunnel.as_ref()) {
                            self.open_on_device(adb, t.serial().to_string(), settings.port);
                        }
                    }
                    self.tunnel = tunnel;
                    self.live_relay = Some(live_relay);
                    self.streamer = Some(s);
                    self.started = Some(Instant::now());
                }
                Err(e) => self.error = Some(format!("Could not start ffmpeg: {e}")),
            }
            return;
        }

        let (listener, mut relay) = match RelayServer::bind(settings.port, settings.audio) {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(format!("Could not bind port {}: {e}", settings.port));
                return;
            }
        };

        let audio_out = if settings.audio || settings.mic {
            match self.open_audio_pipe(audio_source(&settings)) {
                Ok(tx) => Some(tx),
                Err(()) => return,
            }
        } else {
            None
        };

        let args = build_usb_send_args(&settings);
        self.push_log(format!("> {} {}", ffmpeg.display(), args.join(" ")));
        match Streamer::spawn_piped_stdout(&ffmpeg, &args, self.log.clone(), audio_out.is_some()) {
            Ok(mut s) => {
                if let (Some(tx), Some(stdin)) = (audio_out, s.take_stdin()) {
                    let _ = tx.send(stdin);
                }
                let Some(stdout) = s.take_stdout() else {
                    self.error = Some("Internal error: ffmpeg stdout was not piped.".into());
                    return;
                };
                relay.start(listener, stdout, self.log.clone());
                if self.auto_open_on_device {
                    if let (Some(adb), Some(t)) = (self.adb.clone(), tunnel.as_ref()) {
                        self.open_on_device(adb, t.serial().to_string(), settings.port);
                    }
                }
                self.tunnel = tunnel;
                self.relay = Some(relay);
                self.streamer = Some(s);
                self.started = Some(Instant::now());
            }
            Err(e) => self.error = Some(format!("Could not start ffmpeg: {e}")),
        }
    }

    fn poll_process(&mut self) {
        let Some(status) = self.streamer.as_mut().and_then(Streamer::poll) else {
            return;
        };
        let mode = self.mode;
        let transport = self.transport;
        self.stop();
        let msg = match (mode, transport) {
            (Mode::Send, Transport::Network) => format!(
                "ffmpeg stopped ({status}) — see the log. Common causes: receiver disconnected, system-audio capture failed (try turning off 'Mirror system sound'), or the captured window closed."
            ),
            (Mode::Send, Transport::UsbCable) => format!(
                "ffmpeg stopped ({status}) — see the log. Common causes: system-audio capture failed (try turning off 'Mirror system sound'), or the captured window closed."
            ),
            (Mode::Receive, _) => format!(
                "ffplay stopped ({status}) — could not connect, or the sender stopped. See the log."
            ),
        };
        self.error = Some(msg);
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let live = self.streamer.is_some();

        ui.horizontal_wrapped(|ui| {
            engine_badge(ui, "ffmpeg", self.ffmpeg.as_ref());
            if self.mode == Mode::Receive {
                engine_badge(ui, "ffplay", self.ffplay.as_ref());
            }
        });
        ui.add_space(7.0);

        card(ui, "Mode", |ui| {
            ui.add_enabled_ui(!live, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.mode, Mode::Send, "Send");
                    ui.selectable_value(&mut self.mode, Mode::Receive, "Receive");
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(match self.mode {
                            Mode::Send => "share this screen",
                            Mode::Receive => "watch another screen",
                        })
                        .small()
                        .color(MUTED),
                    );
                });
            });
        });

        if self.mode == Mode::Send {
            card(ui, "Capture", |ui| {
                ui.add_enabled_ui(!live, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.source, Source::Desktop, "Whole screen");
                        ui.selectable_value(&mut self.source, Source::Window, "A window");
                    });
                    if self.source == Source::Window {
                        ui.add_space(5.0);
                        let titles = self.titles.clone();
                        let mut picked = self.picked.clone();
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("window-picker")
                                .width(300.0)
                                .selected_text(
                                    picked.clone().unwrap_or_else(|| "Choose a window".into()),
                                )
                                .show_ui(ui, |ui| {
                                    for t in &titles {
                                        let selected = picked.as_deref() == Some(t.as_str());
                                        if ui.selectable_label(selected, t).clicked() {
                                            picked = Some(t.clone());
                                        }
                                    }
                                });
                            if ui.button("Refresh").clicked() {
                                self.titles = windows_list::window_titles();
                            }
                        });
                        self.picked = picked;
                    }
                });
            });

            card(ui, "Connection", |ui| {
                ui.add_enabled_ui(!live, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(
                            &mut self.transport,
                            Transport::Network,
                            "Wi-Fi / LAN",
                        );
                        let usb = ui.selectable_value(
                            &mut self.transport,
                            Transport::UsbCable,
                            "USB / Android",
                        );
                        if usb.clicked() && !self.adb_probed {
                            self.refresh_adb();
                        }
                    });
                    ui.add_space(5.0);

                    match self.transport {
                        Transport::Network => {
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.low_latency,
                                    false,
                                    "Reliable (TCP)",
                                );
                                ui.selectable_value(
                                    &mut self.low_latency,
                                    true,
                                    "Low latency (UDP)",
                                );
                            });
                            if self.low_latency {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.host)
                                        .hint_text("Receiver IP (press Connect there first)")
                                        .desired_width(f32::INFINITY),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "UDP drops a lost frame instead of queueing it, so the lag stays fixed at ~0.1 s. Weak Wi-Fi means an occasional brief glitch.",
                                    )
                                    .small()
                                    .color(MUTED),
                                );
                            } else {
                                let primary = self
                                    .local_addrs
                                    .first()
                                    .map(|a| a.ip.clone())
                                    .unwrap_or_else(|| "your-lan-ip".into());
                                let mut refresh_ips = false;
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new("Receiver enters")
                                            .small()
                                            .color(MUTED),
                                    );
                                    ui.label(
                                        egui::RichText::new(&primary)
                                            .monospace()
                                            .strong()
                                            .color(TEXT),
                                    );
                                    if ui.small_button("Copy").clicked() {
                                        ui.ctx().copy_text(primary.clone());
                                    }
                                    if ui.small_button("Refresh IPs").clicked() {
                                        refresh_ips = true;
                                    }
                                });
                                if refresh_ips {
                                    self.refresh_ips();
                                }
                                if self.local_addrs.len() > 1 {
                                    let list = self
                                        .local_addrs
                                        .iter()
                                        .map(LocalAddr::display_label)
                                        .collect::<Vec<_>>()
                                        .join(" · ");
                                    ui.label(
                                        egui::RichText::new(format!("All IPs: {list}"))
                                            .small()
                                            .color(MUTED),
                                    );
                                }
                            }
                        }
                        Transport::UsbCable => {
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.usb_mode,
                                    UsbMode::UltraLowLatency,
                                    "Ultra-low latency",
                                );
                                ui.selectable_value(
                                    &mut self.usb_mode,
                                    UsbMode::Compatible,
                                    "Compatible",
                                );
                            });
                            ui.label(
                                egui::RichText::new(match self.usb_mode {
                                    UsbMode::UltraLowLatency => {
                                        "Phone/tablet browser viewer (WebCodecs + raw PCM)."
                                    }
                                    UsbMode::Compatible => {
                                        "VLC / mpv or USB tethering via HTTP."
                                    }
                                })
                                .small()
                                .color(MUTED),
                            );
                            ui.add_space(2.0);
                            match &self.adb {
                                Some(p) => {
                                    ui.label(
                                        egui::RichText::new("● adb ready")
                                            .size(11.0)
                                            .color(ACCENT),
                                    )
                                    .on_hover_text(p.display().to_string());
                                }
                                None => {
                                    ui.label(
                                        egui::RichText::new(
                                            "adb.exe not found — optional; USB Tethering still works without it.",
                                        )
                                        .small()
                                        .color(WARN),
                                    );
                                }
                            }

                            if self.adb.is_some() {
                                let devices = self.adb_devices.clone();
                                let mut picked = self.picked_serial.clone();
                                let selected_label = devices
                                    .iter()
                                    .find(|d| picked.as_deref() == Some(d.serial.as_str()))
                                    .map(AdbDevice::label)
                                    .unwrap_or_else(|| "No USB debugging device found".into());
                                ui.horizontal(|ui| {
                                    egui::ComboBox::from_id_salt("adb-device")
                                        .width(300.0)
                                        .selected_text(selected_label)
                                        .show_ui(ui, |ui| {
                                            for d in &devices {
                                                let is_sel = picked.as_deref()
                                                    == Some(d.serial.as_str());
                                                if ui
                                                    .selectable_label(is_sel, d.label())
                                                    .clicked()
                                                {
                                                    picked = Some(d.serial.clone());
                                                }
                                            }
                                        });
                                    if ui.button("Refresh").clicked() {
                                        self.refresh_adb();
                                        self.refresh_ips();
                                    }
                                });
                                if picked != self.picked_serial {
                                    self.picked_serial = picked;
                                }
                                if let Some(err) = &self.adb_error {
                                    ui.label(
                                        egui::RichText::new(err).small().color(WARN),
                                    );
                                }
                            }

                            if let Some(dev) = self.selected_adb_device() {
                                if dev.is_ready() {
                                    ui.checkbox(
                                        &mut self.auto_open_on_device,
                                        "Auto-open viewer in phone/tablet browser",
                                    );
                                    let url_hint = match self.usb_mode {
                                        UsbMode::UltraLowLatency => format!(
                                            "USB live URL: http://127.0.0.1:{}",
                                            self.port
                                        ),
                                        UsbMode::Compatible => format!(
                                            "USB tunnel URL: http://127.0.0.1:{} (or .../stream.mp4)",
                                            self.port
                                        ),
                                    };
                                    ui.label(
                                        egui::RichText::new(url_hint).small().color(MUTED),
                                    );
                                } else {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Device is '{}' — unlock it, allow USB debugging, and click Refresh.",
                                            dev.state
                                        ))
                                        .small()
                                        .color(WARN),
                                    );
                                }
                            } else {
                                let hint_url = self
                                    .local_addrs
                                    .first()
                                    .map(|a| format!("http://{}:{}", a.ip, self.port))
                                    .unwrap_or_else(|| format!("http://<pc-ip>:{}", self.port));
                                ui.label(
                                    egui::RichText::new(format!(
                                        "USB Debugging: connect the cable, enable USB debugging and click Refresh.\nUSB Tethering: turn it on and open {hint_url} on your device."
                                    ))
                                    .small()
                                    .color(MUTED),
                                );
                            }
                        }
                    }

                    ui.add(egui::Slider::new(&mut self.port, 1..=65535).text("Port"));
                });
            });
            card(ui, "Quality & audio", |ui| {
                ui.add_enabled_ui(!live, |ui| {
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("fps")
                            .selected_text(format!("{} fps", self.fps))
                            .show_ui(ui, |ui| {
                                for f in FPS {
                                    ui.selectable_value(&mut self.fps, f, format!("{f} fps"));
                                }
                            });
                        egui::ComboBox::from_id_salt("height")
                            .selected_text(height_label(self.height))
                            .show_ui(ui, |ui| {
                                for h in HEIGHTS {
                                    ui.selectable_value(&mut self.height, h, height_label(h));
                                }
                            });
                    });
                    ui.add(
                        egui::Slider::new(&mut self.kbps, 500..=12000)
                            .suffix(" kbps")
                            .text("Bitrate"),
                    );
                    ui.add_space(2.0);
                    ui.checkbox(&mut self.audio, "Mirror system sound");
                    ui.checkbox(&mut self.mic, "Microphone (mixed with system sound)");
                    if self.mic {
                        let mut picked = self.mic_device.clone();
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("mic-device")
                                .width(300.0)
                                .selected_text(
                                    picked
                                        .clone()
                                        .unwrap_or_else(|| "Windows default microphone".into()),
                                )
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(
                                            picked.is_none(),
                                            "Windows default microphone",
                                        )
                                        .clicked()
                                    {
                                        picked = None;
                                    }
                                    for name in &self.mics {
                                        let selected = picked.as_deref() == Some(name.as_str());
                                        if ui.selectable_label(selected, name).clicked() {
                                            picked = Some(name.clone());
                                        }
                                    }
                                });
                            if ui.button("Refresh").clicked() {
                                self.mics = audio::input_names();
                                if let Some(sel) = &self.mic_device {
                                    if !self.mics.contains(sel) {
                                        self.mic_device = audio::preferred_input(&self.mics);
                                    }
                                }
                            }
                        });
                        if self.mic_device != picked {
                            self.mic_device = picked;
                        }
                    }
                    let pipe_label = if self.caps_rx.is_some() && self.hw_accel {
                        "Probing DXGI capture and GPU encoder...".to_string()
                    } else {
                        let cap = if self.hw_accel && self.source == Source::Desktop {
                            self.caps.capture
                        } else {
                            CaptureBackend::Gdigrab
                        };
                        let enc = if self.hw_accel {
                            self.caps.encoder
                        } else {
                            VideoEncoder::Libx264
                        };
                        format!("Pipeline: {} + {}", cap.label(), enc.label())
                    };
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.hw_accel, "Hardware acceleration (DXGI + GPU)");
                        ui.label(egui::RichText::new(pipe_label).small().color(MUTED));
                    });
                });

                // Levels stay live while mirroring: the audio thread reads them
                // through `Volumes`, so no restart is needed.
                if self.audio || self.mic {
                    ui.add_space(9.0);
                    ui.separator();
                    ui.add_space(7.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("LEVELS").size(10.5).strong().color(MUTED))
                            .on_hover_text(
                                "0% mutes, 100% is normal, 200% boosts. Adjustable while live.",
                            );
                        if self.audio {
                            let mut system = self.volumes.system();
                            if ui
                                .add(
                                    egui::Slider::new(&mut system, 0.0..=audio::MAX_GAIN)
                                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                        .text("System sound"),
                                )
                                .changed()
                            {
                                self.volumes.set_system(system);
                            }
                        }
                    });
                    if self.mic {
                        let mut mic = self.volumes.mic();
                        if ui
                            .add(
                                egui::Slider::new(&mut mic, 0.0..=audio::MAX_GAIN)
                                    .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                    .text("Microphone"),
                            )
                            .changed()
                        {
                            self.volumes.set_mic(mic);
                        }
                    }
                }
            });

        } else {
            card(ui, "Connection", |ui| {
                ui.add_enabled_ui(!live, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.low_latency, false, "Reliable (TCP)");
                        ui.selectable_value(&mut self.low_latency, true, "Low latency (UDP)");
                    });
                    if self.low_latency {
                        ui.label(
                            egui::RichText::new(
                                "UDP: press Connect first, then start sending to this PC's IP.",
                            )
                            .small()
                            .color(MUTED),
                        );
                    } else {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.host)
                                .hint_text("Sender IP (e.g. 192.168.1.5)")
                                .desired_width(f32::INFINITY),
                        );
                    }
                    ui.add(egui::Slider::new(&mut self.port, 1..=65535).text("Port"));
                });
            });
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui) {
        let live = self.streamer.is_some();
        ui.horizontal(|ui| {
            let (label, ready) = match self.mode {
                Mode::Send => ("Start Mirroring", self.ffmpeg.is_some()),
                Mode::Receive => ("Connect", self.ffplay.is_some()),
            };
            if ui
                .add_enabled(!live && ready, accent_button(label, 165.0))
                .clicked()
            {
                self.start();
            }
            if ui
                .add_enabled(live, danger_button("Stop", 82.0))
                .clicked()
            {
                self.stop();
            }
            if live && self.mode == Mode::Send && self.transport == Transport::UsbCable {
                if let (Some(adb), Some(t)) = (&self.adb, &self.tunnel) {
                    if ui.button("Open on Device").clicked() {
                        self.open_on_device(adb.clone(), t.serial().to_string(), self.port);
                    }
                    if ui.button("Copy URL").clicked() {
                        ui.ctx().copy_text(format!("http://127.0.0.1:{}", self.port));
                    }
                } else if let Some(addr) = self.local_addrs.first() {
                    if ui.button("Copy URL").clicked() {
                        ui.ctx()
                            .copy_text(format!("http://{}:{}", addr.ip, self.port));
                    }
                }
            }
        });

        if let Some(e) = &self.error {
            ui.add_space(7.0);
            error_banner(ui, e);
        }
    }

    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("Streamlet")
                        .size(27.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(
                    egui::RichText::new("Screen and sound, mirrored.")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (label, fg, bg) = match self.started {
                    Some(start) => {
                        let label = match (self.mode, self.transport) {
                            (Mode::Send, Transport::Network) if self.low_latency => {
                                format!("LIVE {}", hhmmss(start.elapsed()))
                            }
                            (Mode::Send, Transport::Network) => {
                                format!("WAITING {}", hhmmss(start.elapsed()))
                            }
                            (Mode::Send, Transport::UsbCable) => {
                                format!("USB LIVE {}", hhmmss(start.elapsed()))
                            }
                            (Mode::Receive, _) => {
                                format!("CONNECTED {}", hhmmss(start.elapsed()))
                            }
                        };
                        (label, DANGER, egui::Color32::from_rgb(54, 22, 27))
                    }
                    None => (
                        "IDLE".to_string(),
                        MUTED,
                        egui::Color32::from_rgb(31, 35, 42),
                    ),
                };
                status_pill(ui, &label, fg, bg);
            });
        });
    }

    fn log_view(&mut self, ui: &mut egui::Ui, height: f32) {
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("ACTIVITY").size(10.5).strong().color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Clear").clicked() {
                    clear = true;
                }
            });
        });
        if clear {
            self.log.lock().unwrap().clear();
        }
        let lines = {
            let log = self.log.lock().unwrap();
            log[log.len().saturating_sub(MAX_LOG_LINES)..].to_vec()
        };
        egui::Frame::new()
            .fill(WELL_BG)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(height);
                egui::ScrollArea::vertical()
                    .id_salt("log")
                    .max_height(height)
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if lines.is_empty() {
                            ui.label(
                                egui::RichText::new("ffmpeg / ffplay output appears here.")
                                    .small()
                                    .color(MUTED),
                            );
                        }
                        for line in &lines {
                            ui.label(
                                egui::RichText::new(line)
                                    .monospace()
                                    .size(12.0)
                                    .color(egui::Color32::from_rgb(190, 198, 210)),
                            );
                        }
                    });
            });
    }
}

fn audio_source(settings: &Settings) -> audio::Source {
    match (settings.audio, settings.mic) {
        (true, true) => audio::Source::Both(settings.mic_device.clone()),
        (false, true) => audio::Source::Mic(settings.mic_device.clone()),
        _ => audio::Source::System,
    }
}

fn height_label(h: u32) -> String {
    if h == 0 {
        "Native".into()
    } else {
        format!("{h}p")
    }
}

fn hhmmss(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

impl eframe::App for Studio {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(rx) = &self.caps_rx {
            match rx.try_recv() {
                Ok(c) => {
                    self.caps = c;
                    self.caps_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.caps_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        self.poll_process();
        if self.streamer.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        // Root Ui has no margin of its own, so give the whole app a gutter.
        egui::Frame::new()
            .fill(BG)
            .inner_margin(egui::Margin {
                left: 16,
                right: 16,
                top: 0,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.add_space(12.0);
                self.header(ui);
                ui.add_space(11.0);

                // Settings scroll only when the window is too short for them. The log
                // takes whatever space is left above the bottom edge.
                let controls_height = (ui.available_height() - 200.0).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("controls-scroll")
                    .max_height(controls_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.controls(ui);
                    });

                ui.add_space(9.0);
                self.actions(ui);
                ui.add_space(9.0);
                let log_height = (ui.available_height() - 48.0).max(80.0);
                self.log_view(ui, log_height);
            });
    }
}
