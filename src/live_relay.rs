//! Ultra-low-latency USB mirroring relay: raw Annex B H.264 + raw 48 kHz PCM
//! streamed over WebSocket to a browser WebCodecs (`VideoDecoder`) + `AudioWorklet` viewer.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_RING_ITEMS: usize = 160;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const TAG_CODEC: u8 = 0x00;
const TAG_VIDEO_KEY: u8 = 0x01;
const TAG_VIDEO_DELTA: u8 = 0x02;
const TAG_AUDIO_PCM: u8 = 0x03;

struct LiveState {
    codec: Option<String>,
    has_audio: bool,
    latest_seq: u64,
    ring: VecDeque<(u64, Arc<Vec<u8>>)>,
    closed: bool,
}

#[derive(Clone)]
pub struct PcmSender {
    stop: Arc<AtomicBool>,
    state: Arc<(Mutex<LiveState>, Condvar)>,
}

impl PcmSender {
    /// Pushes raw 48 kHz stereo `i16le` PCM into the WebSocket broadcast ring.
    /// Returns `false` once the relay stops.
    pub fn send(&self, pcm_i16le: Vec<u8>) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let (lock, cvar) = &*self.state;
        let mut s = lock.lock().unwrap();
        if s.closed {
            return false;
        }
        if !pcm_i16le.is_empty() {
            let mut pkt = Vec::with_capacity(1 + pcm_i16le.len());
            pkt.push(TAG_AUDIO_PCM);
            pkt.extend_from_slice(&pcm_i16le);
            push_ring(&mut s, Arc::new(pkt));
            cvar.notify_all();
        }
        true
    }
}

pub struct LiveRelayServer {
    stop: Arc<AtomicBool>,
    state: Arc<(Mutex<LiveState>, Condvar)>,
    accept_thread: Option<JoinHandle<()>>,
    feeder_thread: Option<JoinHandle<()>>,
}

impl LiveRelayServer {
    pub fn bind(port: u16, has_audio: bool) -> io::Result<(TcpListener, Self)> {
        Self::bind_addr("0.0.0.0", port, has_audio)
    }

    pub fn bind_addr(host: &str, port: u16, has_audio: bool) -> io::Result<(TcpListener, Self)> {
        let listener = TcpListener::bind((host, port))?;
        listener.set_nonblocking(true)?;
        let state = Arc::new((
            Mutex::new(LiveState {
                codec: None,
                has_audio,
                latest_seq: 0,
                ring: VecDeque::with_capacity(MAX_RING_ITEMS),
                closed: false,
            }),
            Condvar::new(),
        ));
        Ok((
            listener,
            Self {
                stop: Arc::new(AtomicBool::new(false)),
                state,
                accept_thread: None,
                feeder_thread: None,
            },
        ))
    }

    pub fn pcm_sender(&self) -> PcmSender {
        PcmSender {
            stop: self.stop.clone(),
            state: self.state.clone(),
        }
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
            if let Err(e) = feed_h264_loop(stdout, &state_feed, &stop_feed) {
                if !stop_feed.load(Ordering::Relaxed) {
                    push_log(&log, format!("Low-latency USB relay stopped: {e}"));
                }
            }
            let (lock, cvar) = &*state_feed;
            lock.lock().unwrap().closed = true;
            cvar.notify_all();
        }));
    }
}

