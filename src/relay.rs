//! Embedded HTTP fragmented-MP4 relay + mobile browser MSE player.
//!
//! Reads a live fragmented MP4 stream (`ftyp` + `moov` + `moof`/`mdat` pairs)
//! from ffmpeg's stdout and broadcasts it to any browser or media player
//! connecting over `http://127.0.0.1:<port>/` (via `adb reverse`) or
//! `http://<pc-ip>:<port>/` (via USB tethering / LAN).

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_BOX_SIZE: usize = 64 * 1024 * 1024;
const MAX_RING_FRAGMENTS: usize = 8;

struct StreamState {
    init: Option<Arc<Vec<u8>>>,
    codec: String,
    has_audio: bool,
    latest_seq: u64,
    ring: VecDeque<(u64, Arc<Vec<u8>>)>,
    closed: bool,
}

pub struct RelayServer {
    stop: Arc<AtomicBool>,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    accept_thread: Option<JoinHandle<()>>,
    feeder_thread: Option<JoinHandle<()>>,
}

impl RelayServer {
    /// Binds `0.0.0.0:<port>` immediately so port-in-use errors surface before ffmpeg spawns.
    pub fn bind(port: u16, has_audio: bool) -> io::Result<(TcpListener, Self)> {
        Self::bind_addr("0.0.0.0", port, has_audio)
    }

    pub fn bind_addr(host: &str, port: u16, has_audio: bool) -> io::Result<(TcpListener, Self)> {
        let listener = TcpListener::bind((host, port))?;
        listener.set_nonblocking(true)?;
        let default_codec = if has_audio {
            "video/mp4; codecs=\"avc1.4D401F, mp4a.40.2\"".to_string()
        } else {
            "video/mp4; codecs=\"avc1.4D401F\"".to_string()
        };
        let state = Arc::new((
            Mutex::new(StreamState {
                init: None,
                codec: default_codec,
                has_audio,
                latest_seq: 0,
                ring: VecDeque::with_capacity(MAX_RING_FRAGMENTS),
                closed: false,
            }),
            Condvar::new(),
        ));
        let server = Self {
            stop: Arc::new(AtomicBool::new(false)),
            state,
            accept_thread: None,
            feeder_thread: None,
        };
        Ok((listener, server))
    }

    pub fn start(&mut self, listener: TcpListener, stdout: ChildStdout, log: Arc<Mutex<Vec<String>>>) {
        let stop_accept = self.stop.clone();
        let state_accept = self.state.clone();
        self.accept_thread = Some(std::thread::spawn(move || {
            accept_loop(listener, stop_accept, state_accept);
        }));

        let stop_feed = self.stop.clone();
        let state_feed = self.state.clone();
        self.feeder_thread = Some(std::thread::spawn(move || {
            if let Err(e) = feed_loop(stdout, &state_feed, &stop_feed) {
                if !stop_feed.load(Ordering::Relaxed) {
                    push_log(&log, format!("USB relay stopped: {e}"));
                }
            }
            let (lock, cvar) = &*state_feed;
            lock.lock().unwrap().closed = true;
            cvar.notify_all();
        }));
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            let (lock, cvar) = &*self.state;
            lock.lock().unwrap().closed = true;
            cvar.notify_all();
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.feeder_thread.take() {
            let _ = h.join();
        }
    }
}

fn push_log(log: &Mutex<Vec<String>>, msg: String) {
    let mut lines = log.lock().unwrap();
    if lines.len() >= crate::stream::MAX_LOG_LINES {
        lines.remove(0);
    }
    lines.push(msg);
}

