use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

pub const MAX_LOG_LINES: usize = 400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Desktop,
    Window,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Send,
    Receive,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Network,
    UsbCable,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub mode: Mode,
    pub source: Source,
    pub window_title: String,
    pub fps: u32,
    /// 0 = keep the source height.
    pub height: u32,
    pub kbps: u32,
    pub port: u16,
    pub host: String,
    pub audio: bool,
}

/// x264 defaults to 1.5x the logical cores and happily eats every one of them,
/// which is what makes the rest of the desktop stutter while you are live.
fn thread_cap() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    (cores / 2).max(2)
}

pub fn listen_addr(port: u16) -> String {
    format!("tcp://0.0.0.0:{port}?listen=1&tcp_nodelay=1")
}

pub fn connect_addr(host: &str, port: u16) -> String {
    let host = host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    format!("tcp://{host}:{port}?tcp_nodelay=1")
}

fn push_common_send_args(
    s: &Settings,
    gop: u32,
    profile: Option<&str>,
    a: &mut Vec<String>,
) {
    let fps = s.fps.max(1);
    a.extend(
        ["-hide_banner", "-loglevel", "warning", "-nostdin"]
            .into_iter()
            .map(String::from),
    );

    // video input
    a.extend(["-f", "gdigrab", "-framerate"].into_iter().map(String::from));
    a.push(fps.to_string());
    a.push("-i".into());
    a.push(match s.source {
        Source::Desktop => "desktop".into(),
        Source::Window => format!("title={}", s.window_title),
    });

    // audio input: raw f32le stereo 48k piped from the WASAPI loopback thread
    if s.audio {
        a.extend(crate::audio::FFMPEG_INPUT.iter().map(|v| v.to_string()));
        a.push("pipe:0".into());
    }

    // video encode
    a.push("-vf".into());
    a.push(if s.height == 0 {
        "format=yuv420p".to_string()
    } else {
        format!("scale=-2:'min(ih,{})',format=yuv420p", s.height)
    });
    let kbps = s.kbps.max(100);
    for v in ["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency"] {
        a.push(v.into());
    }
    if let Some(p) = profile {
        a.push("-profile:v".into());
        a.push(p.into());
    }
    a.extend(["-bf", "0", "-b:v"].into_iter().map(String::from));
    a.push(format!("{kbps}k"));
    a.push("-maxrate".into());
    a.push(format!("{kbps}k"));
    a.push("-bufsize".into());
    a.push(format!("{}k", kbps * 2));
    a.push("-g".into());
    a.push(gop.to_string());
    a.push("-keyint_min".into());
    a.push(gop.to_string());
    a.push("-threads".into());
    a.push(thread_cap().to_string());

    // audio encode
    if s.audio {
        a.extend(["-c:a", "aac", "-b:a", "128k", "-ar", "48000"].into_iter().map(String::from));
    } else {
        a.push("-an".into());
    }
}

pub fn build_send_args(s: &Settings) -> Vec<String> {
    let fps = s.fps.max(1);
    let mut a = Vec::new();
    push_common_send_args(s, fps, None, &mut a);

    // mux + transport (MPEG-TS over TCP listen; receiver connects)
    a.extend(
        [
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-max_interleave_delta",
            "0",
            "-mpegts_flags",
            "resend_headers",
            "-f",
            "mpegts",
        ]
        .into_iter()
        .map(String::from),
    );
    a.push(listen_addr(s.port));
    a
}

/// Builds ffmpeg args for USB/mobile mirroring: fragmented MP4 written to `pipe:1`
/// with 0.5s keyframe-aligned fragments for low-latency browser MSE and VLC/mpv.
pub fn build_usb_send_args(s: &Settings) -> Vec<String> {
    let gop = (s.fps.max(1) / 2).max(1);
    let mut a = Vec::new();
    push_common_send_args(s, gop, Some("main"), &mut a);
    a.extend(
        [
            "-f",
            "mp4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-flush_packets",
            "1",
            "pipe:1",
        ]
        .into_iter()
        .map(String::from),
    );
    a
}

