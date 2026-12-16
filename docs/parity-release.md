# First Linux parity release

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

## Confirmed original playlist behaviors

In addition to playing tracks and saving playlists, exercise these observed
legacy behaviors using disposable FLAC/DSF fixtures. They are not deferred
improvements from the issue list.

| Requirement | Pass criterion on the release build |
| --- | --- |
| Interactive playback queue | Right-click an unmarked row, add exact occurrences via Play Later/Play Next, remove the intended one, and verify their order across clean restart and actual Next. Equal URIs in separate rows/tabs remain different. The first status column shows 1-based queue positions, including repeated positions, until the active row's playback icon takes precedence. No enqueue command auto-starts playback. |
| Relative M3U/M3U8 open | Open a local list containing three paths including the same FLAC or DSF twice. With no EXTINF, the initial stopped GTK view shows real available title, Artist/Album, Track, length and overall duration before playback. Paths resolve relative to the list, rows remain separate and ordered, and the Save binding is clean. Preserve explicit valid EXTINF and leave unreadable/unsupported entries as ordinary URI rows, including across restart. No media or input playlist is written on open. |
| Reload Metadata | Change only the disposable fixture's metadata externally, then use the row menu. Refresh whole, local FLAC/DSF tags only on the exact marked rows; preserve the playback/selection state, source facts and unrelated rows. A changed selection/source or unsupported row must not cause a partial refresh or rewrite of media. Reload is not Save Tags. |
| Relocate playlist references | In File → Relocate, enter old and new local folder paths. Preview the exact count for the current or all ordinary playlists, leave everything unchanged on Cancel, and apply only the reviewed new paths, including appropriate matches whose old location is missing. An adjacent path prefix is not a match. Confirm one Undo and one Redo preserve exact row IDs, marks, queue and audio bytes; stale or unavailable replacement fails without partial edits. This operation does not move, create, or write media files. |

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