fn accept_loop(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    state: Arc<(Mutex<StreamState>, Condvar)>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let st = state.clone();
                let sp = stop.clone();
                std::thread::spawn(move || {
                    let _ = handle_client(stream, st, sp);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
}

fn feed_loop(
    input: impl Read,
    state: &(Mutex<StreamState>, Condvar),
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut ftyp: Option<Vec<u8>> = None;
    let mut pending_moof: Option<Vec<u8>> = None;

    while !stop.load(Ordering::Relaxed) {
        let Some(mp4_box) = read_mp4_box(&mut reader)? else {
            break;
        };
        if mp4_box.len() < 8 {
            continue;
        }
        match &mp4_box[4..8] {
            b"ftyp" => {
                ftyp = Some(mp4_box);
            }
            b"moov" => {
                let codec = extract_codec_from_moov(&mp4_box);
                let mut init = ftyp.take().unwrap_or_default();
                init.extend_from_slice(&mp4_box);
                let (lock, cvar) = state;
                let mut s = lock.lock().unwrap();
                if let Some(c) = codec {
                    s.codec = c;
                }
                s.init = Some(Arc::new(init));
                cvar.notify_all();
            }
            b"moof" => {
                pending_moof = Some(mp4_box);
            }
            b"mdat" => {
                let Some(mut frag) = pending_moof.take() else {
                    continue;
                };
                frag.extend_from_slice(&mp4_box);
                let frag = Arc::new(frag);
                let (lock, cvar) = state;
                let mut s = lock.lock().unwrap();
                s.latest_seq += 1;
                let seq = s.latest_seq;
                if s.ring.len() >= MAX_RING_FRAGMENTS {
                    s.ring.pop_front();
                }
                s.ring.push_back((seq, frag));
                cvar.notify_all();
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_mp4_box(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 8];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let (total_size, prefix_len, ext) = if size32 == 1 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext)?;
        let size64 = u64::from_be_bytes(ext) as usize;
        (size64, 16usize, Some(ext))
    } else {
        (size32 as usize, 8usize, None)
    };
    if total_size < prefix_len || total_size > MAX_BOX_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid mp4 box size: {total_size}"),
        ));
    }
    let mut buf = vec![0u8; total_size];
    buf[..8].copy_from_slice(&header);
    if let Some(ext) = ext {
        buf[8..16].copy_from_slice(&ext);
    }
    reader.read_exact(&mut buf[prefix_len..])?;
    Ok(Some(buf))
}

fn handle_client(
    mut stream: TcpStream,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut req_buf = [0u8; 4096];
    let mut total = 0;
    while total < req_buf.len() {
        let n = stream.read(&mut req_buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
        if req_buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    if total == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&req_buf[..total]);
    let first_line = req.lines().next().unwrap_or("");
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");

    match path {
        "/" | "/index.html" => {
            let body = VIEWER_HTML.as_bytes();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)?;
        }
        "/status.json" => {
            let (lock, _) = &*state;
            let s = lock.lock().unwrap();
            let body = format!(
                "{{\"ready\":{},\"hasAudio\":{},\"codec\":\"{}\"}}",
                s.init.is_some(),
                s.has_audio,
                s.codec.replace('\\', "\\\\").replace('"', "\\\"")
            );
            drop(s);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )?;
        }
        "/stream.mp4" => {
            stream_mp4(stream, state, stop)?;
        }
        _ => {
            stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
        }
    }
    Ok(())
}

fn stream_mp4(
    mut stream: TcpStream,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()?;

    let (lock, cvar) = &*state;
    let (init, mut next_seq) = {
        let mut s = lock.lock().unwrap();
        while s.init.is_none() && !s.closed && !stop.load(Ordering::Relaxed) {
            let (guard, _) = cvar.wait_timeout(s, Duration::from_millis(200)).unwrap();
            s = guard;
        }
        let Some(init) = s.init.clone() else {
            return Ok(());
        };
        let next = s
            .ring
            .back()
            .map(|(seq, _)| *seq)
            .unwrap_or(s.latest_seq + 1);
        (init, next)
    };

    stream.write_all(&init)?;
    stream.flush()?;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frag = {
            let mut s = lock.lock().unwrap();
            loop {
                if stop.load(Ordering::Relaxed) || s.closed {
                    return Ok(());
                }
                if let Some((seq, data)) = s.ring.iter().find(|(seq, _)| *seq >= next_seq) {
                    next_seq = *seq + 1;
                    break data.clone();
                }
                let (guard, _) = cvar.wait_timeout(s, Duration::from_millis(200)).unwrap();
                s = guard;
            }
        };
        if stream.write_all(&frag).is_err() {
            break;
        }
        let _ = stream.flush();
    }
    Ok(())
}