impl Drop for LiveRelayServer {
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

fn push_ring(s: &mut LiveState, pkt: Arc<Vec<u8>>) {
    s.latest_seq += 1;
    let seq = s.latest_seq;
    if s.ring.len() >= MAX_RING_ITEMS {
        s.ring.pop_front();
    }
    s.ring.push_back((seq, pkt));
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
    state: Arc<(Mutex<LiveState>, Condvar)>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let st = state.clone();
                let sp = stop.clone();
                std::thread::spawn(move || {
                    let _ = handle_client(stream, st, sp);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

fn feed_h264_loop(
    mut input: impl Read,
    state: &(Mutex<LiveState>, Condvar),
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut splitter = AnnexBSplitter::new();
    let mut chunk = [0u8; 32 * 1024];

    while !stop.load(Ordering::Relaxed) {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        splitter.push(&chunk[..n], |codec, is_key, au| {
            let (lock, cvar) = state;
            let mut s = lock.lock().unwrap();
            if let Some(c) = codec {
                if s.codec.as_deref() != Some(c) {
                    s.codec = Some(c.to_string());
                }
            }
            let mut pkt = Vec::with_capacity(1 + au.len());
            pkt.push(if is_key { TAG_VIDEO_KEY } else { TAG_VIDEO_DELTA });
            pkt.extend_from_slice(&au);
            push_ring(&mut s, Arc::new(pkt));
            cvar.notify_all();
        });
    }

    splitter.flush(|codec, is_key, au| {
        let (lock, cvar) = state;
        let mut s = lock.lock().unwrap();
        if let Some(c) = codec {
            s.codec = Some(c.to_string());
        }
        let mut pkt = Vec::with_capacity(1 + au.len());
        pkt.push(if is_key { TAG_VIDEO_KEY } else { TAG_VIDEO_DELTA });
        pkt.extend_from_slice(&au);
        push_ring(&mut s, Arc::new(pkt));
        cvar.notify_all();
    });
    Ok(())
}

/// Splits raw Annex B byte streams into single-frame Access Units using AUD/SPS boundaries.
pub struct AnnexBSplitter {
    buf: Vec<u8>,
    au: Vec<u8>,
    has_vcl: bool,
    is_key: bool,
    codec: Option<String>,
}

impl AnnexBSplitter {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            au: Vec::new(),
            has_vcl: false,
            is_key: false,
            codec: None,
        }
    }

    pub fn push<F>(&mut self, data: &[u8], mut on_au: F)
    where
        F: FnMut(Option<&str>, bool, Vec<u8>),
    {
        self.buf.extend_from_slice(data);
        let mut pos = 0usize;
        loop {
            let Some((s0, len0)) = find_start_code(&self.buf, pos) else {
                break;
            };
            let Some((s1, _)) = find_start_code(&self.buf, s0 + len0) else {
                pos = s0;
                break;
            };

            if s0 + len0 < s1 {
                let nal_header = self.buf[s0 + len0];
                let nal_type = nal_header & 0x1f;
                if nal_type == 7 && s0 + len0 + 3 < s1 {
                    let p = self.buf[s0 + len0 + 1];
                    let c = self.buf[s0 + len0 + 2];
                    let l = self.buf[s0 + len0 + 3];
                    self.codec = Some(format!("avc1.{p:02X}{c:02X}{l:02X}"));
                }
                if (nal_type == 9 || nal_type == 7) && self.has_vcl {
                    let finished = std::mem::take(&mut self.au);
                    on_au(self.codec.as_deref(), self.is_key, finished);
                    self.has_vcl = false;
                    self.is_key = false;
                }
                self.au.extend_from_slice(&self.buf[s0..s1]);
                if nal_type == 5 {
                    self.is_key = true;
                    self.has_vcl = true;
                } else if nal_type == 1 {
                    self.has_vcl = true;
                }
            }
            pos = s1;
        }
        if pos > 0 {
            self.buf.drain(..pos);
        }
    }

    pub fn flush<F>(&mut self, mut on_au: F)
    where
        F: FnMut(Option<&str>, bool, Vec<u8>),
    {
        if let Some((s0, len0)) = find_start_code(&self.buf, 0) {
            if s0 + len0 < self.buf.len() {
                let nal_type = self.buf[s0 + len0] & 0x1f;
                if nal_type == 5 {
                    self.is_key = true;
                    self.has_vcl = true;
                } else if nal_type == 1 {
                    self.has_vcl = true;
                }
                self.au.extend_from_slice(&self.buf[s0..]);
            }
            self.buf.clear();
        }
        if self.has_vcl && !self.au.is_empty() {
            let finished = std::mem::take(&mut self.au);
            on_au(self.codec.as_deref(), self.is_key, finished);
            self.has_vcl = false;
            self.is_key = false;
        }
    }
}

fn find_start_code(buf: &[u8], mut i: usize) -> Option<(usize, usize)> {
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

fn handle_client(
    mut stream: TcpStream,
    state: Arc<(Mutex<LiveState>, Condvar)>,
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
            let body = LIVE_VIEWER_HTML.as_bytes();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)?;
        }
        "/status.json" => {
            let s = state.0.lock().unwrap();
            let body = format!(
                "{{\"ready\":{},\"hasAudio\":{},\"codec\":\"{}\"}}",
                s.codec.is_some(),
                s.has_audio,
                s.codec.as_deref().unwrap_or("avc1.4D401F")
            );
            drop(s);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )?;
        }
        "/ws" => {
            let ws_key = req.lines().find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| val.trim().to_string())
            });
            let Some(key) = ws_key else {
                stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")?;
                return Ok(());
            };
            let accept = ws_accept_key(&key);
            write!(
                stream,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )?;
            stream.flush()?;
            stream_ws(stream, state, stop)?;
        }
        _ => {
            stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
        }
    }
    Ok(())
}

