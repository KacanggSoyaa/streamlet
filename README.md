# Streamlet

Mirror your Windows screen (and system sound) to another Windows PC or an Android phone/tablet over Wi-Fi, Ethernet, or a USB cable. No server, no account — just ffmpeg.

## Run

1. Get `ffmpeg` / `ffplay` (e.g. `winget install Gyan.FFmpeg`) and either put `ffmpeg.exe` + `ffplay.exe` next to `streamlet.exe` or leave them on `PATH`.
2. **PC to PC (Wi-Fi / Ethernet / USB Tethering):**
   - On the PC you want to share: choose **Send**, pick screen/window, choose **Wi-Fi / LAN / Cable PC**, set a port (default 5000), press **Start Mirroring**. Allow the Windows Firewall prompt on private networks.
   - On the PC you want to watch: choose **Receive**, enter the sender IP shown on the sender, same port, press **Connect**.
   - Fastest picture: pick **Low latency (UDP)** on both PCs instead. Press **Connect** on the receiver first, then enter the receiver's IP on the sender. UDP never queues, so the lag stays fixed; a lost packet costs one brief glitch instead of a delay that keeps growing.
3. **PC to Android phone/tablet (USB Cable):**
   - **Option A — USB Debugging (`adb reverse`, no Wi-Fi/tethering needed):** Install Android Platform Tools (`adb.exe` next to `streamlet.exe`, on `PATH`, or in `%LOCALAPPDATA%\Android\Sdk\platform-tools`), enable USB Debugging on your phone/tablet, choose **USB Cable (Android)**, select your device, and press **Start Mirroring**. Streamlet sets up `adb reverse` and can auto-open `http://127.0.0.1:5000` in your phone's browser (or open `http://127.0.0.1:5000/stream.mp4` in VLC/mpv).
   - **Option B — USB Tethering (no `adb` needed):** Turn on **USB tethering** in Android settings, choose **USB Cable (Android)**, press **Start Mirroring**, and open the displayed `http://<pc-ip>:5000` URL in your phone's browser (or `.../stream.mp4` in VLC/mpv).

## What it does

- Capture: whole desktop or one window (`gdigrab`) + optional system sound (built-in WASAPI loopback, no extra driver) and/or the microphone, mixed into the same audio track, with separate system/microphone level sliders (0–200%, adjustable live)
- 30/60 fps, native/1080p/720p/480p (never upscales), 500–12000 kbps
- PC-to-PC: H.264 veryfast + zerolatency + AAC → MPEG-TS over TCP (LAN / Ethernet / USB tethering)
- PC-to-PC low latency: same encode → MPEG-TS over UDP with a 0.5 s keyframe interval and repeated SPS/PPS, so the receiver shows the picture immediately and its lag does not grow when Wi-Fi drops packets
- PC-to-Android USB: H.264 main + zerolatency + AAC → fragmented MP4 over embedded HTTP/MSE viewer (`adb reverse` or USB tethering)
- Live log of ffmpeg/ffplay output; Stop/close kills the process and cleans up `adb reverse` tunnels

## Not included (on purpose)

RTMP/streaming, webcam, scenes, overlays, chat, recording, saved settings, auto-reconnect, remote control.

## Notes

- Windows only. Both PCs must be on the same network.
- Window capture needs the window visible (not minimized) and can stutter while it is being dragged.
- System sound is captured natively from the default playback device; if it fails, check that a playback device is active and that the app is allowed to use it (Windows sound settings).
- The microphone list is what Windows exposes under Settings → Sound → Input. The picker starts on a real capture device (a virtual one such as a phone-as-webcam app or a virtual cable is skipped, since those often send only silence) and you can switch to any listed device (USB mic, headset, virtual cable). Use the **Audio levels** sliders to set system sound and microphone independently (0% mutes, 100% is unchanged, up to 200% boosts); they also work while mirroring is running. If speech is drowned out or the mix clips, lower the loud source there (or in Windows sound settings); headphones on the sender also stop the mic from picking up the speakers.
- If the receiver hears system sound but no microphone, the selected input is probably a virtual device (a phone-as-webcam app, a virtual cable) that sends digital silence, or it is muted. Windows still shows the app "using the microphone" in that case. The log warns after 5 s of total silence; pick the real device in the dropdown.
- True zero lag over Wi-Fi is not possible: capture, encode, transmit, decode and display cost roughly 50–100 ms together. Low latency (UDP) keeps the total near that floor; Reliable (TCP) can drift to seconds on a congested link because TCP retransmits and queues instead of dropping.
