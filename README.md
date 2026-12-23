<div align="center">

<img src="assets/deadbeef-ng.svg" width="96" height="96" alt="DeaDBeeF-ng logo" />

<h1>DeaDBeeF-ng</h1>

<p><strong>A fast, modular Linux audio player written in Rust with a modern GNOME Adwaita GTK4 interface.</strong></p>

<p>
  <img src="assets/badges/rust.svg" width="96" height="22" alt="Rust 1.82+" />
  <img src="assets/badges/gtk4.svg" width="142" height="22" alt="UI: GTK4 / Adwaita" />
  <img src="assets/badges/audio.svg" width="166" height="22" alt="Audio: PipeWire / ALSA" />
  <img src="assets/badges/license.svg" width="180" height="22" alt="License: MIT / Apache-2.0" />
</p>

<p>
  <a href="#features">Features</a> ·
  <a href="#supported-formats">Supported Formats</a> ·
  <a href="#building-from-source">Building</a> ·
  <a href="#command-line-interface">CLI</a> ·
  <a href="#packaging">Packaging</a> ·
  <a href="#license">License</a>
</p>

<img src="assets/screenshot.png" alt="DeaDBeeF-ng playing Pink Floyd — The Final Cut (DSD 5.6 MHz)" />

<p><em>Modern Adwaita interface playing Pink Floyd — The Final Cut (1-bit DSD, 5.6 MHz) with playlist sidebar and Now Playing inspector.</em></p>

<img src="assets/screenshot-library.png" alt="DeaDBeeF-ng Music Library album grid playing Pink Floyd — The Dark Side Of The Moon (DSD 5.6 MHz)" />

<p><em>Music Library album grid with collapsed sidebar, headerbar view switcher, scalable cover art thumbnails, and live DSD playback bar.</em></p>

<img src="assets/screenshot-led-matrix.png" alt="DeaDBeeF-ng LED Matrix / VFD theme playing Pink Floyd — The Dark Side Of The Moon (DSD 5.6 MHz)" />

<p><em>Optional tactile LED Matrix / VFD hardware theme (selectable in Preferences → Appearance) with recessed dot-matrix glass, glowing phosphor indicators, and discrete LED volume &amp; EQ displays.</em></p>

</div>

> [!NOTE]
> **DeaDBeeF-ng** is a clean-room Rust implementation with built-in modules. It is inspired by the classic DeaDBeeF workflow, but does not load legacy C plugins from the original player.

---

## Features

### Interface & Visualizations
- **Modern GNOME Adwaita UI (GTK4)** — adaptive dark, light, and system themes; selectable **DeaDBeeF**, **GNOME**, and tactile **LED Matrix / VFD** palettes with custom accent colors; collapsible navigation sidebar; playlist header banner; fixed-height Now Playing bar with cover art; and a collapsible Now Playing & Signal Path inspector.
- **Classic Mode** — switch to a traditional DeaDBeeF-style layout at any time via the menu, Preferences, or `Ctrl+Shift+M`.
- **Live Visualizations** — waveform seekbar with disk-cached peaks, spectrum analyzer, spectrogram, and stereo level meters.

### Audio Engine & DSP
- **Native Linux Output** — PipeWire and direct ALSA backends (plus Null output for headless/testing), device & profile switching, gapless playback, and a live **Signal Path** viewer.
- **PCM DSP & Analysis** — 18-band graphic equalizer with curve editor, configurable PCM DSP rack with named presets, high-quality resampler, ReplayGain scanner & clipping protection, and a built-in **ABX** blind listening test tool.
- **Audio Converter** — batch transcoding with configurable presets and tag preservation.

### Library, Playlists & Metadata
- **Power-User Playlists** — multi-tab playlists, custom title formatting, track grouping, instant search, smart playlists, playback queue manager, bookmarks, and Last Played history.
- **Media Library** — album and folder/query views with background scanning and cover art resolution.
- **CUE Sheets & Tagging** — external and embedded CUE sheets, chapter navigation, lyrics view, and batch Track Properties / front cover editing.

### Desktop Integration & Automation
- **Linux Desktop** — MPRIS2 media controls, system tray (StatusNotifierItem), global hotkeys, desktop notifications, sleep inhibition, and Last.fm / ListenBrainz scrobbling.
- **CLI & Portable Mode** — full IPC command-line control and self-contained `--portable` profiles.
- **Optional Remote API** — authenticated local WebSocket/HTTP remote control behind the opt-in `remote-api` Cargo feature (disabled by default).

---

## Supported Formats

| Category | Support |
| --- | --- |
| **Lossless PCM** | FLAC, WAV / RF64, AIFF, WavPack, ALAC |
| **High-Resolution DSD** | DSF, DFF, SACD ISO |
| **Lossy** | MP3, Opus, Ogg Vorbis, AAC / MP4 |
| **CUE & Archives** | External & embedded CUE sheets, chapters, ZIP virtual filesystem |
| **MIDI** | SoundFont (`.sf2`) playback |
| **FFmpeg Fallback** | Optional runtime fallback via system `ffmpeg` / `ffprobe` (APE, WMA, TTA, Musepack, DTS, etc. — no FFmpeg C library linked) |
| **Tracker & Chiptune** | Optional `retro-codecs` feature (`libopenmpt` / `libgme`) |

