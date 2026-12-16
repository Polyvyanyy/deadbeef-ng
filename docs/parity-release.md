# First Linux/X11 FLAC/DSF release

The first release profile is scoped to X11. The owner's approved caveats do
not redefine missing ordinary X11 GUI behavior as parity. Wayland, portals,
SNI/tray, global shortcuts, physical DX3 Pro+ lock, stock WirePlumber
automatic linking and complete PipeWire F32 DSD→PCM are outside this
release's verification claim. Independent private Native DSD and explicit
DoP evidence are software evidence, not device certificates. No implicit
PCM fallback is guaranteed. This first release does not certify the full
project feature matrix or every original platform, plugin or integration.

Reference: the pinned `deadbeef_old` revision `c371ed9bd`. The first release
prioritizes Linux behavior already present there. The reported regressions
below are explicit release requirements. An open issue or an unmerged PR does
not by itself prove upstream behavior: cite the reference source, a merged
change, or an observed reference interaction. Retain all other items in the
full feature matrix for follow-up. Do not change a full-matrix status merely
because the first release defers its item.

## Audio scope

- Required formats: native FLAC and DSD carried by DSF. This includes playback,
  exact supported-range seek/EOF, accurate format display, and the existing
  FLAC/CUE workflows that are part of upstream parity. Use the supported
  multichannel/depth/rate profiles where their compatibility can be shown.
- Other codecs, container variants, third-party legacy plugins, and
  new codec-related enhancements are not blockers for this release. Existing
  decoders and tests remain enabled as before; this is not their removal or a
  general verification claim.
- Retain the specifically requested Native DSD over PipeWire, explicit opt-in
  DoP over PipeWire, and DSD-to-PCM paths. A direct ALSA path is separate.
  Record the exact endpoint, clock and carrier software evidence separately
  from hardware validation. No physical DAC, host audio settings, or stock
  WirePlumber changes are part of automated testing.

## Reported regressions

| Requirement | Pass criterion on the release build |
| --- | --- |
| Last song selected after restart | In a private profile, add two tabs with synthetic FLAC and equal-source occurrences. Play the second occurrence, stop or quit at a known state, and reopen. The exact surviving occurrence is visible, selected and brought into view in its tab without auto-starting by default. Check ordinary play, pause and explicit resume preferences separately. Keep a different saved active tab or explicit unrelated marks. No URI substitute for a missing row and no consumed queue. |
| ALSA identity in PipeWire DSD | Resolve the configured ALSA hardware identity to the uniquely associated PipeWire playback sink when the registry can establish it. Revalidate the endpoint and carrier at stream open. Verify positive resolution, disabled/unavailable and ambiguous cases, and a graph identity change. Do not guess a default/other sink or silently convert explicit Native/DoP to PCM. DoP stays disabled without consent for the exact endpoint. |
| Visible Track Spectrogram progress | On a synthetic track, the analysis action visibly enters its working state immediately without blocking playback controls. Show a pulsing progress bar when no exact progress value is available, not invented percentages. Verify it disappears on success, error, cancellation and closing a pending window; reopen the action and check that it still produces a result. |
| Legacy PCM widening default | A new empty Sound profile defaults to ordinary 8-bit → 16-bit PCM. An explicitly saved Off stays off and 16-bit → 24-bit stays off unless selected. Strict PCM and Native DSD/DoP bypass the setting. Compare the empty profile to the pinned original and check explicit Off after restarting the disposable candidate profile. |

## Confirmed original playlist behaviors

In addition to playing tracks and saving playlists, exercise these observed
legacy behaviors using disposable FLAC/DSF fixtures. They are not deferred
improvements from the issue list.

| Requirement | Pass criterion on the release build |
| --- | --- |
| Open File(s), distinct from Add | Use Ctrl+O or the File menu to open local FLAC/DSF into the captured ordinary active playlist. Cancel, a nonlocal/unreadable/invalid selection or stale target may not clear it. Successful opening performs one reversible playlist membership edit, does not start playback, removes only queued references to replaced rows and does not change other tabs or source bytes. Add remains append-only; playlist-file opening is separate. |
| Random Tracks playback | Playback → Shuffle → Random Tracks performs a fresh draw rather than walking Shuffle's no-repeat permutation. Before taking a random successor Next respects the explicit queued tracks; random Previous does not consume that queue. Keep exact row identities for equal-source occurrences, and check the mode after restarting. This is not the one-shot Sort by → Random action. |
| Date, Random, and Custom playlist sort | Edit → Sort by applies the checked action to the reviewed ordinary playlist. Date reads the native raw date/year with stable ties, Random reorders existing occurrences without altering their IDs, and Custom accepts a Title Formatting expression and an explicit direction. Cancel, malformed expression, stale revision and incompatible active autosort cannot discard rows or saved options. Successful Custom options persist. |
| Local shortcuts | Preferences → Hotkeys must save and apply real player/playlist actions, not just transport. Verify Open and Custom Sort, that an inapplicable context is rejected, that input widgets do not dispatch the configured action, and that a shortcut survives a no-argument restart. No host-global shortcut or C plugin action catalog is claimed. |
| Classic View controls | Status Bar defaults visible and can be hidden or restored through View; changes persist across restart. The Log is a bounded current-session view of actual App/GTK notices and playback failures, not a full replay of backend stderr or the old external-plugin trace. Check that the same real notice appears, and that Copy and Clear operate locally. |
| Interactive playback queue | Right-click an unmarked row, add exact occurrences via Play Later/Play Next, remove the intended one, and verify their order across clean restart and actual Next. Equal URIs in separate rows/tabs remain different. The first status column shows 1-based queue positions, including repeated positions, until the active row's playback icon takes precedence. No enqueue command auto-starts playback. |
| Relative M3U/M3U8 open | Open a local list containing three paths including the same FLAC or DSF twice. With no EXTINF, the initial stopped GTK view shows real available title, Artist/Album, Track, length and overall duration before playback. Paths resolve relative to the list, rows remain separate and ordered, and the Save binding is clean. Preserve explicit valid EXTINF and leave unreadable/unsupported entries as ordinary URI rows, including across restart. No media or input playlist is written on open. |
| Reload Metadata | Change only the disposable fixture's metadata externally, then use the row menu. Refresh whole, local FLAC/DSF tags only on the exact marked rows; preserve the playback/selection state, source facts and unrelated rows. A changed selection/source or unsupported row must not cause a partial refresh or rewrite of media. Reload is not Save Tags. |
| Relocate playlist references | In File → Relocate, enter old and new local folder paths. Preview the exact count for the current or all ordinary playlists, leave everything unchanged on Cancel, and apply only the reviewed new paths, including appropriate matches whose old location is missing. An adjacent path prefix is not a match. Confirm one Undo and one Redo preserve exact row IDs, marks, queue and audio bytes; stale or unavailable replacement fails without partial edits. This operation does not move, create, or write media files. |