fn stream_ws(
    mut stream: TcpStream,
    state: Arc<(Mutex<LiveState>, Condvar)>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let (lock, cvar) = &*state;
    let mut sent_codec: Option<String> = None;
    let mut awaiting_key = true;
    let mut next_seq = {
        let mut s = lock.lock().unwrap();
        while s.codec.is_none() && !s.closed && !stop.load(Ordering::Relaxed) {
            let (guard, _) = cvar.wait_timeout(s, Duration::from_millis(100)).unwrap();
            s = guard;
        }
        if s.closed || stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        s.latest_seq + 1
    };

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (codec_to_send, pkt) = {
            let mut s = lock.lock().unwrap();
            loop {
                if stop.load(Ordering::Relaxed) || s.closed {
                    return Ok(());
                }
                if let Some((seq, data)) = s.ring.iter().find(|(seq, _)| *seq >= next_seq) {
                    if *seq > next_seq {
                        // Client fell behind the ring buffer: wait cleanly for next IDR keyframe.
                        awaiting_key = true;
                    }
                    next_seq = *seq + 1;
                    let codec_update = match (&s.codec, &sent_codec) {
                        (Some(cur), Some(prev)) if cur == prev => None,
                        (Some(cur), _) => {
                            sent_codec = Some(cur.clone());
                            Some(cur.clone())
                        }
                        _ => None,
                    };
                    break (codec_update, data.clone());
                }
                let (guard, _) = cvar.wait_timeout(s, Duration::from_millis(100)).unwrap();
                s = guard;
            }
        };

        if let Some(c) = codec_to_send {
            let mut msg = Vec::with_capacity(1 + c.len());
            msg.push(TAG_CODEC);
            msg.extend_from_slice(c.as_bytes());
            if write_ws_binary(&mut stream, &msg).is_err() {
                break;
            }
        }

        let tag = pkt[0];
        if awaiting_key {
            if tag == TAG_VIDEO_KEY {
                awaiting_key = false;
            } else {
                continue;
            }
        }

        if write_ws_binary(&mut stream, &pkt).is_err() {
            break;
        }
    }
    Ok(())
}

