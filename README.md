# DeaDBeeF-ng

A fast, modular Linux audio player written in Rust with a modern GNOME Adwaita GTK4 interface (plus a classic DeaDBeeF-style mode), native PipeWire and direct ALSA audio output, CUE sheets and chapters, DSD/SACD playback, PCM DSP rack, ReplayGain, media library, tag editor, and audio converter.

![DeaDBeeF-ng playing Pink Floyd — The Final Cut (DSD 5.6 MHz)](assets/screenshot.png)

> **Note:** DeaDBeeF-ng is a clean-room Rust implementation with built-in modules; it does not load legacy C plugins from the original DeaDBeeF player.

## Features

- **Modern Adwaita & Classic UI (GTK4)**
  - Clean GNOME Adwaita-styled interface with dark/light/auto color schemes, sidebar navigation, playlist banner, fixed-height bottom Now Playing bar with cover art, and collapsible Now Playing inspector.
  - One-click switching to Classic DeaDBeeF layout via the menu, Preferences, or `Ctrl+Shift+M`.
  - Live visualizations: waveform seekbar (with disk-cached peaks), spectrum analyzer, spectrogram, and level meters.
- **Audio Output & Signal Path**
  - Native **PipeWire** and direct **ALSA** backends (plus Null output for headless/testing), device profile switching, gapless playback, and a live Signal Path inspector.
- **Formats & Containers**
  - Built-in decoders for FLAC, MP3, Opus, Vorbis, AAC/MP4, WAV/RF64, AIFF, WavPack, ALAC, DSD (DSF/DFF & SACD ISO), MIDI (SoundFont), and archive/virtual filesystem (ZIP) playback.
  - Runtime fallback via system `ffmpeg`/`ffprobe` (no FFmpeg C library linked) for additional formats (APE, WMA, TTA, Musepack, DTS, etc.).
  - Optional `retro-codecs` feature (`libopenmpt` / `libgme`) for tracker and chiptune formats.
- **Library, Playlists & Metadata**
  - Multi-tab playlists with custom title formatting, grouping, search, smart playlists, playback queue manager, bookmarks, and playback history.
  - Media library browser (albums & folder/query presets) with background scanning and cover art resolution.
  - Embedded CUE sheets, external CUE sheets, chapter navigation, lyrics viewer, and batch Track Properties / front cover editor.
- **DSP, Analysis & Conversion**
  - 18-band graphic equalizer with curve view, configurable PCM DSP rack with named presets, resampler, ReplayGain scanner/protection, ABX blind listening test tool, and multi-format audio converter.
- **Desktop Integration & CLI**
  - MPRIS2, system tray (StatusNotifierItem), global hotkeys, desktop notifications, sleep inhibition, Last.fm/ListenBrainz scrobbling, portable profile mode, and full CLI/IPC control.
  - Optional `remote-api` feature for authenticated local WebSocket/HTTP remote control (disabled by default).

## Building from Source (Linux)

### Requirements

- Rust toolchain **1.82+** (edition 2021)
- Development packages: `gtk4`, `libpipewire-0.3`, `alsa`, `opus`, `wavpack`, `gcc`, `clang-devel`
- Optional runtime tools: `ffmpeg` / `ffprobe` (extra formats & conversion presets), `flac`, `lame`, `opus-tools`, `vorbis-tools`, `wavpack`
- Optional build features:
  - `retro-codecs`: requires `libopenmpt` and `libgme` development packages
  - `remote-api`: enables the optional local remote control API

#### Fedora

```sh
sudo dnf install cargo rust gcc clang-devel gtk4-devel pipewire-devel \
  alsa-lib-devel opus-devel wavpack-devel
```

#### Arch Linux

```sh
sudo pacman -S rust gcc clang gtk4 pipewire alsa-lib opus wavpack
```

### Build & Run

```sh
cargo fetch --locked
cargo build --workspace --release --offline --locked
./target/release/deadbeef-ng
```

To run the test suite (excluding live PipeWire hardware tests):

```sh
cargo test --workspace --offline --locked -- --skip live_pipewire
```

## CLI Examples

```sh
# Inspect available audio backends and devices
deadbeef-ng --probe-audio

# Enqueue a CUE album into a named playlist
deadbeef-ng --enqueue --playlist "Listening" -- album.cue

# Print formatted now-playing track info
deadbeef-ng --nowplaying --nowplaying-tf '%artist% - %title%'

# Run with an isolated portable configuration directory
deadbeef-ng --portable="$HOME/music-profile"

# Show all CLI flags
deadbeef-ng --help
```

## Packaging

Offline vendored packaging definitions are included for Fedora and Arch Linux.

### Prepare Release Archives

```sh
top="$PWD/target/rpm"
mkdir -p "$top/SOURCES" "$top/vendor-stage"
git archive --format=tar.gz --prefix=deadbeef-ng-1.0.0/ \
  -o "$top/SOURCES/deadbeef-ng-1.0.0.tar.gz" HEAD
cargo vendor --offline --locked --versioned-dirs "$top/vendor-stage/vendor" \
  > "$top/vendor-stage/vendor-config.toml"
tar -C "$top/vendor-stage" -cJf "$top/SOURCES/deadbeef-ng-1.0.0-vendor.tar.xz" vendor
```

### Fedora RPM

```sh
rpmbuild -ba --define "_topdir $top" packaging/fedora/deadbeef-ng.spec
```

Optional RPM switches: `--without ffmpeg`, `--with retro_codecs`, `--with remote_api`.

### Arch Linux (PKGBUILD)

Place both archives next to `packaging/arch/PKGBUILD`, update checksums with `updpkgsums`, and build with `makepkg`:

```sh
makepkg -s
```

Optional environment switches: `DEADBEEF_NG_RETRO_CODECS=1`, `DEADBEEF_NG_REMOTE_API=1`, `DEADBEEF_NG_WITHOUT_FFMPEG=1`.

## License

Dual-licensed under **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)), at your option.
