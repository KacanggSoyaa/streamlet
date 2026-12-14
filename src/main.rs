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
            .with_inner_size([500.0, 740.0])
            .with_min_inner_size([440.0, 580.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Streamlet",
        options,
        Box::new(|_| Ok(Box::new(Studio::new()))),
    )
}

const FPS: [u32; 2] = [30, 60];
const HEIGHTS: [u32; 4] = [0, 1080, 720, 480];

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

        match &self.ffmpeg {
            Some(p) => {
                ui.label(egui::RichText::new(format!("ffmpeg: {}", p.display())).weak());
            }
            None => {
                ui.label(
                    egui::RichText::new(
                        "ffmpeg not found — put ffmpeg.exe next to this app, or add it to PATH",
                    )
                    .color(egui::Color32::from_rgb(230, 80, 60)),
                );
            }
        }
        if self.mode == Mode::Receive {
            match &self.ffplay {
                Some(p) => {
                    ui.label(egui::RichText::new(format!("ffplay: {}", p.display())).weak());
                }
                None => {
                    ui.label(
                        egui::RichText::new(
                            "ffplay not found — needed to view a mirror (ships with ffmpeg)",
                        )
                        .color(egui::Color32::from_rgb(230, 80, 60)),
                    );
                }
            }
        }

        ui.add_enabled_ui(!live, |ui| {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Mode").strong());
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.mode, Mode::Send, "Send (this screen)");
                ui.radio_value(&mut self.mode, Mode::Receive, "Receive (watch)");
            });

            if self.mode == Mode::Send {
                ui.add_space(8.0);
                ui.label(egui::RichText::new("Capture").strong());
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.source, Source::Desktop, "Whole screen");
                    ui.radio_value(&mut self.source, Source::Window, "A window");
                });
                if self.source == Source::Window {
                    let titles = self.titles.clone();
                    let mut picked = self.picked.clone();
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("window-picker")
                            .width(300.0)
                            .selected_text(picked.clone().unwrap_or_else(|| "Choose a window".into()))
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

                ui.add_space(8.0);
                ui.label(egui::RichText::new("Quality").strong());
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
                                    .selectable_label(picked.is_none(), "Windows default microphone")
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
                ui.checkbox(&mut self.hw_accel, "Hardware acceleration (DXGI + GPU)");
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
                ui.label(egui::RichText::new(pipe_label).small().weak());

                ui.add_space(8.0);
                ui.label(egui::RichText::new("Connection").strong());
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.transport,
                        Transport::Network,
                        "Wi-Fi / LAN / Cable PC",
                    );
                    let usb_clicked = ui
                        .radio_value(
                            &mut self.transport,
                            Transport::UsbCable,
                            "USB Cable (Android)",
                        )
                        .clicked();
                    if usb_clicked && !self.adb_probed {
                        self.refresh_adb();
                    }
                });

                match self.transport {
                    Transport::Network => {
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.low_latency, false, "Reliable (TCP)");
                            ui.radio_value(&mut self.low_latency, true, "Low latency (UDP)");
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
                                .weak(),
                            );
                        } else {
                            ui.horizontal(|ui| {
                                let primary = self
                                    .local_addrs
                                    .first()
                                    .map(|a| a.ip.as_str())
                                    .unwrap_or("your-lan-ip");
                                ui.label(
                                    egui::RichText::new(format!(
                                        "On the other PC choose Receive and enter: {primary}"
                                    ))
                                    .weak(),
                                );
                                if ui.small_button("Copy").clicked() {
                                    ui.ctx().copy_text(primary.to_string());
                                }
                                if ui.small_button("Refresh IPs").clicked() {
                                    self.refresh_ips();
                                }
                            });
                            if self.local_addrs.len() > 1 {
                                let list = self
                                    .local_addrs
                                    .iter()
                                    .map(LocalAddr::display_label)
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                ui.label(
                                    egui::RichText::new(format!("All IPs: {list}")).small().weak(),
                                );
                            }
                        }
                    }
                    Transport::UsbCable => {
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.usb_mode,
                                UsbMode::UltraLowLatency,
                                "Ultra-Low Latency (ADB Browser)",
                            );
                            ui.radio_value(
                                &mut self.usb_mode,
                                UsbMode::Compatible,
                                "Compatible (VLC / Tethering)",
                            );
                        });
                        match &self.adb {
                            Some(p) => {
                                ui.label(
                                    egui::RichText::new(format!("adb: {}", p.display())).weak(),
                                );
                            }
                            None => {
                                ui.label(
                                    egui::RichText::new(
                                        "adb.exe not found (optional: needed for USB debugging tunnel; USB Tethering works without adb).",
                                    )
                                    .weak(),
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
                                            let is_sel =
                                                picked.as_deref() == Some(d.serial.as_str());
                                            if ui.selectable_label(is_sel, d.label()).clicked() {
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
                                    egui::RichText::new(err)
                                        .small()
                                        .color(egui::Color32::from_rgb(230, 160, 60)),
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
                                        "USB live URL: http://127.0.0.1:{} (WebCodecs + raw PCM)",
                                        self.port
                                    ),
                                    UsbMode::Compatible => format!(
                                        "USB tunnel URL: http://127.0.0.1:{} (or .../stream.mp4 in VLC/mpv)",
                                        self.port
                                    ),
                                };
                                ui.label(egui::RichText::new(url_hint).weak());
                            } else {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Device is '{}' — unlock it, allow USB debugging, and click Refresh.",
                                        dev.state
                                    ))
                                    .color(egui::Color32::from_rgb(230, 160, 60)),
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
                                    "USB Debugging: connect cable, enable USB debugging & click Refresh.\nUSB Tethering: turn on USB tethering and open {hint_url} on your device."
                                ))
                                .small()
                                .weak(),
                            );
                        }
                    }
                }
            } else {
                ui.add_space(8.0);
                ui.label(egui::RichText::new("Connection (LAN / Cable)").strong());
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.low_latency, false, "Reliable (TCP)");
                    ui.radio_value(&mut self.low_latency, true, "Low latency (UDP)");
                });
                if self.low_latency {
                    ui.label(
                        egui::RichText::new(
                            "UDP: press Connect first, then start sending to this PC's IP. No IP needed here.",
                        )
                        .weak(),
                    );
                } else {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.host)
                            .hint_text("Sender IP (e.g. 192.168.1.5)")
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            ui.add(egui::Slider::new(&mut self.port, 1..=65535).text("Port"));
        });

        // Levels are intentionally outside the disabled-while-live block: the
        // audio thread reads them through `Volumes`, so they take effect mid-stream.
        if self.mode == Mode::Send && (self.audio || self.mic) {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Audio levels").strong());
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
            ui.label(
                egui::RichText::new(
                    "0% mutes; up to 200% boosts. Can be adjusted while mirroring.",
                )
                .small()
                .weak(),
            );
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let (label, color) = match self.mode {
                Mode::Send => ("Start Mirroring", egui::Color32::from_rgb(31, 140, 80)),
                Mode::Receive => ("Connect", egui::Color32::from_rgb(31, 140, 80)),
            };
            let go = egui::Button::new(egui::RichText::new(label).strong()).fill(color);
            let ready = match self.mode {
                Mode::Send => self.ffmpeg.is_some(),
                Mode::Receive => self.ffplay.is_some(),
            };
            if ui.add_enabled(!live && ready, go).clicked() {
                self.start();
            }
            let stop = egui::Button::new(egui::RichText::new("Stop").strong())
                .fill(egui::Color32::from_rgb(185, 45, 55));
            if ui.add_enabled(live, stop).clicked() {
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
            if ui.button("Clear log").clicked() {
                self.log.lock().unwrap().clear();
            }
        });

        if let Some(e) = &self.error {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(e).color(egui::Color32::from_rgb(235, 90, 70)));
        }
    }

    fn log_view(&mut self, ui: &mut egui::Ui) {
        let lines = {
            let log = self.log.lock().unwrap();
            log[log.len().saturating_sub(MAX_LOG_LINES)..].to_vec()
        };
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if lines.is_empty() {
                    ui.label(egui::RichText::new("ffmpeg/ffplay output appears here.").weak());
                }
                for line in &lines {
                    ui.monospace(line);
                }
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

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.heading("Streamlet");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match self.started {
                    Some(start) => {
                        let label = match (self.mode, self.transport) {
                            (Mode::Send, Transport::Network) if self.low_latency => "MIRRORING (UDP)",
                            (Mode::Send, Transport::Network) => "MIRRORING (waiting for receiver)",
                            (Mode::Send, Transport::UsbCable) => "MIRRORING (USB / HTTP)",
                            (Mode::Receive, _) => "CONNECTED",
                        };
                        ui.label(
                            egui::RichText::new(format!("{label} {}", hhmmss(start.elapsed())))
                                .color(egui::Color32::from_rgb(255, 60, 80))
                                .strong(),
                        )
                    }
                    None => ui.label(egui::RichText::new("idle").weak()),
                };
            });
        });

        ui.add_space(6.0);
        self.controls(ui);
        ui.add_space(10.0);
        ui.separator();
        self.log_view(ui);
    }
}