---

## Building from Source

### Requirements

- **Rust** `1.82+` (edition 2021)
- **System libraries:** `gtk4`, `libadwaita` (`>= 1.6`), `libpipewire-0.3`, `alsa`, `opus`, `wavpack`, `gcc`, `clang-devel`
- **Optional runtime tools:** `ffmpeg` / `ffprobe` (extra formats & converter presets), `flac`, `lame`, `opus-tools`, `vorbis-tools`, `wavpack`

#### Install Dependencies

**Fedora**

```sh
sudo dnf install cargo rust gcc clang-devel gtk4-devel libadwaita-devel pipewire-devel \
  alsa-lib-devel opus-devel wavpack-devel
```

**Arch Linux**

```sh
sudo pacman -S rust gcc clang gtk4 libadwaita pipewire alsa-lib opus wavpack
```

### Build & Run

```sh
cargo fetch --locked
cargo build --workspace --release --offline --locked
./target/release/deadbeef-ng
```

### Optional Cargo Features

| Feature | Description | Extra Dependencies |
| --- | --- | --- |
| `retro-codecs` | Tracker & chiptune module decoders | `libopenmpt`, `libgme` dev packages |
| `remote-api` | Authenticated local WebSocket/HTTP remote control | None |

<details>
<summary><strong>Running the test suite</strong></summary>

Run all workspace tests offline (excluding live PipeWire hardware tests):

```sh
cargo test --workspace --offline --locked -- --skip live_pipewire
```

</details>

---

## Command-Line Interface

```sh
# Inspect available audio backends and output devices
deadbeef-ng --probe-audio

# Enqueue a CUE album into a named playlist
deadbeef-ng --enqueue --playlist "Listening" -- album.cue

# Print formatted now-playing metadata
deadbeef-ng --nowplaying --nowplaying-tf '%artist% - %title%'

# Run with an isolated portable configuration directory
deadbeef-ng --portable="$HOME/music-profile"

# Show all available options
deadbeef-ng --help
```

---

## Packaging

Offline vendored packaging recipes are included for **Fedora** (`packaging/fedora/deadbeef-ng.spec`) and **Arch Linux** (`packaging/arch/PKGBUILD`).

<details>
<summary><strong>Fedora RPM &amp; Arch PKGBUILD build instructions</strong></summary>

#### 1. Prepare Release & Vendor Archives

```sh
top="$PWD/target/rpm"
mkdir -p "$top/SOURCES" "$top/vendor-stage"
git archive --format=tar.gz --prefix=deadbeef-ng-1.0.2/ \
  -o "$top/SOURCES/deadbeef-ng-1.0.2.tar.gz" HEAD
cargo vendor --offline --locked --versioned-dirs "$top/vendor-stage/vendor" \
  > "$top/vendor-stage/vendor-config.toml"
tar -C "$top/vendor-stage" -cJf "$top/SOURCES/deadbeef-ng-1.0.2-vendor.tar.xz" vendor
```

#### 2. Build Fedora RPM

```sh
rpmbuild -ba --define "_topdir $top" packaging/fedora/deadbeef-ng.spec
```

Optional switches: `--without ffmpeg`, `--with retro_codecs`, `--with remote_api`.

#### 3. Build Arch Linux Package

Place both archives next to `packaging/arch/PKGBUILD`, update checksums with `updpkgsums`, and run:

```sh
makepkg -s
```

Optional environment switches: `DEADBEEF_NG_RETRO_CODECS=1`, `DEADBEEF_NG_REMOTE_API=1`, `DEADBEEF_NG_WITHOUT_FFMPEG=1`.

</details>

---

<details>
<summary><strong>Workspace Architecture</strong></summary>

| Crate | Role |
| --- | --- |
| `ddb-app` / `ddb-cli` | Application entry point, CLI flags, IPC control |
| `ddb-gtk4` | Modern Adwaita & Classic GTK4 user interface |
| `ddb-core` / `ddb-audio` | Playback engine, gapless pipeline, sample format routing |
| `ddb-decoders` / `ddb-dsd` / `ddb-cue` | Built-in decoders, DSD/SACD support, CUE sheet parser |
| `ddb-dsp` / `ddb-rg` / `ddb-converter` | 18-band EQ, PCM DSP rack, ReplayGain, audio converter |
| `ddb-output-pipewire` / `ddb-output-alsa` / `ddb-output-null` | Audio output backends |
| `ddb-playlist` / `ddb-medialib` / `ddb-tags` / `ddb-vfs` | Playlists, media library, metadata tags, virtual filesystem |
| `ddb-desktop` / `ddb-plugin-api` | MPRIS2, tray, notifications, scrobbling, internal module API |

</details>

---

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)**, at your option.

> Album cover artwork and artist/album titles shown in the screenshots belong to their respective copyright holders, are displayed solely to demonstrate the user interface, and are not covered by this project's MIT/Apache-2.0 license.
