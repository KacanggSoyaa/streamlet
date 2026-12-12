#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod stream;
mod windows_list;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use stream::{build_receive_args, build_send_args, local_ip_hint, Mode, Settings, Source, Streamer, MAX_LOG_LINES};

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 680.0])
            .with_min_inner_size([420.0, 540.0]),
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
    mode: Mode,
    source: Source,
    titles: Vec<String>,
    picked: Option<String>,
    fps: u32,
    height: u32,
    kbps: u32,
    port: u16,
    host: String,
    audio: bool,
    streamer: Option<Streamer>,
    started: Option<Instant>,
    log: Arc<Mutex<Vec<String>>>,
    error: Option<String>,
}

impl Studio {
    fn new() -> Self {
        Self {
            ffmpeg: find_program("ffmpeg"),
            ffplay: find_program("ffplay"),
            mode: Mode::Send,
            source: Source::Desktop,
            titles: windows_list::window_titles(),
            picked: None,
            fps: 30,
            height: 720,
            kbps: 4000,
            port: 5000,
            host: String::new(),
            audio: true,
            streamer: None,
            started: None,
            log: Arc::new(Mutex::new(Vec::new())),
            error: None,
        }
    }

    fn start(&mut self) {
        self.error = None;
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
        };
        if settings.port == 0 {
            self.error = Some("Port must be between 1 and 65535.".into());
            return;
        }
        let (program, args, label) = match settings.mode {
            Mode::Send => {
                if settings.source == Source::Window && settings.window_title.is_empty() {
                    self.error = Some("Pick the window you want to capture.".into());
                    return;
                }
                let Some(ffmpeg) = self.ffmpeg.clone() else {
                    self.error = Some("ffmpeg not found. Put ffmpeg.exe next to this app or on PATH.".into());
                    return;
                };
                (ffmpeg, build_send_args(&settings), "ffmpeg")
            }
            Mode::Receive => {
                if settings.host.is_empty() {
                    self.error = Some("Enter the sender's IP address.".into());
                    return;
                }
                let Some(ffplay) = self.ffplay.clone() else {
                    self.error = Some("ffplay not found (it ships with ffmpeg). Put ffplay.exe next to this app or on PATH.".into());
                    return;
                };
                (ffplay, build_receive_args(&settings.host, settings.port), "ffplay")
            }
        };

        // Open the system-audio device before ffmpeg, so a failure is reported
        // instead of ffmpeg hanging on an empty pipe.
        let mut audio_out = None;
        if settings.mode == Mode::Send && settings.audio {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (stdin_tx, stdin_rx) = std::sync::mpsc::channel();
            let log = self.log.clone();
            std::thread::spawn(move || audio::run(ready_tx, stdin_rx, log));
            match ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => audio_out = Some(stdin_tx),
                Ok(Err(e)) => {
                    self.error = Some(format!("System sound unavailable: {e}"));
                    return;
                }
                Err(_) => {
                    self.error = Some("System sound: timed out opening the playback device.".into());
                    return;
                }
            }
        }

        {
            let mut log = self.log.lock().unwrap();
            log.push(format!("> {} {}", program.display(), args.join(" ")));
        }
        let spawned = if audio_out.is_some() {
            Streamer::spawn_with_stdin(&program, &args, self.log.clone())
        } else {
            Streamer::spawn(&program, &args, self.log.clone())
        };
        match spawned {
            Ok(mut s) => {
                if let (Some(tx), Some(stdin)) = (audio_out, s.take_stdin()) {
                    let _ = tx.send(stdin);
                }
                self.streamer = Some(s);
                self.started = Some(Instant::now());
            }
            Err(e) => self.error = Some(format!("Could not start {label}: {e}")),
        }
    }

    fn poll_process(&mut self) {
        let Some(status) = self.streamer.as_mut().and_then(Streamer::poll) else {
            return;
        };
        self.streamer = None;
        self.started = None;
        let msg = match self.mode {
            Mode::Send => format!(
                "ffmpeg stopped ({status}) — see the log. Common causes: receiver disconnected, system-audio capture failed (try turning off 'Mirror system sound'), or the captured window closed."
            ),
            Mode::Receive => format!(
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
            }

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Connection (same Wi-Fi)").strong());
            if self.mode == Mode::Send {
                ui.label(
                    egui::RichText::new(format!(
                        "On the other PC choose Receive and enter this IP: {}",
                        local_ip_hint()
                    ))
                    .weak(),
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
                self.streamer = None;
                self.started = None;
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
                        let label = match self.mode {
                            Mode::Send => "MIRRORING (waiting for receiver)",
                            Mode::Receive => "CONNECTED",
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