pub fn build_receive_args(host: &str, port: u16) -> Vec<String> {
    [
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-framedrop",
        "-analyzeduration",
        "500000",
        "-probesize",
        "500000",
        "-f",
        "mpegts",
        "-i",
        &connect_addr(host, port),
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub struct Streamer {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<ChildStdout>,
}

impl Streamer {
    pub fn spawn(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(program, args, log, false, false)
    }

    /// Same, but keeps stdin open so the caller can feed PCM into `pipe:0`.
    pub fn spawn_with_stdin(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(program, args, log, true, false)
    }

    /// Spawns ffmpeg with stdout piped (`pipe:1`) and optional stdin piped (`pipe:0`).
    pub fn spawn_piped_stdout(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
        pipe_stdin: bool,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(program, args, log, pipe_stdin, true)
    }

    fn spawn_inner(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
        pipe_stdin: bool,
        pipe_stdout: bool,
    ) -> std::io::Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(if pipe_stdout {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take().expect("stderr is piped");
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                // x264 emits ~2 VBV-underflow warnings per frame and they are harmless; at 30 fps they would push the real errors out of the 400-line log.
                if line.contains("VBV underflow") {
                    continue;
                }
                let mut lines = log.lock().unwrap();
                if lines.len() >= MAX_LOG_LINES {
                    lines.remove(0);
                }
                lines.push(line);
            }
        });

        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    /// Hands the ffmpeg stdin to the audio thread. `None` if stdin isn't piped.
    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.stdin.take()
    }

    /// Hands ffmpeg's stdout (`pipe:1`) to the USB HTTP relay.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// Returns the exit status once the process is gone.
    pub fn poll(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}

impl Drop for Streamer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            mode: Mode::Send,
            source: Source::Desktop,
            window_title: String::new(),
            fps: 30,
            height: 720,
            kbps: 4000,
            port: 5000,
            host: String::new(),
            audio: true,
        }
    }

    #[test]
    fn desktop_send_args() {
        let a = build_send_args(&settings());
        assert!(a.contains(&"desktop".to_string()));
        assert!(a.contains(&"scale=-2:'min(ih,720)',format=yuv420p".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-b:v" && w[1] == "4000k"));
        assert!(a.windows(2).any(|w| w[0] == "-maxrate" && w[1] == "4000k"));
        assert!(a.windows(2).any(|w| w[0] == "-g" && w[1] == "30"));
        assert!(a.windows(2).any(|w| w[0] == "-bf" && w[1] == "0"));
        assert!(a.windows(2).any(|w| w[0] == "-threads" && w[1] == thread_cap().to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-f" && w[1] == "f32le"));
        assert!(a.contains(&"pipe:0".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-c:a" && w[1] == "aac"));
        assert_eq!(a.last().unwrap(), "tcp://0.0.0.0:5000?listen=1&tcp_nodelay=1");
        assert!(thread_cap() >= 2);
    }

    #[test]
    fn window_native_no_audio() {
        let mut s = settings();
        s.source = Source::Window;
        s.window_title = "Notepad".into();
        s.height = 0;
        s.audio = false;
        let a = build_send_args(&s);
        assert!(a.contains(&"title=Notepad".to_string()));
        assert!(a.contains(&"format=yuv420p".to_string()));
        assert!(!a.iter().any(|v| v.starts_with("scale=")));
        assert!(a.contains(&"-an".to_string()));
        assert!(!a.contains(&"f32le".to_string()));
        assert!(!a.contains(&"pipe:0".to_string()));
    }

    #[test]
    fn usb_send_args_outputs_fmp4_to_stdout() {
        let mut s = settings();
        s.fps = 60;
        let a = build_usb_send_args(&s);
        assert!(a.windows(2).any(|w| w[0] == "-g" && w[1] == "30"));
        assert!(a.windows(2).any(|w| w[0] == "-profile:v" && w[1] == "main"));
        assert!(a.windows(2).any(|w| w[0] == "-f" && w[1] == "mp4"));
        assert!(a
            .windows(2)
            .any(|w| w[0] == "-movflags" && w[1] == "frag_keyframe+empty_moov+default_base_moof"));
        assert_eq!(a.last().unwrap(), "pipe:1");
    }

    #[test]
    fn receive_args() {
        let a = build_receive_args("192.168.1.5", 5000);
        assert!(a.contains(&"tcp://192.168.1.5:5000?tcp_nodelay=1".to_string()));
        assert!(a.contains(&"-fflags".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-f" && w[1] == "mpegts"));
    }

    #[test]
    fn connect_addr_defaults() {
        assert_eq!(connect_addr("", 5000), "tcp://127.0.0.1:5000?tcp_nodelay=1");
        assert_eq!(connect_addr(" 10.0.0.2 ", 6000), "tcp://10.0.0.2:6000?tcp_nodelay=1");
    }

    /// Full app path: WASAPI loopback -> stdin -> ffmpeg -> MPEG-TS over TCP -> decode.
    /// Plays a 1 kHz tone through ffplay so the loopback has real audio to capture.
    /// Manual only (needs ffmpeg/ffplay, a playback device and ~10 s).
    #[test]
    #[ignore = "opens audio device + TCP port; run with: cargo test tcp_sender -- --ignored --nocapture"]
    fn tcp_sender_streams_system_audio() {
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let Some(ffmpeg) = crate::find_program("ffmpeg") else {
            println!("skipped: ffmpeg not found");
            return;
        };
        let Some(ffplay) = crate::find_program("ffplay") else {
            println!("skipped: ffplay not found");
            return;
        };
        let dir = std::env::temp_dir().join("streamlet-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let beep = dir.join("beep.wav");
        let out = dir.join("mirror.ts");
        let _ = std::fs::remove_file(&out);

        let made = Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "sine=frequency=1000:duration=8",
                "-c:a", "pcm_s16le",
            ])
            .arg(&beep)
            .status()
            .expect("generate tone");
        assert!(made.success());

        let mut s = settings();
        s.port = 5599;
        s.height = 480;
        s.kbps = 1500;
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sender = Streamer::spawn_with_stdin(&ffmpeg, &build_send_args(&s), log.clone())
            .expect("spawn sender");

        let (ready_tx, ready_rx) = mpsc::channel();
        let (stdin_tx, stdin_rx) = mpsc::channel();
        std::thread::spawn(move || crate::audio::run(ready_tx, stdin_rx, Arc::new(Mutex::new(Vec::new()))));
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("audio thread report")
            .expect("audio device");
        stdin_tx
            .send(sender.take_stdin().expect("piped stdin"))
            .expect("hand stdin to audio thread");

        // Play the tone; it goes out of the speakers and back in through loopback.
        let mut player = Command::new(&ffplay)
            .args(["-nodisp", "-autoexit", "-loglevel", "error"])
            .arg(&beep)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start tone");
        std::thread::sleep(Duration::from_millis(1500));

        let recv = Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "mpegts", "-i", "tcp://127.0.0.1:5599",
                "-t", "5", "-c", "copy",
            ])
            .arg(&out)
            .status()
            .expect("run receiver");
        let _ = player.kill();
        if !recv.success() {
            let lines = log.lock().unwrap().join("\n");
            panic!("receiver failed; sender log:\n{lines}");
        }
        drop(sender);

        let probe = Command::new(&ffmpeg)
            .args(["-hide_banner", "-nostdin", "-i"])
            .arg(&out)
            .args(["-vn", "-af", "volumedetect", "-f", "null", "-"])
            .output()
            .expect("probe recording");
        let text = String::from_utf8_lossy(&probe.stderr);
        let max_line = text
            .lines()
            .find(|l| l.contains("max_volume"))
            .unwrap_or_else(|| panic!("no audio stream in the mirror:\n{text}"));
        let db: f64 = max_line
            .split("max_volume:")
            .nth(1)
            .unwrap()
            .trim()
            .trim_end_matches(" dB")
            .parse()
            .expect("parse max_volume");
        println!("captured audio peak: {db} dB\n{max_line}");
        assert!(db > -50.0, "system audio is silent over the wire: {max_line}");
    }

    /// Plays the mirror recorded by the test above with the app's receiver flags,
    /// then checks the default output really made sound (captured back via loopback).
    /// Manual only, and needs the file from `tcp_sender_streams_system_audio`.
    #[test]
    #[ignore = "plays audio; run after tcp_sender_streams_system_audio"]
    fn ffplay_receiver_is_audible() {
        use std::process::{Command, Stdio};
        use std::time::Duration;

        let file = std::env::temp_dir().join("streamlet-e2e").join("mirror.ts");
        if !file.is_file() {
            println!("skipped: run tcp_sender_streams_system_audio first");
            return;
        }
        let Some(ffplay) = crate::find_program("ffplay") else {
            println!("skipped: ffplay not found");
            return;
        };
        let mut player = Command::new(&ffplay)
            .args([
                "-fflags", "nobuffer",
                "-flags", "low_delay",
                "-framedrop",
                "-analyzeduration", "500000",
                "-probesize", "500000",
                "-f", "mpegts",
                "-i",
            ])
            .arg(&file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start ffplay");
        std::thread::sleep(Duration::from_millis(800));

        let data = crate::audio::capture_for(Duration::from_secs(3)).expect("loopback");
        let _ = player.kill();

        let peak = data
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]).abs())
            .fold(0f32, f32::max);
        println!("ffplay output peak: {peak}");
        assert!(peak > 0.005, "ffplay played no audible audio");
    }

    /// Exact user setup: sender ffmpeg listens on TCP, receiver ffplay connects live.
    /// Checks that the receiver actually makes sound (captured back via loopback).
    #[test]
    #[ignore = "opens audio + TCP; run with: cargo test tcp_receiver_is_audible -- --ignored --nocapture"]
    fn tcp_receiver_is_audible() {
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let Some(ffmpeg) = crate::find_program("ffmpeg") else {
            println!("skipped: ffmpeg not found");
            return;
        };
        let Some(ffplay) = crate::find_program("ffplay") else {
            println!("skipped: ffplay not found");
            return;
        };
        let dir = std::env::temp_dir().join("streamlet-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let beep = dir.join("beep.wav");
        if !beep.is_file() {
            let _ = Command::new(&ffmpeg)
                .args([
                    "-hide_banner", "-loglevel", "error", "-y",
                    "-f", "lavfi", "-i", "sine=frequency=1000:duration=8",
                    "-c:a", "pcm_s16le",
                ])
                .arg(&beep)
                .status();
        }

        let mut s = settings();
        s.port = 5601;
        s.height = 480;
        s.kbps = 1500;
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sender = Streamer::spawn_with_stdin(&ffmpeg, &build_send_args(&s), log.clone())
            .expect("spawn sender");
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stdin_tx, stdin_rx) = mpsc::channel();
        std::thread::spawn(move || crate::audio::run(ready_tx, stdin_rx, Arc::new(Mutex::new(Vec::new()))));
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("audio thread report")
            .expect("audio device");
        stdin_tx
            .send(sender.take_stdin().expect("piped stdin"))
            .expect("hand stdin to audio thread");

        // Silence first: this used to kill the capture thread ("handle wait timed out").
        std::thread::sleep(Duration::from_secs(3));
        // Something must reach the default output for the sender to capture.
        let mut tone = Command::new(&ffplay)
            .args(["-nodisp", "-autoexit", "-loglevel", "error"])
            .arg(&beep)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start tone");
        std::thread::sleep(Duration::from_millis(1200));

        // Receiver connects exactly like the app does.
        let mut receiver = Command::new(&ffplay)
            .args(build_receive_args("127.0.0.1", 5601))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start receiver");
        std::thread::sleep(Duration::from_millis(1500));

        let data = crate::audio::capture_for(Duration::from_secs(3)).expect("loopback");
        let _ = tone.kill();
        let _ = receiver.kill();
        drop(sender);

        let peak = data
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]).abs())
            .fold(0f32, f32::max);
        println!("receiver output peak over TCP: {peak}");
        if peak <= 0.005 {
            let lines = log.lock().unwrap().join("\n");
            panic!("receiver was silent; sender log:\n{lines}");
        }
    }

    /// Full USB relay path: WASAPI loopback + gdigrab -> fMP4 pipe -> RelayServer -> HTTP /stream.mp4.
    /// Manual only (needs ffmpeg/ffplay + playback device).
    #[test]
    #[ignore = "opens audio device + loopback HTTP; run with: cargo test usb_relay_streams_system_audio -- --ignored --nocapture"]
    fn usb_relay_streams_system_audio() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let Some(ffmpeg) = crate::find_program("ffmpeg") else {
            println!("skipped: ffmpeg not found");
            return;
        };
        let Some(ffplay) = crate::find_program("ffplay") else {
            println!("skipped: ffplay not found");
            return;
        };
        let dir = std::env::temp_dir().join("streamlet-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let beep = dir.join("beep.wav");
        let out = dir.join("usb_mirror.mp4");
        let _ = std::fs::remove_file(&out);

        let made = Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "sine=frequency=1000:duration=8",
                "-c:a", "pcm_s16le",
            ])
            .arg(&beep)
            .status()
            .expect("generate tone");
        assert!(made.success());

        let (listener, mut relay) = crate::relay::RelayServer::bind_addr("127.0.0.1", 0, true)
            .expect("bind relay");
        let port = listener.local_addr().unwrap().port();

        let mut s = settings();
        s.height = 480;
        s.kbps = 1500;
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut sender = Streamer::spawn_piped_stdout(
            &ffmpeg,
            &build_usb_send_args(&s),
            log.clone(),
            true,
        )
        .expect("spawn usb sender");

        let (ready_tx, ready_rx) = mpsc::channel();
        let (stdin_tx, stdin_rx) = mpsc::channel();
        std::thread::spawn(move || crate::audio::run(ready_tx, stdin_rx, Arc::new(Mutex::new(Vec::new()))));
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("audio thread report")
            .expect("audio device");
        stdin_tx
            .send(sender.take_stdin().expect("piped stdin"))
            .expect("hand stdin to audio thread");
        relay.start(listener, sender.take_stdout().expect("piped stdout"), log.clone());

        let mut player = Command::new(&ffplay)
            .args(["-nodisp", "-autoexit", "-loglevel", "error"])
            .arg(&beep)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start tone");
        std::thread::sleep(Duration::from_millis(1800));

        // Check /status.json codec string first
        let mut status_sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        status_sock
            .write_all(b"GET /status.json HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut status_resp = String::new();
        status_sock.read_to_string(&mut status_resp).unwrap();
        println!("status.json:\n{status_resp}");
        assert!(status_resp.contains("mp4a.40.2"), "missing mp4a in status.json: {status_resp}");

        let recv = Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-i", &format!("http://127.0.0.1:{port}/stream.mp4"),
                "-t", "3", "-c", "copy",
            ])
            .arg(&out)
            .status()
            .expect("run http receiver");
        let _ = player.kill();
        drop(sender);
        drop(relay);
        assert!(recv.success(), "http receiver failed; log:\n{}", log.lock().unwrap().join("\n"));

        let probe = Command::new(&ffmpeg)
            .args(["-hide_banner", "-nostdin", "-i"])
            .arg(&out)
            .args(["-vn", "-af", "volumedetect", "-f", "null", "-"])
            .output()
            .expect("probe recording");
        let text = String::from_utf8_lossy(&probe.stderr);
        println!("probe output:\n{text}");
        let max_line = text
            .lines()
            .find(|l| l.contains("max_volume"))
            .unwrap_or_else(|| panic!("no audio stream in usb mirror:\n{text}"));
        let db: f64 = max_line
            .split("max_volume:")
            .nth(1)
            .unwrap()
            .trim()
            .trim_end_matches(" dB")
            .parse()
            .expect("parse max_volume");
        println!("captured USB HTTP audio peak: {db} dB");
        assert!(db > -50.0, "USB HTTP audio is silent: {max_line}");
    }
}
