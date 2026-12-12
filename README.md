# Streamlet

Screen or window → RTMP, in one small window. The light alternative to TikTok Live Studio:
no scenes, no overlays, no chat panel. ~500 lines of Rust, and ffmpeg does the encoding.

## Run

1. Get `ffmpeg.exe` (e.g. `winget install Gyan.FFmpeg`) and either put it next to
   `streamlet.exe` or leave it on `PATH`.
2. `cargo run --release`
3. In TikTok's live setup, copy the **server URL** and **stream key** into the two fields.
4. Pick whole screen or a window, press **Go Live**.

## What it does

- Capture: whole desktop or one window (`gdigrab`)
- 30/60 fps, native/1080p/720p/480p (never upscales), 500–12000 kbps
- H.264 veryfast + zerolatency → FLV → your RTMP URL + key
- Live log of ffmpeg output; the stream is killed when you press Stop or close the window

## Not included (on purpose)

Webcam, microphone, scenes, overlays, chat, recording, saved settings, auto-reconnect.

## Note

Windows only: `gdigrab` is a Windows capture device. Window capture still needs the window
visible (not minimized) and can stutter while it is being dragged.
