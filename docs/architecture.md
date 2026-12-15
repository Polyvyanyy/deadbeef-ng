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

PipeWire is the default Linux backend and ALSA also supports direct hardware access. A request to the PipeWire graph does not guarantee a DAC clock change; unsupported or lossy paths must be surfaced rather than called bit-perfect. DSD over PCM and native DSD bypass all PCM effects, digital gain, fades and resamplers. Output reports the actual transport format and prevents silent width truncation. DSD-to-PCM is a separate explicit route with f64 filtering and F32 or S32 output. See the [DoP 1.1 frame specification](https://dsd-guide.com/sites/default/files/white-papers/DoP_openStandard_1v1.pdf) for marker and payload order.

## Control and persistence

The control plane has bounded submission and immutable snapshots; a version change tells the UI to read the latest snapshot without copying every playlist on every clock tick. Track changes, seeks and stops establish new epochs so late decode and artwork results cannot alter the new playback. Playback instance identity is independent of a seek epoch. GUI work is never performed from an audio callback, and filesystem/network work is not performed in the GTK main loop.

Use separate configuration, application state, cache and runtime paths. Write configuration and user exports atomically. Save uses the active tab's origin, if saving it in that format is supported. Save As explicitly chooses the destination and rebinds only after success. Non-native formats that cannot store sample ranges or rich tags require visible loss warnings. Prefer a private per-user IPC socket; shutdown stops intake, releases audio and stops workers, saves state, then removes the socket it owns. Exiting normally does not generate a crash marker.

## Compatibility and verification

Legacy GTK2/3, Glade, Autotools, Premake, OS-specific backends outside Linux, OSS, the old direct PulseAudio backend and bundled library forks are not ported. Optional codec families have explicit feature selection and capability reporting. No feature is listed as verified solely because its crate or trait exists.

Fedora development, tests, lint and RPM builds run inside `fedora45`. Audit every locked dependency's declared edition and minimum toolchain, including optional and target-specific dependencies. Check older compiler execution when the toolchain is available; metadata alone is not a compiler test. Use a null output for bit-for-bit assertions and do not infer hardware bit integrity from a synthetic sink. See [feature matrix](feature-matrix.md) for the planned tests and current verification status.
