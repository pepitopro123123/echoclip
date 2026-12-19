# Echo

**A free, open-source game clipping app for Windows and Linux - a lighter Medal / ShadowPlay alternative.** Echo keeps the last few minutes of your game in a replay buffer. Press one key and that moment becomes a clip, ready to trim, caption and share with a link that plays in Discord. The same library, editor and share links on both systems. No ads, no account needed.

Website and downloads: **https://echoclip.link**

![Echo's clip library: clips sorted by game, with folders, favourites and cloud backup](cloud/site/screenshots/library.png)

## Why Echo

- **Light**: a native app written in Rust with [Slint](https://slint.dev), no Electron and no web view. ~81 MB of memory while it records in the background and about 1% CPU on gaming PCs with their own graphics card (players' PCs, 30 days; about 3-4% on built-in graphics).
- **GPU recording**: records with your graphics card's encoder (NVIDIA, AMD or Intel), so games keep running smoothly. On Linux it uses gpu-screen-recorder and works on Wayland.
- **Share links**: share a link that plays inside Discord (Echo Cloud, 5 GB free), or copy a clip straight into a chat, automatically shrunk to Discord's upload limit.
- **Auto-clips**: off until you switch them on. Counter-Strike 2, Dota 2, Rocket League, Minecraft (Java), Steam achievements, RuneScape: Dragonwilds, War Thunder, Rust, PUBG: Battlegrounds, Fortnite, Rainbow Six Siege and Steam timeline markers save a clip by themselves on kills, goals and other big moments. Echo uses what the game reports itself and never reads its memory or screen.
- **Echo Clip It**: say "Echo clip it" or "Echo clip that" in your mic and Echo saves a clip, like pressing your clip key - handy in VR or when every key is taken. Off until you switch it on; the small speech model (~45 MB) is downloaded the first time.
- **Admin games on Windows**: a game that runs as administrator hides its keys from other apps. Echo restarts itself with admin rights when needed (Windows asks once) and stays in the tray, so your clip keys keep working.
- **Editor built in**: trim, add text and captions, combine clips into a montage, make GIFs.
- **Profile and Community, if you want them**: a public profile page with the clips you pin and your own look, and a [Community page](https://echoclip.link/clips) with follows and comments. Nothing is public until you choose it for a clip.
- **Your storage**: back up to Echo Cloud, Google Drive, MEGA, pCloud, Filen, your own WebDAV / SFTP / S3 server or a NAS.
- **Sound tracks**: seven tracks - the mix, desktop, game, voice chat, browser, music and your mic each on their own, so you can turn one down afterwards.
- **Coming from another app?** Imports clips from Medal, Outplayed and SteelSeries Moments with their dates.
- **No ads, no tracking**: clips stay on your PC unless you connect a cloud or share them. The one automatic connection is the update check: the version, your system type and a few anonymous performance numbers about Echo itself, with no ID and nothing about your files or games. You can turn the numbers off in *Settings → App Settings*. Details: [privacy policy](https://echoclip.link/privacy).

## Download

Get the newest version from **https://echoclip.link**. Installed copies update themselves.

- Windows 10/11: `Echo-Setup.exe` or the portable zip, both signed with a Certum open-source code-signing certificate. The certificate is still new, so if SmartScreen warns, click *More info → Run anyway*.
- Linux: `Echo-x86_64.AppImage` (needs `gpu-screen-recorder` and `ffmpeg` from your distribution), a Flatpak, or `Echo-linux-x86_64.tar.gz`. Tested on Fedora / Nobara with KDE (Wayland).

## Build it yourself

**Windows**

```
setup.cmd     (once: installs Rust, the MSVC build tools, ffmpeg and libmpv-2.dll, the video player)
build.cmd     (builds and starts prototype-native\EchoProto.exe)
```

**Linux**

```
bash build.sh && ./Echo
```

`build.sh` installs what it needs on Fedora / Nobara (Rust, mpv-libs and the ALSA, D-Bus, fontconfig and xkbcommon development packages). On Ubuntu see `ci/public-build.yml` (job `linux`) for the exact list. More about the app itself: [prototype-native/README.md](prototype-native/README.md).

Builds you make yourself have version `0.1.0` and never update themselves.

## Project layout

| Folder | What's in it |
|---|---|
| `prototype-native/` | The app: window, library, player, editor, settings (Rust + Slint + libmpv) |
| `src-tauri/src/` | The recorder, hotkeys and cloud sync (Rust; only the folder's name is left from the old Tauri app) |
| `cloud/` | Echo Cloud: the server (Cloudflare Worker) and the echoclip.link website |
| `ci/` | The GitHub Actions build recipes (`public-build.yml` builds every release in this repository) |

## How releases are built

Every file on echoclip.link and every automatic update is built by GitHub Actions in this repository from the code you see here (`.github/workflows/build.yml`). What changed in each version: [CHANGELOG.md](CHANGELOG.md).

## Packaging Echo

Packagers are welcome: if you'd like Echo in your distro's repository (AUR, COPR, a PPA, Nix…), go ahead, and open an issue if you need anything changed on our side. Useful to know:

- Every release on this repository's [Releases page](https://github.com/Resister0/echoclip/releases) has `Echo-x86_64.AppImage` and `Echo-linux-x86_64.tar.gz` (a plain binary). The version number is in `ci/version.txt`.
- At runtime Echo needs libmpv, `gpu-screen-recorder`, `ffmpeg`/`ffprobe`, `pactl`/`parec` (PulseAudio or PipeWire-Pulse) and `wl-clipboard`; `rclone` is used for cloud backups.
- The built-in updater only runs inside the AppImage or the Windows installer, so a packaged build never replaces itself.
- `flatpak/` has a Flatpak manifest for local builds.

## Licence

Echo is free software: you can redistribute it and/or modify it under the terms of the **GNU General Public License, version 3 or (at your option) any later version**. See [LICENSE](LICENSE).

Copyright (C) 2026 Resister0 ([@Resister0](https://github.com/Resister0)).

Echo uses or downloads these tools, each under its own licence: [FFmpeg](https://ffmpeg.org) (GPL), [rclone](https://rclone.org) (MIT), [gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/about/) (GPL-3.0, Linux), [whisper.cpp](https://github.com/ggerganov/whisper.cpp) (MIT, auto captions and Echo Clip It), [RNNoise](https://github.com/xiph/rnnoise) (BSD, noise removal), [Slint](https://slint.dev) (GPL-3.0), [mpv](https://mpv.io) (GPL).

## Contact

Bugs and ideas: open an issue here, or email support@echoclip.link.
