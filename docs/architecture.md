# Architecture

DeaDBeeF RS is a Linux player. The workspace targets Rust 1.82 and edition 2021. Extensions are Rust traits registered by the application at build time; there is no compatibility layer for C plugins or a shared-library plugin loader.

## Ownership and dependencies

| Crate | Responsibility |
| --- | --- |
| `ddb-plugin-api` | Source, decoder, tag, playlist, output, DSP and service contracts |
| `ddb-core` | Queue, playlist/session state, title formatting, preferences, commands and event snapshots |
| `ddb-cue` / `ddb-playlist` | Cue model, subtracks and legacy playlist import; native and exchange playlist formats |
| `ddb-tags` / `ddb-vfs` | Ordered multi-value metadata; filesystem, streams and archives |
| `ddb-decoders` / `ddb-dsd` | Decode and seek; DSD container demux, DoP/native packing and PCM conversion |
| `ddb-rg` / `ddb-converter` | Background ReplayGain scan and format conversion |
| `ddb-audio` / `ddb-dsp` | Playback clock and gapless pipeline; PCM processing/resampling |
| `ddb-output-pipewire` / `ddb-output-alsa` / `ddb-output-null` | Native PipeWire, direct ALSA, deterministic testing |
| `ddb-medialib` / `ddb-desktop` | Library indexing and Linux desktop services |
| `ddb-gtk4` / `ddb-cli` | GTK4 and command-line front ends |
| `ddb-app` | Binary, feature selection, control routing and shutdown |
| `ddb-integration` | Fixtures and end-to-end verification |

Dependencies flow toward `ddb-plugin-api`. The audio pipeline does not depend on GTK, IPC or persistence. GTK, CLI and desktop components consume the control interface rather than owning playback. The application combines the selected implementations. No working branch should require another unmerged branch merely to type-check.

## Decode and track boundaries

A source is identified by its URI and optional logical stream. A track adds a half-open range in source units. Two identical tracks can coexist as distinct playlist entries. An unknown end does not stand in for zero. Decoder positions count per-channel PCM frames or per-channel DSD bits. The caller selects buffers matching the format; integer samples stay left-aligned in signed 32-bit storage, preserving valid low bits at source precision. The decoder may land before a seek internally, but the samples it returns must start exactly at the requested position.

CUE conversion uses checked integer arithmetic at 75 ticks/second, rounding to the nearest sample once. A stored INDEX 00 span refers to the source associated with that index. An explicit PREGAP is virtual silence, never a displacement of the source seek. INDEX 01 is the direct selection target. A continuous run through adjacent ranges of one source reuses the open decoder. The boundary event follows the frame clock and does not depend on callback size.

## Render and output

The control path validates formats, opens one exact negotiated rate/layout/encoding tuple and schedules changes outside the render callback. The render path owns the consumer of a bounded SPSC queue and borrows output memory. It does not allocate, lock, block, log or call UI. Buffer underrun emits format-correct silence without advancing source position. Drop on overload is permitted only for the visualization tap. The control clock distinguishes decoded, queued, submitted and heard frames.

PipeWire is the default Linux backend; direct ALSA is an independent alternative. The DSD output mode is explicit. A native or DoP request must fail with an actionable error rather than silently falling back to PCM. Converting to PCM is the universal default:

| Mode | Transport contract |
| --- | --- |
| PipeWire native DSD | A compatible explicitly selected sink must agree to passthrough/exclusive `audio/dsd` (`SPA_MEDIA_TYPE_audio` and `SPA_MEDIA_SUBTYPE_dsd`). Use `spa_audio_info_dsd` positions, channels, MSB/LSB bit order and signed interleave. Its `rate` is **bytes per second per channel** (DSD64/128/256/512: 352800/705600/1411200/2822400), not source bits/second, transport words/second, or the measured clock. Match advertised target positions on a compatible Pro Audio sink (`AUX0, AUX1` can be its exact map), without reordering source channel bytes or adding a remixing link. U32 big-endian uses interleave +4; normalize LSB-first DSF bytes once for an MSB sink, and preserve MSB-first DFF bytes. |
| PipeWire DoP 1.1 | Explicitly opt in for the exact selected sink. Pack sixteen DSD bits and alternating `0x05`/`0xFA` markers in the MSB-aligned 24-bit carrier inside `S32LE` or in packed `S24_3LE`, at 176.4/352.8/705.6 kHz according to the source family and supported sink. Request `node.rate`; check the observed route, graph clock and sink gain. A request is not proof of any of these. |
| DSD to PCM | Use a 64-bit floating-point FIR decimator; negotiate F32 or S32, not an implicit 16-bit reduction. Distinguish this intentional conversion from resampling or mixing later in the graph. |
| Direct ALSA | Open the explicitly selected `hw:X,Y` device directly, without PipeWire, automatic format conversion or software mixing. Negotiate the sink's exact `DSD_U32_BE`/`DSD_U32_LE` native format or a valid DoP carrier; surface busy and unsupported formats separately. |

Native DSD and DoP bypass PCM gain, EQ, ReplayGain, crossfeed, convolution, fades and resampling. PipeWire requested flags and format, accepted transport, observed route and actual physical output are separate facts. In a private test, a direct S32LE route yielded exact DoP bytes; the raw format request and exclusive flag alone did not prevent an F32P route under a different graph policy. Validate the specific native/DoP topology before calling it bit-perfect. Software fixtures establish software-path behavior, not a physical DAC lock.