fn write_ws_binary(stream: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let len = payload.len();
    let mut hdr = [0u8; 10];
    hdr[0] = 0x82; // FIN + binary frame
    let hdr_len = if len <= 125 {
        hdr[1] = len as u8;
        2
    } else if len <= 65535 {
        hdr[1] = 126;
        hdr[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        hdr[1] = 127;
        hdr[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    stream.write_all(&hdr[..hdr_len])?;
    stream.write_all(payload)?;
    Ok(())
}

pub fn ws_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

const LIVE_VIEWER_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<title>Streamlet Live Mirror</title>
<style>
  html,body{margin:0;padding:0;width:100%;height:100%;background:#0a0c10;color:#eef2f7;font-family:system-ui,-apple-system,sans-serif;overflow:hidden;touch-action:manipulation}
  #wrap{position:relative;width:100%;height:100%;display:flex;align-items:center;justify-content:center}
  canvas{max-width:100%;max-height:100%;width:100%;height:100%;object-fit:contain;background:#000}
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
  <canvas id="cv"></canvas>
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
const cv = document.getElementById('cv');
const ctx = cv.getContext('2d', { alpha: false, desynchronized: true });
const hud = document.getElementById('hud');
const dot = document.getElementById('dot');
const statusEl = document.getElementById('status');
const tapSound = document.getElementById('tapSound');
const muteBtn = document.getElementById('muteBtn');
const fsBtn = document.getElementById('fsBtn');
const reloadBtn = document.getElementById('reloadBtn');

let hideTimer = null;
let ws = null;
let decoder = null;
let pendingFrame = null;
let hasAudio = false;
let audioMuted = false;
let actx = null;
let workletNode = null;
let generation = 0;
let fpsCount = 0;
let fpsShown = 0;

setInterval(() => {
  fpsShown = fpsCount;
  fpsCount = 0;
  if (ws && ws.readyState === WebSocket.OPEN && decoder && decoder.state === 'configured') {
    setStatus('Live (' + fpsShown + ' fps)', 'live');
  }
}, 1000);

function setStatus(text, cls) {
  statusEl.textContent = text;
  dot.className = 'dot' + (cls ? ' ' + cls : '');
}

function syncSoundUi() {
  if (!hasAudio) {
    muteBtn.style.display = 'none';
    tapSound.classList.add('hidden');
    return;
  }
  muteBtn.style.display = '';
  const active = !audioMuted && actx && actx.state === 'running';
  if (active) {
    muteBtn.textContent = 'Mute';
    muteBtn.className = '';
    tapSound.classList.add('hidden');
  } else {
    muteBtn.textContent = 'Enable Sound';
    muteBtn.className = 'primary';
    tapSound.classList.remove('hidden');
  }
}

function showHud() {
  hud.classList.remove('hidden');
  clearTimeout(hideTimer);
  hideTimer = setTimeout(() => {
    const soundOk = !hasAudio || (!audioMuted && actx && actx.state === 'running');
    if (soundOk) hud.classList.add('hidden');
  }, 3000);
}

const WORKLET_CODE = `
class PcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.cap = 24000;
    this.left = new Float32Array(this.cap);
    this.right = new Float32Array(this.cap);
    this.r = 0;
    this.w = 0;
    this.count = 0;
    this.port.onmessage = (e) => {
      const i16 = new Int16Array(e.data);
      const frames = i16.length >> 1;
      for (let i = 0; i < frames; i++) {
        if (this.count >= this.cap) {
          this.r = (this.r + 1) % this.cap;
          this.count--;
        }
        this.left[this.w] = i16[i * 2] / 32768.0;
        this.right[this.w] = i16[i * 2 + 1] / 32768.0;
        this.w = (this.w + 1) % this.cap;
        this.count++;
      }
      // Keep audio buffer tight (~30ms) if burst exceeds ~80ms
      if (this.count > 3840) {
        const drop = this.count - 1440;
        this.r = (this.r + drop) % this.cap;
        this.count -= drop;
      }
    };
  }
  process(inputs, outputs) {
    const outL = outputs[0][0];
    const outR = outputs[0][1] || outL;
    for (let i = 0; i < outL.length; i++) {
      if (this.count > 0) {
        outL[i] = this.left[this.r];
        outR[i] = this.right[this.r];
        this.r = (this.r + 1) % this.cap;
        this.count--;
      } else {
        outL[i] = 0;
        outR[i] = 0;
      }
    }
    return true;
  }
}
registerProcessor('pcm-player', PcmPlayer);
`;

async function initAudio() {
  if (!hasAudio) return;
  if (!actx) {
    actx = new (window.AudioContext || window.webkitAudioContext)({
      sampleRate: 48000,
      latencyHint: 'interactive'
    });
    const blobUrl = URL.createObjectURL(new Blob([WORKLET_CODE], { type: 'application/javascript' }));
    await actx.audioWorklet.addModule(blobUrl);
    URL.revokeObjectURL(blobUrl);
    workletNode = new AudioWorkletNode(actx, 'pcm-player', {
      numberOfInputs: 0,
      numberOfOutputs: 1,
      outputChannelCount: [2]
    });
    workletNode.connect(actx.destination);
    actx.onstatechange = syncSoundUi;
  }
  if (actx.state !== 'running') {
    await actx.resume().catch(() => {});
  }
  syncSoundUi();
}

async function enableSound() {
  audioMuted = false;
  await initAudio();
  syncSoundUi();
  showHud();
}

document.getElementById('wrap').addEventListener('click', () => {
  if (hasAudio && (audioMuted || !actx || actx.state !== 'running')) {
    enableSound();
  } else {
    showHud();
  }
});

tapSound.addEventListener('click', (e) => {
  e.stopPropagation();
  enableSound();
});

muteBtn.addEventListener('click', async (e) => {
  e.stopPropagation();
  if (audioMuted || !actx || actx.state !== 'running') {
    await enableSound();
  } else {
    audioMuted = true;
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
  }
  showHud();
});

reloadBtn.addEventListener('click', (e) => {
  e.stopPropagation();
  start();
});

let frameQueue = [];

function clearFrameQueue() {
  while (frameQueue.length > 0) {
    const f = frameQueue.shift();
    try { f.close(); } catch (_) {}
  }
}

function drawLoop() {
  if (frameQueue.length > 0) {
    while (frameQueue.length > 3) {
      const drop = frameQueue.shift();
      try { drop.close(); } catch (_) {}
      fpsCount++;
    }
    const f = frameQueue.shift();
    if (cv.width !== f.displayWidth || cv.height !== f.displayHeight) {
      cv.width = f.displayWidth;
      cv.height = f.displayHeight;
    }
    ctx.drawImage(f, 0, 0);
    f.close();
    fpsCount++;
  }
  requestAnimationFrame(drawLoop);
}
requestAnimationFrame(drawLoop);

async function configureDecoder(codecStr) {
  clearFrameQueue();
  if (decoder && decoder.state !== 'closed') {
    try { decoder.close(); } catch (_) {}
  }
  let hw = 'prefer-hardware';
  try {
    const sup = await VideoDecoder.isConfigSupported({
      codec: codecStr,
      optimizeForLatency: true,
      hardwareAcceleration: 'prefer-hardware'
    });
    if (!sup.supported) hw = 'no-preference';
  } catch (_) {
    hw = 'no-preference';
  }
  decoder = new VideoDecoder({
    output: (frame) => {
      if (frameQueue.length > 6) {
        const drop = frameQueue.shift();
        try { drop.close(); } catch (_) {}
      }
      frameQueue.push(frame);
    },
    error: (err) => {
      setStatus('Decoder reset...', 'err');
      awaitingKey = true;
    }
  });
  decoder.configure({
    codec: codecStr,
    optimizeForLatency: true,
    hardwareAcceleration: hw
  });
}

let awaitingKey = true;
let tsUs = 0;

async function start() {
  if (!window.isSecureContext || !('VideoDecoder' in window)) {
    setStatus('Open http://127.0.0.1 (ADB) or use Compatible mode', 'err');
    return;
  }

  clearFrameQueue();
  generation++;
  const gen = generation;
  if (ws) {
    try { ws.close(); } catch (_) {}
    ws = null;
  }
  awaitingKey = true;
  showHud();
  setStatus('Connecting...', '');

  try {
    const r = await fetch('/status.json', { cache: 'no-store' });
    if (r.ok) {
      const info = await r.json();
      hasAudio = !!info.hasAudio;
      syncSoundUi();
      if (hasAudio) initAudio().catch(() => {});
    }
  } catch (_) {}

  if (gen !== generation) return;
  const proto = location.protocol === 'https:' ? 'wss://' : 'ws://';
  ws = new WebSocket(proto + location.host + '/ws');
  ws.binaryType = 'arraybuffer';

  ws.onopen = () => {
    setStatus('Waiting for keyframe...', '');
  };

  let msgQueue = [];
  let processing = false;

  async function drainMessages() {
    if (processing) return;
    processing = true;
    while (msgQueue.length > 0 && gen === generation) {
      const buf = msgQueue.shift();
      const view = new Uint8Array(buf);
      if (view.length < 2) continue;
      const tag = view[0];

      if (tag === 0x00) {
        const codecStr = new TextDecoder().decode(view.subarray(1));
        await configureDecoder(codecStr);
        awaitingKey = true;
        continue;
      }

      if (tag === 0x03) {
        if (hasAudio && !audioMuted && workletNode && actx && actx.state === 'running') {
          const pcm = buf.slice(1);
          workletNode.port.postMessage(pcm, [pcm]);
        }
        continue;
      }

      if (!decoder || decoder.state !== 'configured') continue;
      const isKey = tag === 0x01;
      if (awaitingKey && !isKey) continue;
      if (!isKey && decoder.decodeQueueSize > 3) {
        awaitingKey = true;
        continue;
      }
      awaitingKey = false;
      tsUs += 16667;
      try {
        decoder.decode(new EncodedVideoChunk({
          type: isKey ? 'key' : 'delta',
          timestamp: tsUs,
          data: view.subarray(1)
        }));
      } catch (_) {
        awaitingKey = true;
      }
    }
    processing = false;
  }

  ws.onmessage = (ev) => {
    if (gen !== generation) return;
    msgQueue.push(ev.data);
    drainMessages();
  };

  ws.onclose = () => {
    if (gen !== generation) return;
    setStatus('Reconnecting...', 'err');
    showHud();
    setTimeout(() => {
      if (gen === generation) start();
    }, 1000);
  };
}

start();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_rfc6455_accept_key() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn splits_annex_b_frames_with_double_aud_and_multi_slice() {
        let mut s = AnnexBSplitter::new();
        let mut stream = Vec::new();
        // Frame 1 (AMF style: AUD, AUD, SPS, PPS, IDR)
        stream.extend_from_slice(&[0, 0, 0, 1, 9, 0xF0]);
        stream.extend_from_slice(&[0, 0, 0, 1, 9, 0xF0]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x1F]);
        stream.extend_from_slice(&[0, 0, 1, 0x68, 0xEE]);
        stream.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x01]);
        // Frame 2 (libx264 multi-slice: AUD, P-slice, P-slice)
        stream.extend_from_slice(&[0, 0, 0, 1, 9, 0x30]);
        stream.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x01]);
        stream.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x02]);

        let mut frames = Vec::new();
        s.push(&stream, |codec, is_key, au| {
            frames.push((codec.map(str::to_string), is_key, au));
        });
        s.flush(|codec, is_key, au| {
            frames.push((codec.map(str::to_string), is_key, au));
        });

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.as_deref(), Some("avc1.4D401F"));
        assert!(frames[0].1);
        assert_eq!(frames[1].0.as_deref(), Some("avc1.4D401F"));
        assert!(!frames[1].1);
    }
}