/// Parses `avcC` (and detects `mp4a`) inside a `moov` box to produce an exact
/// MediaSource MIME codec string like `video/mp4; codecs="avc1.4D401F, mp4a.40.2"`.
pub fn extract_codec_from_moov(moov: &[u8]) -> Option<String> {
    if moov.len() < 8 || &moov[4..8] != b"moov" {
        return None;
    }
    let mut avc = None;
    let mut has_mp4a = false;
    scan_boxes(&moov[8..], &mut avc, &mut has_mp4a);
    let avc = avc?;
    Some(if has_mp4a {
        format!("video/mp4; codecs=\"{avc}, mp4a.40.2\"")
    } else {
        format!("video/mp4; codecs=\"{avc}\"")
    })
}

fn scan_boxes(mut data: &[u8], avc: &mut Option<String>, has_mp4a: &mut bool) {
    while data.len() >= 8 {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if size < 8 || size > data.len() {
            break;
        }
        let kind = &data[4..8];
        let payload = &data[8..size];
        match kind {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                scan_boxes(payload, avc, has_mp4a);
            }
            b"stsd" if payload.len() >= 8 => {
                // FullBox: 4 bytes version/flags + 4 bytes entry_count
                scan_boxes(&payload[8..], avc, has_mp4a);
            }
            b"avc1" | b"avc3" if payload.len() >= 78 => {
                // VisualSampleEntry: 78 bytes before nested boxes (e.g. avcC)
                scan_boxes(&payload[78..], avc, has_mp4a);
            }
            b"mp4a" => {
                *has_mp4a = true;
            }
            b"avcC" if payload.len() >= 4 && avc.is_none() => {
                *avc = Some(format!(
                    "avc1.{:02X}{:02X}{:02X}",
                    payload[1], payload[2], payload[3]
                ));
            }
            _ => {}
        }
        data = &data[size..];
    }
}

