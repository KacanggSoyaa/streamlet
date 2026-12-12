# Streamlet

Mirror your Windows screen (and system sound) to another Windows PC on the same Wi-Fi. No server, no account — just ffmpeg.

## Run

1. Get `ffmpeg` / `ffplay` (e.g. `winget install Gyan.FFmpeg`) and either put `ffmpeg.exe` + `ffplay.exe` next to `streamlet.exe` or leave them on `PATH`.
2. `cargo run --release` (or run the exe) on **both** PCs.
3. On the PC you want to share: choose **Send**, pick screen/window, set a port (default 5000), press **Start Mirroring**. Allow the Windows Firewall prompt on private networks.
4. On the PC you want to watch: choose **Receive**, enter the sender IP shown on the sender, same port, press **Connect**.

## What it does

- Capture: whole desktop or one window (`gdigrab`) + optional system sound (WASAPI loopback)
- 30/60 fps, native/1080p/720p/480p (never upscales), 500–12000 kbps
- H.264 veryfast + zerolatency + AAC → MPEG-TS over TCP (LAN)
- Live log of ffmpeg/ffplay output; Stop/close kills the process

## Not included (on purpose)

RTMP/streaming, webcam, microphone, scenes, overlays, chat, recording, saved settings, auto-reconnect, remote control.

## Notes

- Windows only (`gdigrab`/WASAPI). Both PCs must be on the same network.
- Window capture needs the window visible (not minimized) and can stutter while it is being dragged.
- If system sound capture fails, check your ffmpeg has WASAPI (`ffmpeg -devices`) and confirm the default playback device is active. You can also test manually: `ffmpeg -f wasapi -loopback 1 -i default -t 2 -f null -`.
