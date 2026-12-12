#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod stream;
mod windows_list;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use stream::{build_args, Settings, Source, Streamer, MAX_LOG_LINES};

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

fn find_ffmpeg() -> Option<PathBuf> {
    let mut next_to_exe = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            next_to_exe.push(dir.join("ffmpeg.exe"));
        }
    }
    next_to_exe.push(PathBuf::from("ffmpeg.exe"));
    if let Some(found) = next_to_exe.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let on_path = std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    on_path.then(|| PathBuf::from("ffmpeg"))
}

struct Studio {
    ffmpeg: Option<PathBuf>,
    source: Source,
    titles: Vec<String>,
    picked: Option<String>,
    fps: u32,
    height: u32,
    kbps: u32,
    url: String,
    key: String,
    streamer: Option<Streamer>,
    started: Option<Instant>,
    log: Arc<Mutex<Vec<String>>>,
    error: Option<String>,
}

impl Studio {
    fn new() -> Self {
        Self {
            ffmpeg: find_ffmpeg(),
            source: Source::Desktop,
            titles: windows_list::window_titles(),
            picked: None,
            fps: 30,
            height: 720,
            kbps: 4000,
            url: String::new(),
            key: String::new(),
            streamer: None,
            started: None,
            log: Arc::new(Mutex::new(Vec::new())),
            error: None,
        }
    }

    fn start(&mut self) {
        self.error = None;
        let settings = Settings {
            source: self.source,
            window_title: self.picked.clone().unwrap_or_default(),
            fps: self.fps,
            height: self.height,
            kbps: self.kbps,
            url: self.url.trim().to_string(),
            key: self.key.trim().to_string(),
        };
        if settings.url.is_empty() || settings.key.is_empty() {
            self.error = Some("Both the RTMP server URL and the stream key are required.".into());
            return;
        }
        if settings.source == Source::Window && settings.window_title.is_empty() {
            self.error = Some("Pick the window you want to capture.".into());
            return;
        }
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            self.error = Some("ffmpeg not found. See the note at the top.".into());
            return;
        };
        match Streamer::spawn(&ffmpeg, &build_args(&settings), self.log.clone()) {
            Ok(s) => {
                self.streamer = Some(s);
                self.started = Some(Instant::now());
            }
            Err(e) => self.error = Some(format!("Could not start ffmpeg: {e}")),
        }
    }

    fn poll_ffmpeg(&mut self) {
        let Some(status) = self.streamer.as_mut().and_then(Streamer::poll) else {
            return;
        };
        self.streamer = None;
        self.started = None;
        self.error = Some(format!(
            "ffmpeg stopped ({status}) — usually a wrong URL/key, or the captured window closed. See the log."
        ));
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let live = self.streamer.is_some();

        match &self.ffmpeg {
            Some(p) => {
                ui.label(egui::RichText::new(format!("engine: {}", p.display())).weak());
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

        ui.add_enabled_ui(!live, |ui| {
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

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Stream").strong());
            ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .hint_text("rtmp:// server URL")
                    .desired_width(f32::INFINITY),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.key)
                    .hint_text("stream key")
                    .password(true)
                    .desired_width(f32::INFINITY),
            );
        });

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let go = egui::Button::new(egui::RichText::new("Go Live").strong())
                .fill(egui::Color32::from_rgb(31, 140, 80));
            if ui
                .add_enabled(!live && self.ffmpeg.is_some(), go)
                .clicked()
            {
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
                    ui.label(egui::RichText::new("ffmpeg output appears here.").weak());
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
        self.poll_ffmpeg();
        if self.streamer.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.heading("Streamlet");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match self.started {
                    Some(start) => ui.label(
                        egui::RichText::new(format!("LIVE {}", hhmmss(start.elapsed())))
                            .color(egui::Color32::from_rgb(255, 60, 80))
                            .strong(),
                    ),
                    None => ui.label(egui::RichText::new("offline").weak()),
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
