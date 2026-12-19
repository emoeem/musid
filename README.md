<h1>
  <img alt="" src="resources/icons/hicolor/512x512/apps/app.rufin.rufin.png" width="40" height="40" align="absmiddle">&nbsp;Musid
</h1>
<p>
  <a href="https://github.com/emoeem/rufin/releases"><img alt="Release" src="https://img.shields.io/github/v/release/emoeem/rufin?label=release"></a>
  <a href="LICENSE"><img alt="License: GPL-3.0+" src="https://img.shields.io/badge/license-GPL--3.0%2B-blue.svg"></a>
</p>

**Musid** is [Rufin](https://github.com/rufin-app/rufin) with streaming built in. One aggregated source plays
NetEase Cloud Music (网易云音乐), QQ Music (QQ音乐), KuGou (酷狗音乐), KuWo (酷我音乐), Migu (咪咕音乐), Bilibili,
Jamendo and YouTube Music next to your local folders, network shares and Jellyfin, Navidrome/OpenSubsonic,
Plex or Emby servers. It adds daily **Charts** (排行榜), a **Playlist Square** (歌单广场), QR and cookie sign-in,
and **LX Music custom sources** (洛雪音乐音源).

Musid is a fork of Rufin by screwy, maintained by emoeem. Everything the base player does is described below.

<p align="center">
  <a href="https://github.com/emoeem/rufin/releases">Releases</a> · <a href="#installation">Installation</a> · <a href="https://rufin.app/docs">Rufin documentation</a> · <a href="UPSTREAM.md">Upstream relationship</a>
</p>

![Musid](resources/screenshots/Rufin_full.png)

## 📂 Sources

| Source | Favorites, ratings and playlists | Metadata editing | Also |
|---|---|---|---|
| <img src="resources/icons/hicolor/symbolic/apps/app.rufin.rufin-symbolic.svg" width="20" height="20" align="absmiddle" alt="">&nbsp;&nbsp;**Local folders** | Kept by Rufin; ratings can also be written to the files | Written to the files | Folders are watched for changes |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.webdav.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**WebDAV / Nextcloud** | Kept by Rufin; ratings can also be written to the files | Written to the files | No mount needed |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.smb.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**SMB / Samba** | Kept by Rufin; ratings can also be written to the files | Written to the files | No mount needed, share discovery |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.jellyfin.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**Jellyfin** | On the server | Over the server API | Instant Mix, live library updates |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.emby.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**Emby** | On the server; ratings kept by Rufin | Over the server API | Instant Mix, live library updates |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.navidrome.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**Navidrome** / <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.opensubsonic.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**OpenSubsonic** | On the server | Through matched local files | Radio, public share links |
| <img src="resources/icons/hicolor/64x64/apps/app.rufin.rufin.source.plex.png" width="18" height="18" align="absmiddle" alt="">&nbsp;&nbsp;**Plex** | On the server; favorites kept by Rufin | Over the server API | Recommendations, Plex Companion, Home profiles |

Downloaded tracks, and tracks of a server matched to local folders, play from disk while activity still goes to the server. You can also configure a local and public adress for a server.

## 🎵 Playback

- **Recommendations**: Configurable recommendation engine powered by ListenBrainz for queue and track radios
- **Queue**: Auto DJ keeps it filled recommendations, skip unavailable tracks automatically, sleep timer
- **Transitions**: true gapless playback or equal-power crossfade, with an optional fade on play/pause
- **Loudness**: ReplayGain and EBU R128 normalization with true-peak analysis; results can be written to tags
- **Sound**: graphic (10, 18 or 31 bands) and parametric equalizer with saved presets per device and AutoEQ/APO import, crossfeed, playback speed and pitch
- **Radio**: Select a configured radio station or add one yourself, artwork and lyrics are resolved best-effort, with synced lyrics for [LISTEN.moe](https://listen.moe/)
- **Output**: audio device selection, multichannel output and Dolby/DTS bitstream passthrough, casting to UPnP and Chromecast
- **Formats**: broad codec support [^codecs], and CUE sheets as separate playable tracks

## 🎧 Rooms

- Listen together: create a room and invite people with a link
- Everyone can controls songs, and contribute to the queue
- Each listener plays their own copy of a song, from whichever source they have it in; a song someone doesn't have sits out for them
- No account: every room has a new identity, its invite stops working when the room ends
- Connections between devices are end-to-end encrypted ([Iroh](https://www.iroh.computer/)) and go directly where possible; a relay the host chooses helps devices find each other, and a room carries only its queue and timing, never music

## ✨ Rufin Connect

- Syncs sources, credentials, playlists, favorites, pins, preferences and listening history between your devices; queues, downloads and local paths stay per device
- Continue playback where another device left off, or control what another device is playing
- Stream your local music library to another device
- Devices pair with emoji verification (like Matrix); connections between them are end-to-end encrypted ([Iroh](https://www.iroh.computer/)) and go directly where possible, and a relay you choose helps devices find each other; an encrypted sync folder (local, WebDAV or SMB) covers devices that are never online together

## 📚 Library

- **Browsing**: a customizable Home, Folders, Genres, Moods, History and pins; details pages for tracks, albums and artists
- **Search**: Search within a route or globally, that you can also configure it to search songs by their lyrics
- **Playlists**: mix tracks from different sources, organize playlists in folders, import and export M3U, PLS and XSPF
- **Smart playlists**: rules on metadata, mood/BPM and play/skip history, with custom sorting and limits
- **Recommendations**: track, album, artist, playlist and genre radios from the server or a local fallback
- **Downloads**: manual or through automatic rules, with optional transcoding; downloaded music stays playable offline
- **Metadata**: tag and artwork editor with batch editing, MusicBrainz and AcoustID lookup with on-device fingerprint calculations; missing artwork and lyrics are fetched automatically
- **Lyrics**: synced and word-by-word lyrics with karaoke mode, Furigana/Romaji, translations, online search, editable text and offset; saved to your source as embedded tags or `.lrc` files
- **Activity**: favorites, ratings and listening history; a listening overview you can export as an image, and history as Last.fm/ListenBrainz compatible `.csv`
- **Sharing**: Share server links of your tracks, or share the song or selected lyrics as an elagant card for social media on Android
- **Backups**: granular import/export including credentials; scheduled and password-protected backups
- **Files**: open audio files and playlists as the default player, from the CLI with `rufin track.mp4`, or by dragging them into the window

## 🧩 Integrations

- **Scrobbling**: Last.fm, Libre.fm, ListenBrainz, and self-hosted servers with offline storage and automatic retries; Discord Rich Presence
- **System**: media controls (MPRIS with lyrics on Linux), tray icon, running in the background; credentials are kept in the system keyring
- **Private mode**: temporarily pauses external activity
- **Controller**: control playback, browse the library, manage sources and playlists from a browser or the HTTP API, with token authentication or a Quick Connect code approved from a signed-in device; signed-in browsers can be removed one by one; playback stays on the device running Rufin. It also runs without the desktop interface:
```bash
export RUFIN_API_TOKEN="your_token"
rufin --headless --listen
```

## 🖥️ Interface

- **Desktop**: adaptive layout with extra mini player, fullscreen player with visualizer and lyrics, themes including custom ones, and an extensive keyboard shortcuts catalog.
- **Android**: built with Jetpack Compose, is also reliable in multiple layouts beyond the regular vertical screen: landscape mode, foldables, tablets, and TVs. Android Auto browses, searches and plays your library, with the queue.

# Screenshots

| | |
|:---:|:---:|
| ![Home](resources/screenshots/Rufin.png) | ![Artist details](resources/screenshots/artist_detail.png) |
| **Home** | **Artist details** |
| ![Artists](resources/screenshots/artists.png) | ![Compact sidebar](resources/screenshots/compact_sidebar.png) |
| **Artists** | **Compact sidebar** |
| ![Radio](resources/screenshots/radio.png) | ![Fullscreen player](resources/screenshots/fullscreen_player.png) |
| **Radio** | **Fullscreen player** |
| ![Custom theme](resources/screenshots/custom_theme.png) | ![Smart playlists](resources/screenshots/smart_playlists.png) |
| **Custom theme** | **Smart playlists** |
| ![Playlist settings](resources/screenshots/playlist_settings.png) | ![Metadata editor](resources/screenshots/edit_metadata.png) |
| **Playlist settings** | **Metadata editor** |
| ![Metadata lookup](resources/screenshots/edit_metadata_lookup.png) | ![Artwork editor](resources/screenshots/edit_metadata_artwork.png) |
| **Metadata lookup** | **Artwork editor** |
| ![Lyrics editor](resources/screenshots/edit_metadata_lyrics.png) | ![Preferences](resources/screenshots/settings.png) |
| **Lyrics editor** | **Preferences** |
| ![Auto DJ](resources/screenshots/auto_dj.png) | ![Equalizer](resources/screenshots/equalizer_settings.png) |
| **Auto DJ** | **Equalizer** |

# Installation

The packages are on [Musid's releases](https://github.com/emoeem/rufin/releases), each with its
`SHA256SUMS`. A new Musid release is announced in the app; it is installed by downloading its package.

## Linux

Musid needs GTK 4.20, libadwaita 1.9 and GStreamer 1.26 or newer. The packages are built on Ubuntu
26.04, Fedora 44 and Arch, and install wherever these are at least as new.

| Distribution | Package | Install |
|---|---|---|
| Debian 13, Ubuntu 26.04 and newer | `musid_<version>-1_amd64.deb` | `sudo apt install ./musid_<version>-1_amd64.deb` |
| Fedora 44 and newer | `musid-<version>-1.fc44.x86_64.rpm` | `sudo dnf install ./musid-<version>-1.fc44.x86_64.rpm` |
| Arch Linux | `musid-<version>-1-x86_64.pkg.tar.zst` | `sudo pacman -U ./musid-<version>-1-x86_64.pkg.tar.zst` |
| Any distribution with glibc 2.43 or newer | `Musid-<version>-x86_64.AppImage` | `chmod +x Musid-<version>-x86_64.AppImage && ./Musid-<version>-x86_64.AppImage` |

Every package installs the executable as both `rufin` and `musid`. The AppImage carries its own libraries
and GStreamer plugins, and uses the system's graphics drivers and sound server.

## Windows

`Musid-<version>-setup.exe` installs Musid for the current user into `%LOCALAPPDATA%\Programs\Rufin`,
with a Start Menu entry named Musid.

## macOS

`Musid-macos-arm64.dmg` is for Apple silicon and `Musid-macos-x86_64.dmg` for Intel Macs, on macOS 15
or newer. Open the image and drag **Musid** to Applications.

Musid is not notarized, so macOS refuses to start it the first time. Clear the quarantine attribute once:

```bash
xattr -rd com.apple.quarantine /Applications/Musid.app
```

## LX Music custom sources

In **Preferences → Integrations → LX Music Sources**, paste a script URL, pick a local `.js` file, or
import the scripts VoiceFox keeps. Each script can be switched, reloaded, reordered or removed. Musid
runs the scripts with [Node.js](https://nodejs.org) 20 or newer, which has to be installed separately
and be on `PATH`.

## Android

The Android app is not part of Musid's releases. It is built from this repository as described under
[Building locally](#building-locally).

## Building locally

<p>
  <a href="Cargo.toml"><img alt="Rust 1.96+" src="https://img.shields.io/badge/rust-1.96%2B-f74c00?logo=rust"></a>
  <a href="https://gstreamer.freedesktop.org/"><img alt="GStreamer 1.26+" src="https://img.shields.io/badge/GStreamer-1.26%2B-3584E4?logo=gstreamer&amp;logoColor=white&amp;labelColor=2E3436"></a>
</p>

Start by cloning the repository. You can build Rufin natively or use our Linux development container if you want to keep dependencies outside of your system and have Docker or Podman available.

```bash
git clone --branch musid-dli https://github.com/emoeem/rufin.git
cd rufin
```

### Development container

```bash
just container setup
just build
```

This makes just commands go through the container development. If you want to build natively instead after running this one, use `just container disable`.

### Native build

Building Rufin requires Rust 1.96 or newer, CMake 3.25 or newer, Ninja,
pkg-config, GTK 4.20 or newer, libadwaita 1.9 or newer, and GStreamer 1.26 or
newer. Packaging and translation checks additionally require `msgfmt` from gettext.

**Arch Linux:**

```bash
sudo pacman -S --needed \
  base-devel rust cargo cmake ninja just pkgconf gettext gtk4 libadwaita \
  gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
  gst-plugins-ugly gst-libav
```

**Debian Linux:**
Forky (Testing) is currently required to get GTK 4.20 or newer. Trixie (Stable) only has 4.18.

```bash
sudo apt install --no-install-recommends \
    rustc cargo cmake ninja-build pkgconf just gettext \
    libglib2.0-dev libgtk-4-dev libadwaita-1-dev gstreamer1.0-tools \
    gstreamer1.0-plugins-bad libgstreamer1.0-dev \
    libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev
```

**Fedora:**

```bash
sudo dnf install \
  rust cargo cmake ninja-build just pkgconf-pkg-config gettext gtk4-devel \
  libadwaita-devel gstreamer1-devel gstreamer1-plugins-base-devel \
  gstreamer1-plugins-base gstreamer1-plugins-good \
  gstreamer1-plugins-bad-free gstreamer1-plugins-bad-free-extras \
  gstreamer1-plugins-ugly-free gstreamer1-plugin-libav
```

For additional codecs, install the matching GStreamer plugins.

**Windows:** Windows builds run natively in the MSYS2 UCRT64 environment. From its Windows
UCRT64 terminal, use MSYS2's `pacman.exe` to install the build and packaging
dependencies:

```bash
ucrt=mingw-w64-ucrt-x86_64
pacman -S --needed base-devel git \
  "$ucrt"-{adwaita-icon-theme,cmake,gdk-pixbuf2,gettext-runtime,gettext-tools} \
  "$ucrt"-{gst-libav,gst-plugins-bad,gst-plugins-base,gst-plugins-good} \
  "$ucrt"-{gst-plugins-ugly,gstreamer,gtk4,hicolor-icon-theme,libadwaita} \
  "$ucrt"-{just,ninja,nsis,perl,pkgconf,rust,shared-mime-info,toolchain,wavpack}
```

**macOS:**

```bash
brew install \
  rust cmake just pkgconf gettext gtk4 libadwaita gstreamer chromaprint \
  librsvg game-music-emu libnice-gstreamer libopenmpt libsoup meson ninja openssl@3 wavpack
```

**Building:** After you installed dependencies for your operating system, you can build and run:

```bash
just build
just debug
```

Local builds are shown as `Rufin (Development)` and use the isolated `Rufin.Devel` application
identity. The first macOS `just debug` or
`just build` automatically creates the persistent local `Rufin Development` signing identity on macOS. The first signing operation may ask for access to the certificate's private
key; **Always Allow** should keep this one-time.

On macOS, `just build` creates `.local/artifacts/Rufin.Devel.dmg` for installation and
platform behavior testing.
On Windows, `just build` creates the isolated versioned
`.local/artifacts/Rufin.Devel-*-setup.exe` installer.

Testing, Nix, and container controls are documented in
[CONTRIBUTING.md](CONTRIBUTING.md#development-environment).

# Troubleshooting

Open **Troubleshooting** from the main menu, enable **Debug logging**, reproduce the problem, then click `Save`. Crash logs also appear here on
the next launch. Logs have secrets and absolute folder paths redacted, but you may still want to review the logs before sharing them.

Or you can just run Rufin from the terminal:

```bash
flatpak run --env=RUST_LOG=debug app.rufin.rufin 2>&1 # for flatpak
```

```bash
RUST_LOG=debug rufin # for native packages
```

```bash
just debug  # for local build
```

## Uninstallation

You can remove Rufin with your package manager, use the uninstaller included with the Windows
`.exe` (which can also delete the cache), or delete `Rufin.app` from Applications if you installed the macOS `.dmg`.

To delete all of Rufin’s local data, remove its directories for your operating system:

- Linux and FreeBSD [(planned):](https://github.com/rufin-app/rufin/issues/811#issuecomment-5471657038) `~/.cache/rufin` and `~/.local/share/rufin`
- Flatpak: `~/.var/app/app.rufin.rufin/`
- macOS: `~/Library/Caches/app.rufin.rufin` and `~/Library/Application Support/app.rufin.rufin`
- Windows: `%APPDATA%\Rufin` and `%LOCALAPPDATA%\Rufin`

# Contributing

To contribute code, please see [CONTRIBUTING.md](CONTRIBUTING.md).

## Translations

You can also contribute by translating the app on [Weblate](https://hosted.weblate.org/projects/rufin/app/). Musid's own strings are translated in `locales/` of this repository, and its Chinese catalog is complete.

[![Translation status](https://hosted.weblate.org/widgets/rufin/-/multi-auto.svg)](https://hosted.weblate.org/engage/rufin/?utm_source=widget)

# Credits

Built with [GTK 4](https://www.gtk.org/), [libadwaita](https://gitlab.gnome.org/GNOME/libadwaita/), [gtk-rs](https://gtk-rs.org/) and [GStreamer](https://gstreamer.freedesktop.org/)

Rufin is greatly influenced by [Feishin](https://github.com/jeffvli/feishin), and a lot of design decisions are directly borrowed; as much we can achieve natively.

Player backend design and Smart Playlists are inspired from [Strawberry](https://github.com/strawberrymusicplayer/strawberry) (fork of [Clementine](https://github.com/clementine-player/Clementine)).

Icon is designed by [Commenter25](https://commenter.cc) and it is licensed under CC-BY-SA-3.0.

## Translation credits

<img alt="Translators of Rufin by language" src="https://raw.githubusercontent.com/rufin-app/rufin/credits/translators.svg">

## Donations

If you would like to contribute financially, you can do so on [Github](https://github.com/sponsors/screwys) or [buymeacoffee](https://buymeacoffee.com/screwy).

I would like to thank everyone who has made a donation:

<img alt="GitHub sponsors of Rufin" src="https://raw.githubusercontent.com/rufin-app/rufin/credits/sponsors.svg">

# License

[LICENSE](LICENSE)

[^codecs]:AAC and ALAC (including M4A/MP4), AIFF and WAV, APE, FLAC, TTA and WavPack, MP1/MP2/MP3 and Musepack, Ogg Vorbis/Opus/Speex, MKA and audio-only WebM, WMA/ASF, DSD, tracker modules such as MOD/XM/IT/S3M/MPTM, and emulated game music such as NSF/VGM. All supported packages have the required plugins. You may need additional GStreamer plugins if you are building Rufin natively; after installing them, restart Rufin and Resync the local library to retry rejected files.