| Find then edit the matches | Edit → Find on a filtered A/B/A fixture, dismiss explicitly, and crop without re-marking. The two exact matching rows are marked, not a neighboring or hidden row. Ordinary inline search, invalid, unfinished and stale queries must not modify marks. The GTK4 commit point is explicit dismissal of stable results, rather than changing marks while typing. |
| Embedded FLAC artwork | Track Properties → Artwork shows each bounded embedded Front/Back picture in physical order, including duplicate payloads of different types. Reload after a recoverable read error. If the user explicitly edits Front, verify the Back picture, other metadata and audio are untouched. |
| Scan unscanned and remove ReplayGain | Edit → ReplayGain or the row menu. Conditional Scan reviews the entire active editable playlist, independently of marks or inline search, and skips any physically present Track Gain, including malformed values. Preserve album fields. Remove reviews only explicitly marked local, whole FLAC files and the exact four standard fields actually present. Both require a read-only preview and deliberate Apply while Stopped, and report skips/stale/partial outcomes; opening, closing or repeating an already empty removal does not write. These guarded operations examine at most 256 playlist rows and stage at most 128 eligible files at a time. |
| Native DSF track analysis | Track Properties → Audio Analysis measures the whole native local DSF through an offline FIR PCM path, independent of playback, Native/DoP output and user DSP. Report the actual analysis rate and frame span (DSD64 produces F32 at 88.2 kHz). No DSF write ticket or publication as part of analysis. |
| Move File to Trash | Keep this separate from Remove playlist rows. In a completely isolated synthetic Linux home Trash, require Stopped, show the exact reviewed absolute paths, default to Cancel, and use only the native system Trash after deliberate confirmation. Refuse an unsupported backend, source/file replacement detected by identity checks, linked or shared targets, hidden marks, or unintended paths with no fallback. Preserve playlist rows and queue. Check the relocated fixture bytes and original path in the trash receipt. |

For the Trash action the approved scope is reversible **Trash only**; the
reference's permanent-delete mode is deliberately excluded. Support is
limited to unambiguous native whole local FLAC and DSF on a supported
home-trash filesystem. Keep the home Trash and the source on the supported
local device, verify the held identity immediately before each call, and
report actual outcomes per file. A separate process could still rename a
path between that last check and the OS call; this is not source-inode
compare-and-swap. A confirmed batch is not atomic and does not undo already
reported moves on a later failure. Never use the user's real media or Trash
for acceptance.

## Evidence and publication order

1. Keep a row-by-row inventory of applicable reference behavior, explicit
   release requirements, and recorded deferrals. A lack of evidence is Open,
   not a deferral. The global matrix remains intact.
2. Freeze the release revision and record its executable SHA-256, toolchains
   and flags. Run locked offline Fedora and actual Rust 1.82 verification,
   including headless and the GTK checks. Reuse this executable across desktop
   scenarios. Prepare and review changes without starting separate test runs.
   Start the common verification only after integrating 30 independent
   release changes. If the remaining release scope falls short of 30, decide
   on the exact final partial batch before starting it. The first parity
   release has explicit approval to use that final partial batch. Do not
   add deferred work just to reach the count. A diagnostic build or test
   after a failed release candidate helps isolate the failure, but it does
   not accept the next candidate or replace its common verification.
3. Apply the [desktop acceptance gate](gtk4-acceptance.md) to every applicable
   release row. Compare the exact original and candidate with paired synthetic
   screenshots at matching geometry/theme/scale and perform the interactions.
   Make the GUI location and its actual result explicit; no screen or backend
   smoke test can stand in for this. Retest after changes. Separately record
   unsupported physical/desktop checks and whether any remains a blocker.
4. Only after the release-scope GUI gate is satisfied, build and inspect the
   final source and binary RPM locally, then audit Git. No publication is
   implied by a successful local build. Resume deferred work after the
   parity release.
