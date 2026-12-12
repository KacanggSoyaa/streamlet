//! System-audio capture: WASAPI loopback of the default playback device,
//! streamed as raw f32le/48k/stereo into ffmpeg's stdin.

use std::io::Write;
use std::process::ChildStdin;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use wasapi::{
    initialize_mta, AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, SampleType,
    StreamMode, WasapiError, WaveFormat,
};

pub const RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
/// ffmpeg input options matching what we write to its stdin.
pub const FFMPEG_INPUT: [&str; 7] = ["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"];

/// Runs on its own thread: opens the loopback client, reports readiness through
/// `ready`, waits for ffmpeg's stdin, then pumps audio until the write fails.
pub fn run(
    ready: Sender<Result<(), String>>,
    stdin_rx: Receiver<ChildStdin>,
    log: Arc<Mutex<Vec<String>>>,
) {
    let (client, capture, event, device) = match init() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let Ok(mut stdin) = stdin_rx.recv() else {
        return;
    };
    // Start only now, so no audio is queued in the pipe before ffmpeg begins.
    if client.start_stream().is_err() {
        return;
    }
    note(&log, format!("System sound: capturing \"{device}\""));
    // Ends when ffmpeg stops reading (broken pipe).
    if let Err(e) = pump_stdin(&capture, &event, &mut stdin) {
        note(&log, format!("System sound stopped: {e}"));
    }
    let _ = client.stop_stream();
}

/// Runs on its own thread: captures loopback audio and emits raw 48 kHz stereo
/// `i16le` PCM chunks into `on_pcm` until `on_pcm` returns `false`.
pub fn run_pcm<F>(
    ready: Sender<Result<(), String>>,
    log: Arc<Mutex<Vec<String>>>,
    mut on_pcm: F,
) where
    F: FnMut(Vec<u8>) -> bool,
{
    let (client, capture, event, device) = match init() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    if client.start_stream().is_err() {
        return;
    }
    note(&log, format!("System sound (low-latency PCM): capturing \"{device}\""));
    let mut queue = std::collections::VecDeque::new();
    loop {
        match event.wait_for_event(200) {
            Ok(()) => {}
            Err(WasapiError::EventTimeout) => {
                // Keep alive check when silent by sending an empty check or continuing.
                if !on_pcm(Vec::new()) {
                    break;
                }
                continue;
            }
            Err(e) => {
                note(&log, format!("System sound stopped: {e}"));
                break;
            }
        }
        loop {
            match capture.get_next_packet_size() {
                Ok(Some(n)) if n > 0 => {
                    if capture.read_from_device_to_deque(&mut queue).is_err() {
                        let _ = client.stop_stream();
                        return;
                    }
                    let f32_bytes = queue.make_contiguous();
                    let pcm_i16 = f32le_to_i16le(f32_bytes);
                    queue.clear();
                    if !pcm_i16.is_empty() && !on_pcm(pcm_i16) {
                        let _ = client.stop_stream();
                        return;
                    }
                }
                Ok(_) => break,
                Err(_) => {
                    let _ = client.stop_stream();
                    return;
                }
            }
        }
    }
    let _ = client.stop_stream();
}

pub fn f32le_to_i16le(f32_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(f32_bytes.len() / 2);
    for chunk in f32_bytes.chunks_exact(4) {
        let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        let q = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

fn note(log: &Mutex<Vec<String>>, msg: String) {
    let mut log = log.lock().unwrap();
    log.push(msg);
    if log.len() > crate::stream::MAX_LOG_LINES {
        log.remove(0);
    }
}

fn init() -> Result<(AudioClient, AudioCaptureClient, wasapi::Handle, String), String> {
    initialize_mta()
        .ok()
        .map_err(|e| format!("COM: {e}"))?;
    let device = DeviceEnumerator::new()
        .and_then(|e| e.get_default_device(Direction::Render))
        .and_then(|d| d.get_friendlyname())
        .unwrap_or_else(|_| "default playback device".into());
    let mut client = AudioClient::new_default_device_client(Direction::Render)
        .map_err(|e| format!("default playback device: {e}"))?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CHANNELS, None);
    let (period, _min) = client.get_device_period().map_err(|e| e.to_string())?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: period,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|e| format!("loopback: {e}"))?;
    let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
    let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
    Ok((client, capture, event, device))
}

