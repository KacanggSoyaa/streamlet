//! ffmpeg command building + the child process that pushes it.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

pub const MAX_LOG_LINES: usize = 400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Desktop,
    Window,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub source: Source,
    pub window_title: String,
    pub fps: u32,
    /// 0 = keep the source height.
    pub height: u32,
    pub kbps: u32,
    pub url: String,
    pub key: String,
}

pub fn target_url(url: &str, key: &str) -> String {
    format!(
        "{}/{}",
        url.trim().trim_end_matches('/'),
        key.trim().trim_start_matches('/')
    )
}

/// x264 defaults to 1.5x the logical cores and happily eats every one of them,
/// which is what makes the rest of the desktop stutter while you are live.
fn thread_cap() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    (cores / 2).max(2)
}

pub fn build_args(s: &Settings) -> Vec<String> {
    let fps = s.fps.max(1);
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostdin", "-f", "gdigrab"]
        .iter()
        .map(|v| v.to_string())
        .collect();
    a.push("-framerate".into());
    a.push(fps.to_string());
    a.push("-i".into());

    a.push(match s.source {
        Source::Desktop => "desktop".into(),
        Source::Window => format!("title={}", s.window_title),
    });

    // Cap the height, never upscale a smaller source.
    a.push("-vf".into());
    a.push(if s.height == 0 {
        "format=yuv420p".to_string()
    } else {
        format!("scale=-2:'min(ih,{})',format=yuv420p", s.height)
    });

    let kbps = s.kbps.max(100);
    let gop = fps * 2;
    for v in [
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-tune",
        "zerolatency",
        "-b:v",
    ] {
        a.push(v.into());
    }
    a.push(kbps.to_string());
    a.push("-maxrate".into());
    a.push(kbps.to_string());
    a.push("-bufsize".into());
    a.push((kbps * 2).to_string());
    a.push("-g".into());
    a.push(gop.to_string());
    a.push("-keyint_min".into());
    a.push(gop.to_string());
    a.push("-threads".into());
    a.push(thread_cap().to_string());
    a.push("-f".into());
    a.push("flv".into());
    a.push(target_url(&s.url, &s.key));
    a
}

pub struct Streamer {
    child: Child,
}

impl Streamer {
    pub fn spawn(
        ffmpeg: &Path,
        args: &[String],
        log: Arc<Mutex<Vec<String>>>,
    ) -> std::io::Result<Self> {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let mut child = cmd.spawn()?;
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

        Ok(Self { child })
    }

    /// Returns the exit status once ffmpeg is gone.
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
            source: Source::Desktop,
            window_title: String::new(),
            fps: 30,
            height: 720,
            kbps: 4000,
            url: "rtmp://push.example.com/live/".into(),
            key: "/stream-abc".into(),
        }
    }

    #[test]
    fn desktop_args() {
        let a = build_args(&settings());
        assert_eq!(a.last().unwrap(), "rtmp://push.example.com/live/stream-abc");
        assert!(a.contains(&"desktop".to_string()));
        assert!(a.contains(&"scale=-2:'min(ih,720)',format=yuv420p".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "-b:v" && w[1] == "4000"));
        assert!(a.windows(2).any(|w| w[0] == "-g" && w[1] == "60"));
        assert!(a
            .windows(2)
            .any(|w| w[0] == "-threads" && w[1] == thread_cap().to_string()));
        assert!(thread_cap() >= 2);
    }

    #[test]
    fn window_and_native_height() {
        let mut s = settings();
        s.source = Source::Window;
        s.window_title = "Notepad".into();
        s.height = 0;
        let a = build_args(&s);
        assert!(a.contains(&"title=Notepad".to_string()));
        assert!(a.contains(&"format=yuv420p".to_string()));
        assert!(!a.iter().any(|v| v.starts_with("scale=")));
    }

    #[test]
    fn url_join_handles_stray_slashes() {
        assert_eq!(target_url("rtmp://a/b", "k"), "rtmp://a/b/k");
        assert_eq!(target_url("rtmp://a/b//", "//k"), "rtmp://a/b/k");
    }
}
