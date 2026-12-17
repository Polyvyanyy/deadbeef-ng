# Linux 1.0.0 release status

## Batch 1: integrated, not the final release

The workspace version is still 0.1.1. The batch added Linux system-codec
bindings, a runtime FFmpeg bridge, expanded PCM DSP and playback controls,
multiformat tag/ReplayGain/converter services, and their GTK4 entry points.

Code through `3ca5f60` passed the Fedora 45 batch gate:

- `cargo build --workspace --offline --locked`
- The built binary answered `--version` with `deadbeef-rs 0.1.1`.
- `cargo test --workspace --offline --locked -- --skip live_pipewire`:
  964 passed, 0 failed, 36 ignored, and 1 explicitly filtered.
- The Fedora offline notice preflight recorded 221 of 221 notices; the Arch
  PKGBUILD passed Bash syntax validation. These are not package builds.

The default gate does not prove coverage of the ignored external-codec
fixtures, live audio hardware, Wayland or X11 workflows, or the complete
release checklist. The release Xvfb smoke, clippy gate, and RPM/Arch release
checks remain due in Batch 3.

### Known remaining work and verification

- **A–B repeat:** the core stores epoch-scoped points and requests the loop
  seek; the PCM producer/callback does not yet prove an exact, uninterrupted
  B-to-A boundary. Do not count the seamless requirement as complete.
- **Crossfade:** a bounded PCM overlap is implemented, with CUE, same-album
  gapless, incompatible-format and DSD/DoP exclusions. The next stream can
  still reopen the output; uninterrupted device handoff is not verified.
- **FFmpeg and Opus seek:** the bridge and native Opus use exact
  decode/discard positioning rather than the planned fast FFmpeg `-ss`
  plus final sample trim. Long-file seek latency is still open.
- **Codec corpus:** native WavPack PCM opens regular local files; optional
  `.wvc` correction is a sibling of that source. New AAC/iTunSMPB, DASH,
  and full multichannel DST fixture coverage are not established by this
  gate. Runtime FFmpeg format/encoder availability depends on the installed
  build.
- **Metadata and conversion:** RF64 trailing ID3 is supported but native
  RF64 INFO import is not. ReplayGain updates external CUE sheets, not
  embedded CUE. Tag-driven rename is restricted to the same filesystem and
  existing target directories. Converter does not render playback-only
  crossfade. External encoder presence is not proof of encoder capability.
- **GTK statistics:** Track Properties shows measured values when available;
  persistent Play Count is a Batch 2 feature, not inferred from history.
