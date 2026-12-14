//! Audio capture: WASAPI loopback of the default playback device and/or the
//! default microphone, mixed into one raw f32le/48k/stereo stream for ffmpeg.

use std::collections::VecDeque;
use std::io::Write;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use wasapi::{
    initialize_mta, AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, SampleType,
    StreamMode, WasapiError, WaveFormat,
};

pub const RATE: usize = 48_000;
pub const CHANNELS: usize = 2;
/// ffmpeg input options matching what we write to its stdin.
pub const FFMPEG_INPUT: [&str; 7] = ["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"];

/// One stereo f32 frame, in bytes.
const FRAME_BYTES: usize = CHANNELS * 4;
/// How far a source may run ahead (or behind) before it is trimmed: 500 ms.
const MAX_BACKLOG_FRAMES: usize = RATE / 2;
/// How often the loop wakes at most. The real fix for the microphone is the
/// 100 ms ring below: a late tick (the Windows timer is ~15.6 ms) must not
/// overflow the device buffer, or audio is silently cut.
/// shortcut: polling instead of waiting on both devices, revisit if idle CPU matters.
const WAIT_MS: u32 = 20;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Source {
    System,
    /// Microphone by friendly name; `None` means the Windows default input.
    Mic(Option<String>),
    Both(Option<String>),
}

impl Source {
    fn system(&self) -> bool {
        matches!(self, Self::System | Self::Both(_))
    }

    fn mic(&self) -> bool {
        matches!(self, Self::Mic(_) | Self::Both(_))
    }

    fn mic_name(&self) -> Option<&str> {
        match self {
            Self::Mic(name) | Self::Both(name) => name.as_deref(),
            Self::System => None,
        }
    }
}

/// The loudest a source can be boosted. Past 200% the mix only clips more.
pub const MAX_GAIN: f32 = 2.0;

/// How loud each captured source is mixed in, shared with the UI so the sliders
/// take effect while a stream is running. 1.0 is unchanged; 0.0 is muted.
pub struct Volumes {
    system: AtomicU32,
    mic: AtomicU32,
}

impl Volumes {
    pub fn new(system: f32, mic: f32) -> Self {
        Self {
            system: AtomicU32::new(gain_bits(system)),
            mic: AtomicU32::new(gain_bits(mic)),
        }
    }

    pub fn system(&self) -> f32 {
        f32::from_bits(self.system.load(Ordering::Relaxed))
    }

    pub fn mic(&self) -> f32 {
        f32::from_bits(self.mic.load(Ordering::Relaxed))
    }

    pub fn set_system(&self, gain: f32) {
        self.system.store(gain_bits(gain), Ordering::Relaxed);
    }

    pub fn set_mic(&self, gain: f32) {
        self.mic.store(gain_bits(gain), Ordering::Relaxed);
    }
}

impl Default for Volumes {
    fn default() -> Self {
        Self::new(1.0, 1.0)
    }
}

/// Keeps a slider or a saved value inside the range the mixer can use.
fn gain_bits(gain: f32) -> u32 {
    let gain = if gain.is_finite() {
        gain.clamp(0.0, MAX_GAIN)
    } else {
        1.0
    };
    gain.to_bits()
}

/// Friendly names of the devices Windows can capture from (microphones, line-in,
/// virtual cables), for the device picker.
pub fn input_names() -> Vec<String> {
    if initialize_mta().is_err() {
        return Vec::new();
    }
    let Ok(collection) = DeviceEnumerator::new()
        .and_then(|e| e.get_device_collection(Direction::Capture))
    else {
        return Vec::new();
    };
    (&collection)
        .into_iter()
        .filter_map(|d| d.ok()?.get_friendlyname().ok())
        .collect()
}

/// Pick the list entry to start on: a real microphone, not a virtual device.
/// Virtual ones (a phone-as-webcam app, a virtual cable) often send nothing but
/// digital silence, and Windows may well list one as the default input.
pub fn preferred_input(names: &[String]) -> Option<String> {
    const VIRTUAL: [&str; 5] = ["virtual", "ivcam", "cable", "voicemeeter", "vb-audio"];
    names
        .iter()
        .find(|n| {
            let n = n.to_lowercase();
            !VIRTUAL.iter().any(|v| n.contains(v))
        })
        .cloned()
}

/// One WASAPI device opened for capture (the speaker via loopback, or a mic).
struct Tap {
    client: AudioClient,
    capture: AudioCaptureClient,
    event: wasapi::Handle,
    name: String,
    /// True for the microphone tap, which picks the mic gain from `Volumes`.
    mic: bool,
    /// Mic taps only: detects a device that only ever sends digital silence.
    watch: Option<MicWatch>,
}

