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
| File and session behavior | Open and save a playlist, test explicit format choice or loss warnings, cancel a dialog, resize the window, switch layout and restart. Verify appropriate retention of playlist, preferences and any enabled resume option. |
| Host desktop integration | On permitted real X11/Wayland sessions, separately exercise portals, global shortcuts, media controls, notifications and tray. Xvfb is not a substitute for a Wayland compositor or tray host. |

For each state save a paired screenshot and inspect it visually as well as exercising the interaction. Record the outcomes as matched, missing, defective, or blocked with the reason and the artifact paths. After a fix, repeat the relevant pair and interaction on the new candidate revision. A release may not claim desktop parity with a mandatory gap or an unverified mandatory scenario. Report physical audio and desktop-host limits separately from software and private-session results.