const VIEWER_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<title>Streamlet Mirror</title>
<style>
  html,body{margin:0;padding:0;width:100%;height:100%;background:#0a0c10;color:#eef2f7;font-family:system-ui,-apple-system,sans-serif;overflow:hidden;touch-action:manipulation}
  #wrap{position:relative;width:100%;height:100%;display:flex;align-items:center;justify-content:center}
  video{width:100%;height:100%;object-fit:contain;background:#000}
  #tapSound{position:absolute;top:50%;left:50%;transform:translate(-50%,-50%);background:rgba(16,20,28,.88);backdrop-filter:blur(8px);border:1px solid rgba(34,197,94,.65);color:#fff;border-radius:999px;padding:12px 22px;font-size:15px;font-weight:700;cursor:pointer;box-shadow:0 8px 30px rgba(0,0,0,.5);z-index:3}
  #tapSound.hidden{display:none}
  #hud{position:absolute;bottom:16px;left:50%;transform:translateX(-50%);display:flex;align-items:center;gap:10px;background:rgba(16,20,28,.82);backdrop-filter:blur(8px);border:1px solid rgba(255,255,255,.14);border-radius:999px;padding:8px 14px;transition:opacity .25s ease;max-width:94vw;flex-wrap:wrap;justify-content:center;z-index:2}
  #hud.hidden{opacity:0;pointer-events:none}
  .dot{width:8px;height:8px;border-radius:50%;background:#f59e0b;flex:none}
  .dot.live{background:#22c55e}
  .dot.err{background:#ef4444}
  #status{font-size:13px;white-space:nowrap}
  button{appearance:none;border:1px solid rgba(255,255,255,.18);background:rgba(255,255,255,.1);color:#fff;border-radius:999px;padding:6px 12px;font-size:13px;font-weight:600;cursor:pointer}
  button:active{background:rgba(255,255,255,.22)}
  button.primary{background:#22c55e;border-color:#22c55e;color:#052e16}
</style>
</head>
<body>
<div id="wrap">
  <video id="v" autoplay playsinline></video>
  <button id="tapSound" class="hidden">Tap anywhere to enable sound</button>
  <div id="hud">
    <span id="dot" class="dot"></span>
    <span id="status">Connecting...</span>
    <button id="muteBtn" class="primary" style="display:none">Enable Sound</button>
    <button id="fsBtn">Fullscreen</button>
    <button id="reloadBtn">Reconnect</button>
  </div>
</div>
<script>
const v = document.getElementById('v');
const hud = document.getElementById('hud');
const dot = document.getElementById('dot');
const statusEl = document.getElementById('status');
const tapSound = document.getElementById('tapSound');
const muteBtn = document.getElementById('muteBtn');
const fsBtn = document.getElementById('fsBtn');
const reloadBtn = document.getElementById('reloadBtn');

let hideTimer = null;
let abortCtrl = null;
let generation = 0;
let hasAudio = false;
let userWantsSound = true;

function syncSoundUi() {
  if (!hasAudio) {
    muteBtn.style.display = 'none';
    tapSound.classList.add('hidden');
    return;
  }
  muteBtn.style.display = '';
  if (v.muted) {
    muteBtn.textContent = 'Enable Sound';
    muteBtn.className = 'primary';
    tapSound.classList.remove('hidden');
  } else {
    muteBtn.textContent = 'Mute';
    muteBtn.className = '';
    tapSound.classList.add('hidden');
  }
}

function showHud() {
  hud.classList.remove('hidden');
  clearTimeout(hideTimer);
  hideTimer = setTimeout(() => {
    if (!v.paused && (!hasAudio || !v.muted)) {
      hud.classList.add('hidden');
    }
  }, 3500);
}

function enableSound() {
  userWantsSound = true;
  v.muted = false;
  v.volume = 1.0;
  v.play().then(syncSoundUi).catch(() => {});
  syncSoundUi();
  showHud();
}

document.getElementById('wrap').addEventListener('click', () => {
  if (hasAudio && v.muted) {
    enableSound();
  } else {
    showHud();
  }
});

tapSound.addEventListener('click', (e) => {
  e.stopPropagation();
  enableSound();
});

function setStatus(text, cls) {
  statusEl.textContent = text;
  dot.className = 'dot' + (cls ? ' ' + cls : '');
}

muteBtn.addEventListener('click', (e) => {
  e.stopPropagation();
  if (v.muted) {
    enableSound();
  } else {
    userWantsSound = false;
    v.muted = true;
    syncSoundUi();
    showHud();
  }
});

fsBtn.addEventListener('click', (e) => {
  e.stopPropagation();
  const el = document.documentElement;
  if (document.fullscreenElement) {
    document.exitFullscreen().catch(() => {});
  } else if (el.requestFullscreen) {
    el.requestFullscreen().catch(() => {});
  } else if (v.webkitEnterFullscreen) {
    v.webkitEnterFullscreen();
  }
  showHud();
});

reloadBtn.addEventListener('click', (e) => {
  e.stopPropagation();
  start();
});

async function ensurePlaying() {
  if (!v.paused) return;
  try {
    v.muted = !userWantsSound;
    v.volume = 1.0;
    await v.play();
  } catch (_) {
    v.muted = true;
    await v.play().catch(() => {});
  }
  syncSoundUi();
}

async function waitForReady(gen) {
  while (gen === generation) {
    try {
      const r = await fetch('/status.json', { cache: 'no-store' });
      if (r.ok) {
        const info = await r.json();
        if (info.ready) return info;
      }
    } catch (_) {}
    setStatus('Waiting for screen...', '');
    await new Promise(r => setTimeout(r, 250));
  }
  return null;
}

async function start() {
  generation++;
  const gen = generation;
  if (abortCtrl) abortCtrl.abort();
  abortCtrl = new AbortController();
  showHud();
  setStatus('Connecting...', '');

  const info = await waitForReady(gen);
  if (!info || gen !== generation) return;

  hasAudio = !!info.hasAudio;
  v.muted = !userWantsSound;
  v.volume = 1.0;
  syncSoundUi();

  const canMse = window.MediaSource && MediaSource.isTypeSupported(info.codec);
  if (!canMse) {
    v.src = '/stream.mp4?t=' + Date.now();
    await ensurePlaying();
    setStatus('Live (Direct)', 'live');
    return;
  }

  const ms = new MediaSource();
  const url = URL.createObjectURL(ms);
  v.src = url;

  ms.addEventListener('sourceopen', async () => {
    URL.revokeObjectURL(url);
    if (gen !== generation) return;
    let sb;
    try {
      sb = ms.addSourceBuffer(info.codec);
      sb.mode = 'segments';
    } catch (err) {
      setStatus('Unsupported codec', 'err');
      return;
    }

    const queue = [];
    let appending = false;
    let joined = false;

    function pump() {
      if (appending || sb.updating || queue.length === 0 || gen !== generation) return;
      appending = true;
      try {
        sb.appendBuffer(queue.shift());
      } catch (err) {
        appending = false;
        scheduleReconnect(gen);
      }
    }

    sb.addEventListener('updateend', () => {
      appending = false;
      if (gen !== generation) return;
      if (v.buffered.length > 0) {
        const start = v.buffered.start(0);
        const end = v.buffered.end(v.buffered.length - 1);
        const lag = end - v.currentTime;
        if (!joined || v.currentTime < start || lag > 1.8) {
          v.currentTime = Math.max(start, end - 0.25);
          v.playbackRate = 1.0;
          joined = true;
        } else if (lag > 0.70) {
          v.playbackRate = 1.10;
        } else if (lag > 0.45) {
          v.playbackRate = 1.04;
        } else if (lag < 0.30) {
          v.playbackRate = 1.0;
        }
        if (!sb.updating && (v.currentTime - start) > 12) {
          try {
            sb.remove(0, v.currentTime - 6);
            return;
          } catch (_) {}
        }
        ensurePlaying();
        setStatus('Live (' + Math.max(0, Math.round((end - v.currentTime) * 1000)) + 'ms)', 'live');
      }
      pump();
    });

    try {
      const resp = await fetch('/stream.mp4', { signal: abortCtrl.signal, cache: 'no-store' });
      const reader = resp.body.getReader();
      while (gen === generation) {
        const { value, done } = await reader.read();
        if (done) break;
        if (value && value.byteLength > 0) {
          queue.push(value);
          pump();
        }
      }
    } catch (err) {
      if (err && err.name === 'AbortError') return;
    }
    scheduleReconnect(gen);
  }, { once: true });
}

function scheduleReconnect(gen) {
  if (gen !== generation) return;
  setStatus('Reconnecting...', 'err');
  showHud();
  setTimeout(() => {
    if (gen === generation) start();
  }, 1500);
}

start();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn box_bytes(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn extracts_h264_and_aac_codec_from_moov() {
        let avcc = box_bytes(b"avcC", &[1, 0x4D, 0x40, 0x1F, 0xFF]);
        let mut avc1_payload = vec![0u8; 78];
        avc1_payload.extend_from_slice(&avcc);
        let avc1 = box_bytes(b"avc1", &avc1_payload);
        let mp4a = box_bytes(b"mp4a", &[0u8; 28]);

        let mut stsd_payload = vec![0u8; 8];
        stsd_payload.extend_from_slice(&avc1);
        stsd_payload.extend_from_slice(&mp4a);
        let stsd = box_bytes(b"stsd", &stsd_payload);
        let stbl = box_bytes(b"stbl", &stsd);
        let minf = box_bytes(b"minf", &stbl);
        let mdia = box_bytes(b"mdia", &minf);
        let trak = box_bytes(b"trak", &mdia);
        let moov = box_bytes(b"moov", &trak);

        assert_eq!(
            extract_codec_from_moov(&moov).as_deref(),
            Some("video/mp4; codecs=\"avc1.4D401F, mp4a.40.2\"")
        );
    }

    #[test]
    fn extracts_video_only_codec_when_no_mp4a() {
        let avcc = box_bytes(b"avcC", &[1, 0x42, 0xE0, 0x1E]);
        let mut avc1_payload = vec![0u8; 78];
        avc1_payload.extend_from_slice(&avcc);
        let avc1 = box_bytes(b"avc1", &avc1_payload);
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload.extend_from_slice(&avc1);
        let stsd = box_bytes(b"stsd", &stsd_payload);
        let moov = box_bytes(b"moov", &box_bytes(b"trak", &box_bytes(b"mdia", &box_bytes(b"minf", &box_bytes(b"stbl", &stsd)))));

        assert_eq!(
            extract_codec_from_moov(&moov).as_deref(),
            Some("video/mp4; codecs=\"avc1.42E01E\"")
        );
    }

    #[test]
    fn reads_sequential_mp4_boxes() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&box_bytes(b"ftyp", b"isom"));
        stream.extend_from_slice(&box_bytes(b"moov", b"data"));
        let mut cur = io::Cursor::new(stream);
        let b1 = read_mp4_box(&mut cur).unwrap().unwrap();
        let b2 = read_mp4_box(&mut cur).unwrap().unwrap();
        let b3 = read_mp4_box(&mut cur).unwrap();
        assert_eq!(&b1[4..8], b"ftyp");
        assert_eq!(&b2[4..8], b"moov");
        assert!(b3.is_none());
    }

    #[test]
    fn feed_loop_publishes_init_and_fragments() {
        let avcc = box_bytes(b"avcC", &[1, 0x4D, 0x40, 0x1F, 0xFF]);
        let mut avc1_payload = vec![0u8; 78];
        avc1_payload.extend_from_slice(&avcc);
        let stsd_payload = [vec![0u8; 8], box_bytes(b"avc1", &avc1_payload)].concat();
        let moov = box_bytes(
            b"moov",
            &box_bytes(
                b"trak",
                &box_bytes(
                    b"mdia",
                    &box_bytes(b"minf", &box_bytes(b"stbl", &box_bytes(b"stsd", &stsd_payload))),
                ),
            ),
        );
        let ftyp = box_bytes(b"ftyp", b"isom");
        let moof = box_bytes(b"moof", b"hdr");
        let mdat = box_bytes(b"mdat", b"payload");

        let mut raw = Vec::new();
        raw.extend_from_slice(&ftyp);
        raw.extend_from_slice(&moov);
        raw.extend_from_slice(&moof);
        raw.extend_from_slice(&mdat);

        let state = Arc::new((
            Mutex::new(StreamState {
                init: None,
                codec: String::new(),
                has_audio: false,
                latest_seq: 0,
                ring: VecDeque::with_capacity(MAX_RING_FRAGMENTS),
                closed: false,
            }),
            Condvar::new(),
        ));
        let stop = AtomicBool::new(false);
        feed_loop(io::Cursor::new(raw), &state, &stop).unwrap();
        let s = state.0.lock().unwrap();
        assert_eq!(s.codec, "video/mp4; codecs=\"avc1.4D401F\"");
        assert_eq!(s.init.as_ref().unwrap().len(), ftyp.len() + moov.len());
        assert_eq!(s.latest_seq, 1);
        assert_eq!(s.ring.len(), 1);
        assert_eq!(s.ring[0].1.len(), moof.len() + mdat.len());
    }

    #[test]
    fn relay_serves_html_and_status_over_loopback() {
        let Ok((listener, mut relay)) = RelayServer::bind_addr("127.0.0.1", 0, true) else {
            // Skip gracefully if the environment blocks loopback sockets.
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let accept_stop = relay.stop.clone();
        let accept_state = relay.state.clone();
        relay.accept_thread = Some(std::thread::spawn(move || {
            accept_loop(listener, accept_stop, accept_state);
        }));

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"GET /status.json HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("\"ready\":false"));
        assert!(resp.contains("\"hasAudio\":true"));

        let mut page_client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        page_client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut html = String::new();
        page_client.read_to_string(&mut html).unwrap();
        assert!(html.starts_with("HTTP/1.1 200 OK"));
        assert!(html.contains("<title>Streamlet Mirror</title>"));
    }
}