/// A microphone that is muted, or a virtual device (e.g. a phone-as-webcam app)
/// with nothing behind it, sends exact zeros forever. That looks identical to
/// "the receiver can't hear me", so it is worth saying out loud.
struct MicWatch {
    silent_frames: u64,
    warned: bool,
}

/// 5 s of unbroken digital silence before warning.
const MIC_SILENT_FRAMES: u64 = 5 * RATE as u64;

impl MicWatch {
    fn new() -> Self {
        Self {
            silent_frames: 0,
            warned: false,
        }
    }

    /// Feeds one mixed block; true the first time the mic has been silent for
    /// long enough. A real mic always has a noise floor, so zeros mean no signal.
    fn observe(&mut self, peak: f32, frames: usize) -> bool {
        if peak > 0.0 {
            self.silent_frames = 0;
            return false;
        }
        self.silent_frames += frames as u64;
        if self.warned || self.silent_frames < MIC_SILENT_FRAMES {
            return false;
        }
        self.warned = true;
        true
    }
}

impl Tap {
    fn open(loopback: bool, mic_name: Option<&str>) -> Result<Self, String> {
        initialize_mta().ok().map_err(|e| format!("COM: {e}"))?;
        // A microphone is opened as a capture device; system sound is the
        // playback device opened in capture mode, which is what loopback means.
        let dir = if loopback { Direction::Render } else { Direction::Capture };
        let label = if loopback { "default playback device" } else { "microphone" };
        let (mut client, name) = match mic_name {
            Some(wanted) => {
                let device = DeviceEnumerator::new()
                    .and_then(|e| e.get_device_collection(dir))
                    .and_then(|c| c.get_device_with_name(wanted))
                    .map_err(|e| format!("{wanted}: {e}"))?;
                let client = device
                    .get_iaudioclient()
                    .map_err(|e| format!("{wanted}: {e}"))?;
                (client, wanted.to_string())
            }
            None => {
                let name = DeviceEnumerator::new()
                    .and_then(|e| e.get_default_device(dir))
                    .and_then(|d| d.get_friendlyname())
                    .unwrap_or_else(|_| label.into());
                let client =
                    AudioClient::new_default_device_client(dir).map_err(|e| format!("{label}: {e}"))?;
                (client, name)
            }
        };
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CHANNELS, None);
        let (period, _min) = client.get_device_period().map_err(|e| e.to_string())?;
        // A 100 ms ring instead of one period: a late tick (the Windows timer is
        // ~15.6 ms) must not overflow the device buffer, which silently cut ~20%
        // of the microphone signal. The loop still drains on every tick, so this
        // costs no latency, only headroom.
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: period.saturating_mul(10),
        };
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(|e| format!("{label}: {e}"))?;
        let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
        let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            capture,
            event,
            name,
            mic: !loopback,
            watch: if loopback { None } else { Some(MicWatch::new()) },
        })
    }

    /// Moves everything the device has produced so far into `queue`.
    fn drain(&self, queue: &mut VecDeque<u8>) {
        loop {
            match self.capture.get_next_packet_size() {
                Ok(Some(n)) if n > 0 => {
                    if self.capture.read_from_device_to_deque(queue).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
}

/// The open devices plus their backlog. Output is paced by the wall clock, not
/// by either device, so a quiet speaker cannot mute a talking microphone (and
/// vice versa) and the audio keeps matching the video clock.
pub struct Mixer {
    taps: Vec<Tap>,
    queues: Vec<VecDeque<u8>>,
    volumes: Arc<Volumes>,
    last_write: Instant,
    warning: Option<String>,
}

impl Mixer {
    pub fn open(source: &Source, volumes: Arc<Volumes>) -> Result<Self, String> {
        let mut taps = Vec::new();
        if source.system() {
            taps.push(Tap::open(true, None)?);
        }
        if source.mic() {
            taps.push(Tap::open(false, source.mic_name())?);
        }
        Ok(Self {
            queues: taps.iter().map(|_| VecDeque::new()).collect(),
            taps,
            volumes,
            last_write: Instant::now(),
            warning: None,
        })
    }

    /// Returns a one-time warning (e.g. a microphone that never sends audio) for
    /// the caller to put in the log.
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    pub fn start(&self) {
        for tap in &self.taps {
            let _ = tap.client.start_stream();
        }
    }

    pub fn stop(&self) {
        for tap in &self.taps {
            let _ = tap.client.stop_stream();
        }
    }

    pub fn names(&self) -> String {
        self.taps
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
            .join(" + ")
    }

    /// Waits briefly, then returns the next block of mixed f32le bytes. Empty
    /// when less than one frame of wall-clock time has passed.
    pub fn next(&mut self) -> Result<Vec<u8>, String> {
        // Wait on the last tap: when a microphone is present it is the last one
        // and it always produces packets, so the loop keeps the cadence of a
        // live device. The speaker's loopback goes silent with nothing playing,
        // and waiting on it made every tick fall back to the Windows timer
        // (~31 ms), which overflowed the microphone's ring buffer and cut audio.
        if let Some(tap) = self.taps.last() {
            match tap.event.wait_for_event(WAIT_MS) {
                Ok(()) | Err(WasapiError::EventTimeout) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        for (tap, queue) in self.taps.iter().zip(self.queues.iter_mut()) {
            tap.drain(queue);
        }
        let frames = (self.last_write.elapsed().as_secs_f64() * RATE as f64) as usize;
        if frames == 0 {
            return Ok(Vec::new());
        }
        self.last_write = Instant::now();

        let mut out = vec![0u8; frames * FRAME_BYTES];
        for (tap, queue) in self.taps.iter_mut().zip(self.queues.iter_mut()) {
            // A device whose clock runs fast piles up audio; drop the oldest so
            // it cannot drift ahead of the other source and the video.
            while queue.len() / FRAME_BYTES > frames + MAX_BACKLOG_FRAMES {
                queue.drain(..FRAME_BYTES);
            }
            let gain = if tap.mic {
                self.volumes.mic()
            } else {
                self.volumes.system()
            };
            let peak = mix_into(&mut out, queue, gain);
            if let Some(watch) = tap.watch.as_mut() {
                if watch.observe(peak, frames) {
                    self.warning = Some(format!(
                        "Microphone \"{}\" has been silent for 5 s - pick another device in Send, or check that it is not muted in Windows.",
                        tap.name
                    ));
                }
            }
        }
        Ok(out)
    }
}

/// Adds one source's f32le samples into `out` (scaled by `gain`, then clamped),
/// and consumes them. Missing samples count as silence, so a short source never
/// mutes the block. Returns the source's loudest sample before gain, for silence
/// detection (a deliberately lowered volume must not look like a dead mic).
fn mix_into(out: &mut [u8], queue: &mut VecDeque<u8>, gain: f32) -> f32 {
    let samples = (out.len() / FRAME_BYTES) * CHANNELS;
    let src = queue.make_contiguous();
    let n = samples.min(src.len() / 4);
    let mut peak = 0f32;
    for i in 0..n {
        let at = i * 4;
        let a = f32::from_le_bytes([out[at], out[at + 1], out[at + 2], out[at + 3]]);
        let b = f32::from_le_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]);
        if b.is_finite() {
            peak = peak.max(b.abs());
            let sum = (a + b * gain).clamp(-1.0, 1.0);
            out[at..at + 4].copy_from_slice(&sum.to_le_bytes());
        }
    }
    queue.drain(..n * 4);
    peak
}

/// Runs on its own thread: opens the devices, reports readiness through `ready`,
/// waits for ffmpeg's stdin, then pumps mixed audio until the write fails.
pub fn run(
    ready: Sender<Result<(), String>>,
    stdin_rx: Receiver<ChildStdin>,
    log: Arc<Mutex<Vec<String>>>,
    source: Source,
    volumes: Arc<Volumes>,
) {
    let mut mixer = match Mixer::open(&source, volumes) {
        Ok(m) => m,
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
    mixer.start();
    note(&log, format!("Audio: capturing \"{}\"", mixer.names()));
    loop {
        if let Some(w) = mixer.take_warning() {
            note(&log, w);
        }
        let block = match mixer.next() {
            Ok(b) => b,
            Err(e) => {
                note(&log, format!("Audio stopped: {e}"));
                break;
            }
        };
        // Ends when ffmpeg stops reading (broken pipe).
        if !block.is_empty() && (stdin.write_all(&block).and_then(|_| stdin.flush())).is_err() {
            break;
        }
    }
    mixer.stop();
}

/// Runs on its own thread: mixes audio and emits raw 48 kHz stereo `i16le` PCM
/// chunks into `on_pcm` until `on_pcm` returns `false` (empty = keepalive).
pub fn run_pcm<F>(
    ready: Sender<Result<(), String>>,
    log: Arc<Mutex<Vec<String>>>,
    source: Source,
    volumes: Arc<Volumes>,
    mut on_pcm: F,
) where
    F: FnMut(Vec<u8>) -> bool,
{
    let mut mixer = match Mixer::open(&source, volumes) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    mixer.start();
    note(&log, format!("Audio (low-latency PCM): capturing \"{}\"", mixer.names()));
    loop {
        if let Some(w) = mixer.take_warning() {
            note(&log, w);
        }
        match mixer.next() {
            Ok(b) if b.is_empty() => {
                if !on_pcm(Vec::new()) {
                    break;
                }
            }
            Ok(b) => {
                if !on_pcm(f32le_to_i16le(&b)) {
                    break;
                }
            }
            Err(e) => {
                note(&log, format!("Audio stopped: {e}"));
                break;
            }
        }
    }
    mixer.stop();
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

/// Opens the system-sound device and captures for `limit`. Returns raw f32le bytes.
#[cfg(test)]
pub fn capture_for(limit: std::time::Duration) -> Result<Vec<u8>, String> {
    let mut mixer = Mixer::open(&Source::System, Arc::new(Volumes::default()))?;
    mixer.start();
    let mut out = Vec::new();
    let started = Instant::now();
    while started.elapsed() < limit {
        out.extend(mixer.next()?);
    }
    mixer.stop();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn as_f32(bytes: &[u8]) -> Vec<f32> {
        bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    /// Both sources add, a short source pads with silence (so it cannot mute the
    /// other), and the sum clips instead of wrapping around.
    #[test]
    fn mixes_and_clamps_two_sources() {
        // Frames 0-1 carry system sound; the mic only covers frame 0.
        let mut out = frames(&[0.5, 0.5, 0.5, 0.5, 0.1, 0.1, 0.1, 0.1]);
        let mut mic = VecDeque::from(frames(&[0.25, -0.5, 0.9, 0.9]));
        assert_eq!(mix_into(&mut out, &mut mic, 1.0), 0.9);

        let v = as_f32(&out);
        assert_eq!(v[0], 0.75);
        assert_eq!(v[1], 0.0);
        assert_eq!(v[2], 1.0); // 0.5 + 0.9 clipped
        assert_eq!(v[3], 1.0);
        // Mic ran out: the rest stays system-only instead of going silent.
        assert_eq!(&v[4..], &[0.1, 0.1, 0.1, 0.1]);
        assert!(mic.is_empty(), "source samples are consumed");
    }

    #[test]
    fn non_finite_samples_do_not_poison_the_mix() {
        let mut out = frames(&[0.5, 0.5]);
        let mut mic = VecDeque::from(frames(&[f32::NAN, f32::INFINITY]));
        mix_into(&mut out, &mut mic, 1.0);
        assert_eq!(as_f32(&out), vec![0.5, 0.5]);
    }

    /// Each source is scaled by its own gain, and the peak used for the silent-mic
    /// warning is measured before gain (so muting the slider is not "no signal").
    #[test]
    fn volume_scales_a_source_without_hiding_its_peak() {
        let mut out = frames(&[0.1, -0.1, 0.2, -0.2]);
        let mut mic = VecDeque::from(frames(&[0.4, -0.4]));
        assert_eq!(mix_into(&mut out, &mut mic, 0.5), 0.4);

        let v = as_f32(&out);
        assert_eq!(v[0], 0.3);
        assert_eq!(v[1], -0.3);
        assert_eq!(&v[2..], &[0.2, -0.2]);
    }

    /// Sliders are clamped to a usable range and shared values can change live.
    #[test]
    fn volumes_clamp_and_update() {
        let volumes = Volumes::new(5.0, -1.0);
        assert_eq!(volumes.system(), MAX_GAIN);
        assert_eq!(volumes.mic(), 0.0);

        volumes.set_system(0.5);
        volumes.set_mic(f32::NAN);
        assert_eq!(volumes.system(), 0.5);
        assert_eq!(volumes.mic(), 1.0);
    }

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

    /// Opens the default microphone and mixes for 2 s. Needs a mic; skips (passes)
    /// when there is none.
    #[test]
    #[ignore = "needs a microphone; run with: cargo test microphone_streams -- --ignored --nocapture"]
    fn microphone_streams_audio() {
        let names = input_names();
        println!("capture devices: {names:?}");
        let mut mixer = match Mixer::open(
            &Source::Mic(names.first().cloned()),
            Arc::new(Volumes::default()),
        ) {
            Ok(m) => m,
            Err(e) => {
                println!("skipped, no microphone: {e}");
                return;
            }
        };
        mixer.start();
        let started = std::time::Instant::now();
        let mut written = 0;
        while started.elapsed() < std::time::Duration::from_secs(2) {
            written += mixer.next().map(|b| b.len()).unwrap_or(0);
        }
        mixer.stop();
        println!("microphone \"{}\": {written} bytes", mixer.names());
        assert!(written > 0, "mic path produced no audio");
    }

    #[test]
    fn picks_a_real_mic_over_a_virtual_one() {
        let list = vec![
            "Microphone (e2eSoft iVCam)".to_string(),
            "Microphone (Realtek(R) Audio)".to_string(),
        ];
        assert_eq!(
            preferred_input(&list).as_deref(),
            Some("Microphone (Realtek(R) Audio)")
        );
        assert_eq!(preferred_input(&["Mic (USB)".into()]).as_deref(), Some("Mic (USB)"));
        assert_eq!(preferred_input(&[]), None);
    }

    /// A mic that only ever sends zeros (muted, or a virtual device) is called
    /// out once; any real sample resets the clock, and it never repeats.
    #[test]
    fn silent_microphone_warns_once() {
        let mut watch = MicWatch::new();
        let block = RATE / 50; // 20 ms
        for _ in 0..249 {
            assert!(!watch.observe(0.0, block));
        }
        assert!(watch.observe(0.0, block), "5 s of zeros should warn");
        assert!(!watch.observe(0.0, block), "warns only once");

        let mut watch = MicWatch::new();
        for _ in 0..250 {
            watch.observe(0.0, block);
        }
        assert!(!watch.observe(0.0001, block), "a real sample is not silence");
        for _ in 0..249 {
            assert!(!watch.observe(0.0, block), "the clock restarted");
        }
    }

    /// Plays a tone through the speakers, captures it through the microphone and
    /// checks the mix for the long zero runs a starved device leaves behind (the
    /// bug was ~7 ms of silence per 31 ms block). Needs speakers + a mic whose
    /// name contains "Realtek"; ignored because it needs both.
    #[test]
    #[ignore = "needs speakers and a Realtek microphone"]
    fn mic_output_has_no_dropouts() {
        use std::process::{Command, Stdio};

        let Some(mic) = input_names().into_iter().find(|n| n.contains("Realtek")) else {
            println!("skipped, no Realtek microphone");
            return;
        };
        let dir = std::env::temp_dir().join("streamlet-mix");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("tone.wav");
        let made = Command::new("ffmpeg")
            .args([
                "-y", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                "sine=frequency=1000:duration=6", "-af", "volume=0.3", "-c:a", "pcm_s16le",
            ])
            .arg(&wav)
            .status()
            .expect("generate tone");
        assert!(made.success());
        let mut player = Command::new("ffplay")
            .args(["-nodisp", "-autoexit", "-loglevel", "quiet"])
            .arg(&wav)
            .stdin(Stdio::null())
            .spawn()
            .expect("play tone");
        std::thread::sleep(std::time::Duration::from_millis(700));

        let mut mixer = Mixer::open(&Source::Mic(Some(mic)), Arc::new(Volumes::default())).unwrap();
        mixer.start();
        let started = Instant::now();
        let mut frames = 0usize;
        let mut zeros = 0usize;
        let mut run = 0usize;
        let mut longest = 0usize;
        while started.elapsed() < std::time::Duration::from_secs(3) {
            let Ok(block) = mixer.next() else { break };
            frames += block.len() / FRAME_BYTES;
            for c in block.chunks_exact(4) {
                let s = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                if s == 0.0 {
                    zeros += 1;
                    run += 1;
                    longest = longest.max(run);
                } else {
                    run = 0;
                }
            }
        }
        mixer.stop();
        let _ = player.kill();
        println!(
            "{frames} frames, {zeros} zero samples ({:.2}%), longest zero run {longest} frames",
            zeros as f64 * 100.0 / (frames * CHANNELS) as f64
        );
        assert!(frames > 0, "no audio captured");
        // 200 frames is 4 ms; the starved version left runs of several hundred.
        assert!(longest < 200, "audio drops out: {longest} silent frames in a row");
    }

    /// The mixer can wake as late as ~31 ms (the Windows timer). A device ring
    /// shorter than that silently drops everything produced in between, which is
    /// what garbled the microphone: it was one 10 ms period.
    #[test]
    #[ignore = "needs an audio device"]
    fn device_ring_survives_a_late_tick() {
        for loopback in [true, false] {
            let tap = Tap::open(loopback, None).unwrap();
            let frames = tap.client.get_buffer_size().unwrap() as usize;
            let ms = frames * 1000 / RATE;
            println!("\"{}\": {frames} frames (~{ms} ms)", tap.name);
            assert!(ms >= 50, "\"{}\": ring only holds {ms} ms", tap.name);
        }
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
