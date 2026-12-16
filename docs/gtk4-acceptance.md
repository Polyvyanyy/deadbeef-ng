# Desktop release acceptance

The graphical player has a release gate in addition to the workspace tests and packaging checks. A passing headless or Xvfb smoke test is not evidence of desktop parity.

Build the reference from the pinned upstream checkout and the candidate from a clean `deadbeef-rs` revision. Record both revisions, the toolchains, and enabled features. An installed DeaDBeeF release is useful for preliminary visual feedback, but record its version and do not substitute it for the pinned upstream result. Use disposable XDG configuration, state, and runtime directories, a private session bus, and silent output. Do not inspect or change a personal music library or attach to a real DAC. Use identical synthetic fixtures for both players, including multi-value tags, several albums and cue-indexed tracks. Record screenshot dimensions, theme, scale, fixture names and exact scenario. Compare with the same size, theme and scale where possible; repeat at a smaller window size and at high DPI.

| Scenario | Inspect and exercise in both applications |
| --- | --- |
| Empty and populated Classic playlist | Menus, transport and seek placement, volume, playlist tabs, permanent column headers, row alignment, status and total duration. Add tracks, switch tabs, search, select and play with keyboard and pointer. |
| Menu and playback controls | Open each menu; exercise relevant accelerators, skip/seek/pause/stop, repeat/shuffle, queue actions and disabled states with no selection. |
| Preferences | Open from the menu. Visit the available sections, change a supported option, save, close and restart. Check that startup uses the saved value, invalid settings do not corrupt the configuration, and any restart requirement is visible. Compare missing settings with the reference. |
| Library | Browse folder and album views, add only fixture directories, expand groups, filter, play a result and confirm the selection playlist. Check an empty result and a missing root. |
| Design Mode | Confirm the editor is opt-in, then enter and exit it. Replace or rearrange a component, save a layout, restart, reopen it and confirm invalid input does not replace the previous layout. |
| Track properties, EQ/DSP, ReplayGain and converter | Open each actual dialog with appropriate fixture selection. Apply changes only to disposable files, and check sensible progress, cancellation and error states. Mark an unavailable dialog or action as missing, not passed. |
| Live signal path and extended audio | Click the status indicator. Compare source, transformations, transport, graph and sink as distinct facts. Use private software output to trigger incompatible DoP clock/volume/format and read or copy guidance without changing PipeWire. Check stopped and unknown states, plus VU/Peak/LUFS widget placement, resize and restart. |
| Smart playlists and safe migration | Validate queries, matching and no-results behavior on synthetic data. Preview an isolated legacy profile with valid and unsupported entries, cancel without writes, then apply explicitly and check persisted settings. |
| File and session behavior | Open and save a playlist, test explicit format choice or loss warnings, cancel a dialog, resize the window, switch layout and restart. Verify appropriate retention of playlist, preferences and any enabled resume option. |
| Confirmed Move File to Trash | Use a private, same-filesystem synthetic XDG data home and Trash. From an exact reviewed mark set, check default Cancel, Escape, close, and known linked/shared-source refusal with no mutations; then one explicit Move in the real application. Inspect the exact payload/original path and acknowledge partial and unknown results distinctly. Never use a real personal Trash or permanent-delete fallback. Verify that ordinary Remove still only edits playlist rows. |
| Host desktop integration | On permitted real X11/Wayland sessions, separately exercise portals, global shortcuts, media controls, notifications and tray. Xvfb is not a substitute for a Wayland compositor or tray host. |

| Output profiles, pre-roll, dither | In Sound switch two explicitly named software endpoints and one direct ALSA fixture. Confirm the accepted profile, saving/editing/reset, DoP consent isolation, pre-roll 0/1000 boundaries and true dither effects only for narrowing. Inspect failure and unavailable conditions. |
| Chapter, long-form and analysis tools | Open separate synthetic chapter containers and seek exact chapter boundaries. Create/resume/clear bookmarks with restart. Check FLAC match/mismatch/unknown/cancel; compare Spectrogram axes and real bandwidth and execute blind synced ABX with known trial results and reveal. |
| Sleep inhibition | Enable in Preferences and confirm opt-out/default. Observe fake D-Bus acquire while Playing, no acquire while buffering, release on Pause/Stop/exit and safe backend-unavailable behavior. Do not suspend the machine. |

For each state save a paired screenshot and inspect it visually as well as exercising the interaction. Record the outcomes as matched, missing, defective, or blocked with the reason and the artifact paths. After a fix, repeat the relevant pair and interaction on the new candidate revision. A release may not claim desktop parity with a mandatory gap or an unverified mandatory scenario. Report physical audio and desktop-host limits separately from software and private-session results.

## Phase 4: one-to-one crosswalk before final packaging

Involve the integration owner, GTK implementer and an independent QA reviewer.
Freeze the candidate SHA and inventory **both** directions: every applicable
feature-matrix requirement, and every implemented capability or preference in
every workspace crate, even if it never received a historical issue ID. Do not
collapse lists of options into a single pass because one sibling works. Record
each feature or setting separately (including audio modes, all DSP options,
diagnostics, formats, accessibility actions, desktop integrations and tools).
Document deliberately excluded non-Linux/legacy APIs separately with the
approved disposition, rather than guessing a missing entry is excluded.

For each row the final review must record:

| Field | Acceptance evidence |
| --- | --- |
| Feature / requirement | Stable matrix ID or explicit crate/symbol and behavior being verified. |
| Actual GTK4 surface | Menu path, Preferences tab/setting, dialog, status action, context command or Design Mode widget; use the real compiled default or the documented optional build. |
| Working connection | Typed command, state or background service and observed behavior, both success and applicable negative/disabled/cancel paths. No inactive placeholder, `todo!()`, no-op callback or invisible backend-only capability. |
| Review | Candidate and upstream SHA/version, feature flags, exact scenario, fixture, environment and screenshot links. Record size, theme and scale where visual; inspect screenshots manually and rerun after any fix. |
| Outcome | `Verified`, `Missing`, `Defective`, `Blocked` (with named reason), or approved `Not applicable` with evidence. A backend unit test alone cannot mark this column Verified. |

The crosswalk explicitly includes PipeWire/ALSA/DSD/FIR, auto/manual CUE
encoding and ReplayGain writeback, pre-roll, per-device profiles, dither,
Signal Path and rate warnings, chapters/bookmarks, SuperEQ/per-track and
PEQ/AutoEq/BS2B/Convolver, DR/True Peak/LUFS, FLAC MD5, Spectrogram, ABX,
Converter/ReplayGain scan, tree + cover grid + live/Smart library playlists,
Design Mode JSON and VU/spectrum/oscilloscope/waveform seekbar, Save Playlist As,
migration, multivalue tags and embedded artwork, LRC, Last Played, MPRIS2,
tray, Wayland/X11 hotkeys, sleep inhibitor, notifications, scrobbling and
ShellExec. For integrations needing authenticated or OS services, use
disposable fixtures/buses and check the real host separately when mandatory.
Never run a real shell action from untrusted metadata or post a real scrobble
as a test.

This is a strict gate. Final `rpmbuild -ba`, the packaging verification and
final Git audit happen **after** every mandatory row passes on the candidate
or an approved exclusion is recorded. Interrupted or intermediate package
runs do not close it. Publish the crosswalk with the final report; if a
mandatory route is unavailable, keep the gate open and name that blocker.