The living Signal Path is an immutable playback-epoch snapshot: decoded source → transformations actually applied or explicitly bypassed → accepted wire format → observed graph clock and selected/actual sink when known. Mark unavailable observations unknown, rather than inferring unity, a raw link or no conversion from requests. Distinguish verified software bit integrity, a known conversion/resample and an unverified route. For DoP, inhibit invalid output on a known graph-rate mismatch, non-unity sink volume or lossy route and show which prerequisite failed. If the required graph rate is absent, show a copyable per-user example for `~/.config/pipewire/pipewire.conf.d/deadbeef-hires.conf`:

```ini
context.properties = {
    default.clock.allowed-rates = [ 44100 48000 88200 96000 176400 192000 352800 384000 705600 768000 ]
}
```

Users should preserve other rates needed by their graph. The player must never create this file, change sink volume or restart PipeWire automatically. Non-unity gain needs a separate warning, not a clock-only remedy. See the [DoP 1.1 frame specification](https://dsd-guide.com/sites/default/files/white-papers/DoP_openStandard_1v1.pdf) for marker and payload order.

## DSP, analysis and visualization

The PCM graph supports the 18-band EQ and per-track presets. Add parametric EQ with validated, bounded AutoEq/EqualizerAPO text import, BS2B crossfeed, and a FIR stage with bounded PCM WAV impulse loading. Parse and allocate off-thread; prebuild kernels and state, then publish at a safe boundary while keeping destruction off the RT thread. Test topology, impulse/dry/bypass behavior, reset after seek/track/rate change, and RT allocation freedom. No stage can appear in a native DSD or DoP graph.

Compute integrated LUFS and true peak with a documented EBU/BS.1770-compatible implementation, and clearly identify the separate DR metric and units. Report silence and absent measurements distinctly. Collect live VU/Peak/LUFS from a bounded, decoupled visualization ring and drop only visualization samples on overload; Design Mode reads off-RT. Publish track analytics as optional properties, sortable/formattable columns and stable cached results. Verify FLAC integrity by comparing STREAMINFO's MD5 with the full decoded interleaved PCM at original valid-bit width; hash signed LE bytes at ceil(bits/8) per sample, never resampled, aligned S32 or tagged output. A zero stored digest means unavailable. Report decode error and digest mismatch separately.

## Control and persistence

The control plane has bounded submission and immutable snapshots; a version change tells the UI to read the latest snapshot without copying every playlist on every clock tick. Track changes, seeks and stops establish new epochs so late decode and artwork results cannot alter the new playback. Playback instance identity is independent of a seek epoch. GUI work is never performed from an audio callback, and filesystem/network work is not performed in the GTK main loop.

Use separate configuration, application state, cache and runtime paths. Write configuration and user exports atomically. Save uses the active tab's origin, if saving it in that format is supported. Save As explicitly chooses the destination and rebinds only after success. Non-native formats that cannot store sample ranges or rich tags require visible loss warnings. Prefer a private per-user IPC socket; shutdown stops intake, releases audio and stops workers, saves state, then removes the socket it owns. Exiting normally does not generate a crash marker.

## Smart playlists and safe migration

A Smart Playlist persists a bounded typed expression, e.g. `format IS "DSD"`, `sample_rate >= 96000`, `genre HAS "Jazz"`, `rating >= 4`. Evaluate a stable indexed library snapshot off the UI/RT threads; unknown metadata is not zero, and query parsing must not evaluate code, shell commands or raw SQL. Name the allowed fields/operators, expose parse errors, and keep dynamic membership distinct from manual edit/reorder and export of a snapshot.

The migration wizard takes an explicitly selected old profile, can recognize `~/.config/deadbeef/config`, legacy `.dbpl`, columns, Title Formatting and EQ presets, and previews a typed import/skip/error plan before any new-profile writes. It never sets paths, executes commands, enables old plugins, overwrites old files, or copies credentials. Keep unknown and lossy fields visible; use bounded parsers and atomic writes; support synthetic fixtures and isolated XDG rehearsal.

## User interfaces and diagnostics

GTK shows a clickable live Signal Path with warnings and copyable guidance. Design Mode exposes the meter widget. DSP imports/editing, Smart Playlist editing, track properties/columns/FLAC verification and the migration wizard are driven by real application state, not inactive placeholders. The [GTK acceptance gate](gtk4-acceptance.md) requires visual comparison and manual use, including failure states and persistence by tested SHA.

`deadbeef-rs --probe-audio` inventories PipeWire sinks and their advertised rates/DSD formats separately from an observed active route, and enumerates direct ALSA `hw:` PCM endpoints using `/proc/asound`. If the proc view or available read-only descriptors do not reveal `DSD_U32_*` support, report unknown rather than opening a playback stream or guessing. Do not claim device capability from the presence of a card or an ALSA enum.

An optional `remote-api` Cargo feature is disabled in normal builds. Even with it compiled, no listener starts without explicit enablement. Bind loopback by default; LAN exposure requires explicit binding and authentication. Bound HTTP/WebSocket clients, messages and commands; do not grant filesystem, shell, arbitrary URL or unauthenticated playback control. Reuse the typed control interface, never touch the RT path, and keep the desktop/local IPC functional when compiled without the feature.

## Compatibility and verification

Legacy GTK2/3, Glade, Autotools, Premake, OS-specific backends outside Linux, OSS, the old direct PulseAudio backend and bundled library forks are not ported. Optional codec families have explicit feature selection and capability reporting. No feature is listed as verified solely because its crate or trait exists.

Fedora development, tests, lint and RPM builds run inside `fedora45`. Audit every locked dependency's declared edition and minimum toolchain, including optional and target-specific dependencies. Check older compiler execution when the toolchain is available; metadata alone is not a compiler test. Use a null output for bit-for-bit assertions and do not infer hardware bit integrity from a synthetic sink. See [feature matrix](feature-matrix.md) for the planned tests and current verification status.
