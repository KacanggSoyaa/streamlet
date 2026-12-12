use std::io::{BufRead, BufReader};
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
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
    format!("tcp://0.0.0.0:{port}?listen=1")
}

pub fn connect_addr(host: &str, port: u16) -> String {
    let host = host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    format!("tcp://{host}:{port}")
}

pub fn local_ip_hint() -> String {
    // No packets sent; connect() just picks the outbound interface.
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "your-lan-ip".into())
}

pub fn build_send_args(s: &Settings) -> Vec<String> {
    let fps = s.fps.max(1);
    let audio = s.audio;
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostdin"]
        .iter()
        .map(|v| v.to_string())
        .collect();

    // video input
    a.extend(["-f", "gdigrab", "-framerate"].into_iter().map(String::from));
    a.push(fps.to_string());
    a.push("-i".into());
    a.push(match s.source {
        Source::Desktop => "desktop".into(),
        Source::Window => format!("title={}", s.window_title),
    });

    // audio input: raw f32le stereo 48k piped from the WASAPI loopback thread
    if audio {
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
    let gop = fps; // 1s keyframe interval so a joining receiver can decode quickly
    for v in ["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-bf", "0", "-b:v"] {
        a.push(v.into());
    }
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

    // mux + transport (MPEG-TS over TCP listen; receiver connects)
    a.extend(
        ["-muxdelay", "0", "-muxpreload", "0", "-mpegts_flags", "resend_headers", "-f", "mpegts"]
            .into_iter()
            .map(String::from),
    );
    a.push(listen_addr(s.port));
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
}

impl Streamer {
    pub fn spawn(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(program, args, log, false)
    }

    /// Same, but keeps stdin open so the caller can feed PCM into `pipe:0`.
    pub fn spawn_with_stdin(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(program, args, log, true)
    }

    fn spawn_inner(
        program: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
        pipe_stdin: bool,
    ) -> std::io::Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(if pipe_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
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

        Ok(Self { child, stdin })
    }

    /// Hands the ffmpeg stdin to the audio thread. `None` if stdin isn't piped.
    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.stdin.take()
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
        assert_eq!(a.last().unwrap(), "tcp://0.0.0.0:5000?listen=1");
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
    fn receive_args() {
        let a = build_receive_args("192.168.1.5", 5000);
        assert!(a.contains(&"tcp://192.168.1.5:5000".to_string()));
        assert!(a.contains(&"-fflags".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-f" && w[1] == "mpegts"));
    }

    #[test]
    fn connect_addr_defaults() {
        assert_eq!(connect_addr("", 5000), "tcp://127.0.0.1:5000");
        assert_eq!(connect_addr(" 10.0.0.2 ", 6000), "tcp://10.0.0.2:6000");
    }
}