fn pump_stdin(
    capture: &AudioCaptureClient,
    event: &wasapi::Handle,
    stdin: &mut ChildStdin,
) -> std::io::Result<()> {
    use std::time::Instant;
    let mut queue = std::collections::VecDeque::new();
    // One second of digital silence, written in slices of the exact length needed.
    let silence = vec![0u8; RATE * CHANNELS * 4];
    let frame_bytes = CHANNELS * 4;
    let mut last_write = Instant::now();
    loop {
        // A timeout just means "no audio yet" (nothing playing / a quiet gap);
        // treating it as fatal would kill capture for the rest of the session.
        match event.wait_for_event(200) {
            Ok(()) => {}
            Err(WasapiError::EventTimeout) => {
                // Pad exactly the silence that passed, so audio timestamps keep
                // matching the video instead of drifting on every quiet gap.
                let mut frames = (last_write.elapsed().as_secs_f64() * RATE as f64) as usize;
                while frames > 0 {
                    let n = frames.min(RATE);
                    stdin.write_all(&silence[..n * frame_bytes])?;
                    frames -= n;
                }
                stdin.flush()?;
                last_write = Instant::now();
                continue;
            }
            Err(e) => return Err(std::io::Error::other(e.to_string())),
        }
        loop {
            match capture.get_next_packet_size() {
                Ok(Some(n)) if n > 0 => {
                    if capture.read_from_device_to_deque(&mut queue).is_err() {
                        return Ok(());
                    }
                    let (a, b) = queue.as_slices();
                    stdin.write_all(a)?;
                    stdin.write_all(b)?;
                    stdin.flush()?;
                    queue.clear();
                    last_write = Instant::now();
                }
                Ok(_) => break,
                Err(_) => return Ok(()),
            }
        }
    }
}

/// Opens the loopback device and captures for `limit`. Returns raw f32le bytes.
#[cfg(test)]
pub fn capture_for(limit: std::time::Duration) -> Result<Vec<u8>, String> {
    let (client, capture, event, _device) = init()?;
    client.start_stream().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    let started = std::time::Instant::now();
    while started.elapsed() < limit {
        match event.wait_for_event(500) {
            Ok(()) => {}
            Err(WasapiError::EventTimeout) => continue,
            Err(e) => return Err(e.to_string()),
        }
        loop {
            match capture.get_next_packet_size() {
                Ok(Some(n)) if n > 0 => {
                    capture
                        .read_from_device_to_deque(&mut queue)
                        .map_err(|e| e.to_string())?;
                    out.extend(queue.drain(..));
                }
                Ok(_) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    let _ = client.stop_stream();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captures 2s of system audio to %TEMP%\loopback.raw. Also guards the bug where a
    /// quiet second (wait timeout) permanently killed the capture thread.
    /// Skips (passes) when the machine has no playback device.
    #[test]
    fn loopback_streams_audio() {
        let started = std::time::Instant::now();
        let data = match capture_for(std::time::Duration::from_secs(2)) {
            Ok(d) => d,
            Err(e) if e.contains("timed out") => panic!("capture died on silence: {e}"),
            Err(e) => {
                println!("skipped, no audio device: {e}");
                return;
            }
        };
        let elapsed = started.elapsed();
        let _ = std::fs::write(std::env::temp_dir().join("loopback.raw"), &data);
        println!("captured {} bytes in {elapsed:?}", data.len());
        assert!(elapsed.as_secs() >= 2, "capture aborted after {elapsed:?}");
    }

    #[test]
    fn converts_f32le_to_i16le() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&0.5f32.to_le_bytes());
        raw.extend_from_slice(&(-1.5f32).to_le_bytes());
        raw.extend_from_slice(&f32::NAN.to_le_bytes());
        let out = f32le_to_i16le(&raw);
        assert_eq!(out.len(), 6);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 16384);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), -32767);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), 0);
    }
}
