# Linux 1.0.0 release status

## Batch 1: integrated, not the final release

At this checkpoint the workspace version was 0.1.1. The batch added Linux system-codec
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

## Batch 2: integrated, not full parity

Code through `e8eff37` passed the Fedora 45 locked, offline workspace
build and the workspace test gate: **970 passed, 0 failed, 36 ignored,
1 filtered** (`live_pipewire`). The built command still reported
`deadbeef-rs 0.1.1`; the release version bump belongs to Batch 3.

Batch 2 adds portable profiles and scoped CLI IPC, persisted track
statistics, automatic library queries, output recovery policies,
opt-in desktop services, and GTK4 file/queue/preferences workflows.
The green software gate does not verify the following:

- Live PipeWire/ALSA fallback and hotplug on physical devices. Explicit
  profile activation is stopped-only; a running instance does not accept
  a new named CLI device selection. Exact PCM and raw DSD never auto-fallback.
- Wayland/X11 portal and shortcut behavior, actual scrobbling providers or
  tray hosts. Late tray-host registration at initial startup is not covered,
  and the stored close-to-tray option is not yet a working close action.
- Several UX edges: empty-space actions are currently limited to an empty
  playlist, some contextual actions open a chooser, inline artwork uses
  embedded art while save/open use the configurable order, and the full
  sort/recent UI and restart persistence of expanded library branches
  are not established.
- VFS deadlines bound open/stat/canonicalization/directory listing and
  HTTP connection/explicit metadata sampling, not every subsequent read.
  A Linux kernel-blocked filesystem call can retain one of the bounded
  worker slots. Windows UNC/device paths are not mounted by the Linux app.
- Native Matroska AAC/Vorbis seek replays from the beginning; irregular
  editions and the Ogg chained chapter verifier still have limitations.
  Batch 1's A–B, gapless crossfade, long seek, and WavPack VFS acceptance
  items remain open for the requirements below.

### Batch 3 additional acceptance criteria

These supplement Batch 3 features #61–90. They do not replace existing
features or relax their acceptance tests.

1. **Fast, sample-exact seek for long Opus and FFmpeg inputs (W1; #62/#65).**
   Native Opus must use a seek index and the container granule or timestamp,
   rather than decoding from the beginning. The FFmpeg bridge must use a
   coarse input-side `-ss` seek followed by exact sample trimming. Preserve
   pre-skip, the stream time base, and half-open CUE/chapter boundaries.
   Regression coverage must compare cold distant seeks against linear PCM
   and check that they do not decode the file from its start.
2. **Continuous compatible-PCM A–B repeat and crossfade (W2/W3 and app;
   #62/#67/#70).** Prepare the next samples ahead, loop at the exact B-to-A
   frame without a pause, and keep the already open sink through a
   compatible crossfade. Do not introduce PCM processing on Native DSD,
   DoP, or an incompatible/strict format. Use deterministic frame and
   output-lifecycle tests that require no audio hardware.
3. **Native WavPack PCM through VFS readers (W1; #64).** Use the reader API
   to decode ZIP and HTTP sources without requiring a regular local
   filename. Apply an available related `.wvc` correction through the
   source's VFS scope, and accurately report lossy or unsupported cases
   when correction or seek is unavailable. Add ZIP and loopback HTTP
   tests that exercise decode and seek; include a non-seekable source.

4. **Safe Close to Tray and a separate Exit command (W4/W5 and app;
   #51/#57/#87).** With the preference enabled, the GTK close gesture
   hides the window only when a tray host is actually reachable. Register
   when an SNI host appears late and recover its availability after a
   disconnect. Fall back to an ordinary close if the host is unavailable;
   explicit Exit always exits. Exercise transitions without assuming a
   particular desktop environment is installed.
5. **One priority resolver for inline, Open and Save artwork (W4/W5 and
   app; #54/#86/#89).** All use the current Embedded/Local/Parent order
   and the same exact occurrence and scope. Inline requests resolve off
   the GTK main thread and discard stale replies after selection changes.
6. **Playlist and library navigation completion (W3/W5 and app;
   #46/#47/#59/#76/#89).** The empty-space context menu is available below
   the last row of a populated playlist; reopening the application restores
   expanded library branches. Expose Recent Playlists and the full new
   sort choices including Date Added and File Mtime, preserving the exact
   selection and avoiding filesystem I/O on the GTK main thread.
7. **Switch device profiles during playback (W2/W3 and app; #42/#70).**
   Validate and prepare the new route, preserve the exact transport
   identity/epoch and playback position, and roll back to the previous
   working route if prepare or reopen fails. An incompatible geometry or
   unauthorised raw route must be rejected; DSD/DoP must never silently
   fall back to PCM. Cover successful and failed transactions in tests.

### Batch 3 scope and remaining boundaries

- Software-frame tests exercise A–B `[A,B)` and a compatible crossfade
  through the same open PCM sink. Exact A–B needs a seekable, unchanged
  local source, a bounded prefetch that is ready before B is queued,
  and a matching frame clock; a late B cannot revoke already queued
  samples. The legacy non-seamless repeat remains available when the exact
  path is not eligible. Resampled, time-stretched, strict/bit-perfect,
  incompatible, and raw DSD/DoP paths do not take the new PCM seams.
- Active output profile switching is limited to a seekable, exact local
  compatible PCM occurrence. Explicit prepare/commit and failed-open
  rollback are covered with a software sink. Raw DSD/DoP and transitional
  CUE/ABX routes are rejected in this path rather than silently converted.
  Live physical DAC hotplug and actual ALSA/PipeWire endpoint timing were
  not verified by these mocks.
- Native indexed Opus and FFmpeg trim behavior are exercised with
  synthetic long seeks, not a full codec corpus. Native Opus has bounded
  preroll and tolerances for codec state; untrusted or irregular
  timestamps, missing indexes and complex editions can fall outside the
  fast path. The indexed tests do not prove gapless for every file.
- WavPack's native PCM reader handles ZIP and seekable HTTP range sources.
  Correction is an exact related source, not an arbitrary path or
  redirect; inaccessible correction is not reported as lossless. The
  regression suite includes a non-seekable case.
- The graphical smoke isolates X11 with Xvfb; it does not validate Wayland
  portal behavior, a real tray host, or commercial scrobbling accounts.
  Arch's Bash syntax is checked on Fedora; building the PKGBUILD on Arch
  is a separate test. Rust 1.82 dependency metadata is checked, not a
  rebuild on an installed Rust 1.82 compiler.
