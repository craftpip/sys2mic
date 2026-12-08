# 🎙️ sys2mic

**Play music, or the sound of any app you choose, through your microphone. Made for Linux with PipeWire.**

<p align="center">
  <img src="docs/screenshot.png" alt="sys2mic window in Selected apps mode, with Google Chrome and a music player ticked to go out on the mic" width="450">
</p>

sys2mic creates a virtual microphone called **System-to-Mic** on Linux machines running
**PipeWire**. It carries whatever your apps are playing (Spotify, YouTube in a browser, a video, a
soundboard) together with your real voice. Pick *System-to-Mic* as the input device in Discord,
Zoom, Google Meet, OBS, Steam or any game, and everyone on the other side hears your music *and* you.

- 🎯 **Pick exactly which apps go out.** Tick Spotify and your browser and only those are sent. Your game, notifications and everything else stay private.
- 🎵 **Play music to your friends.** Share a song in a voice chat without holding your phone up to the mic.
- 🎬 **Watch together.** Send a video's audio to a call.
- 🔊 **Soundboards and effects.** Anything an app plays can go out on your mic.
- 🎚️ **You stay in control.** Separate volume sliders keep the music under your voice.

---

## ✨ Features

| | |
|---|---|
| **Selected apps** | Tick only the apps you want on the mic (e.g. just Spotify, or one browser). The game you're talking in, Discord itself and system sounds stay out. Apps appear in the list as soon as they play and are remembered for next time. You can tick or untick them while it's running. |
| **All system audio** | Or send everything your desktop plays. |
| **Your voice included** | Your real microphone is mixed in, with its own volume slider. |
| **You still hear everything** | Your apps keep playing on your speakers or headphones as usual. Nothing is rerouted away from you. |
| **Live level meter** | Shows exactly how loud the virtual mic is. |
| **Listen** | Hear what others hear on another output (e.g. headphones), with an adjustable delay. |
| **Move recording apps** | Optionally moves apps that are recording (e.g. CS2, which has no mic picker) onto System-to-Mic while running, and back to your real mic when it stops. Your system default mic is never changed. |
| **Clean up after itself** | Everything it creates is temporary. Stopping it, or running `sys2mic --cleanup`, puts your audio setup back. |

## 🔧 How it works

sys2mic uses only standard PipeWire/PulseAudio modules. It installs no kernel modules or drivers and
doesn't need root.

```
 apps you picked ──pw-link──┐
   (or the whole output)    ├─ loopback (music volume) ─┐
                            │                           ├─> sys2mic_mix ─> 🎙️ "System-to-Mic"
 your real mic ─────────────┴─ loopback (mic volume) ───┘     (null sink)    (virtual source)
```

## 📦 Requirements

- Linux with **PipeWire** (with `pipewire-pulse`, which most current distros ship by default:
  Fedora, Ubuntu 22.10+, Debian 12, Arch, Pop!_OS and others). Plain PulseAudio also works, but
  only in *All system audio* mode. *Selected apps* needs PipeWire.
- Command-line tools:

  | Tools | Debian / Ubuntu | Fedora | Arch |
  |---|---|---|---|
  | `pactl`, `parec`, `pacat` | `pulseaudio-utils` | `pulseaudio-utils` | `libpulse` |
  | `pw-dump`, `pw-link` | `pipewire-bin` | `pipewire-utils` | `pipewire` |

- To build: [Rust](https://rustup.rs) 1.85 or newer.

## 🚀 Install

```sh
git clone https://github.com/craftpip/sys2mic.git
cd sys2mic
cargo build --release
install -Dm755 target/release/sys2mic ~/.local/bin/sys2mic
```

## 🎧 Usage

1. Run `sys2mic` and press **▶ Start**.
2. Choose **Selected apps** and tick the apps you want to share (an app appears once it plays
   sound, or you can add it by name), or choose **All system audio**.
3. In Discord, Zoom, OBS or your game, set the microphone to **System-to-Mic**.
4. Set the music and mic sliders until both sound right. Open **🎧 Listen to what's being sent** to check.

```sh
sys2mic            # open the window
sys2mic --start    # open the window and start routing right away
sys2mic --cleanup  # remove leftover sys2mic audio devices (e.g. after a crash)
```

Settings are saved to `~/.config/sys2mic/config.json`.

## 🩺 Troubleshooting

- **"System-to-Mic" doesn't appear in my app.** Press **Start** first, then restart the app or
  reopen its audio settings. Some apps only list devices when they start.
- **My app isn't in the list.** Start playing something in it first. Apps show up once they make sound.
- **Others hear an echo of the game or call.** Switch to **Selected apps** and leave those unticked.
- **Leftover devices after a crash.** Run `sys2mic --cleanup`.

## 🤝 Contributing

Issues and pull requests are welcome. If something doesn't work on your distro, open an issue and
include the output of `pactl info` and `pw-dump --version`.

## 📄 License

[MIT](LICENSE)
