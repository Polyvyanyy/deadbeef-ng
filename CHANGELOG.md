# Changelog

## 1.0.0: Linux

- **Playback:** native PipeWire and ALSA, precise local transport controls, configurable PCM rack and ReplayGain, and native DSD/DoP paths that bypass PCM effects. Expanded native and runtime decoder routes include Opus, WavPack, MIDI with a SoundFont, and optional libopenmpt/libgme.
- **Files:** expanded CUE and chapter handling, multi-format tag and artwork editing, reviewed rename/move, multi-mode ReplayGain scanning, and WAV/RF64 plus external-encoder conversion presets.
- **Library and GTK:** playlist, queue, file-browser, layout, search, playback statistics, and portable-profile workflows. Title Formatting fields and CLI controls are expanded.
- **Desktop:** opt-in ShellExec, scrobbling, pause on screen lock, SNI tray actions and shortcut adapters. MPRIS and notifications can use cached album art; inline, open and export actions share the configured artwork search order.
- **Distribution:** Fedora RPM and Arch PKGBUILD recipes use the same locked, vendored offline inputs. Runtime FFmpeg is recommended or optional; it is not linked as a C library.

The [verification record](docs/release-status.md) distinguishes tested behavior from known gaps. Real audio hardware, compositor integrations, commercial scrobbling accounts, and every codec/profile are not implied by a successful headless suite. Windows is [deferred](docs/TODO-windows.md).

## 0.1.1 / 0.1.0

Initial Linux package and follow-up local X11, FLAC and DSF maintenance.
