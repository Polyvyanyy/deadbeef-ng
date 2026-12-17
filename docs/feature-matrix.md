# Coverage and verification matrix

Baseline: 351 open issues and 631 pull requests in the local upstream snapshot.
There are 474 merged reference PRs, 156 closed without merge, and one open PR (#3411).

Planned means an owning module and a proposed acceptance check are identified.
Candidate means the preliminary route needs review. Neither denotes implementation or passing tests.
An upstream merge does not count as a verified change in this workspace. Replace these states with Implemented and Verified only with evidence.

Disposition: default-feature ships in the normal build; fix-by-design preserves behavior with a different implementation; optional-module is gated; dropped-legacy excludes unsupported platforms or implementation details.

## Linux 1.0.0 scope

The upstream index below is a historical roadmap, not a claim that every
issue or reference PR shipped. The status for an entire subsystem is not
inherited from a single passing fixture. See [release status](release-status.md)
for the software gates and independently tracked gaps.

| Area | Implementation in the Linux release | Remaining scope / verification |
| --- | --- | --- |
| Codec and playback | Native Opus and WavPack PCM, external FFmpeg runtime, MIDI SoundFont, redesigned source metadata, CUE and playback controls | Runtime format support varies; live DACs and every SACD/DST, container and gapless profile are not proven by workspace tests. |
| Metadata and converter | Multi-format guarded writes, tag priority and rating, artwork, ReplayGain, native WAV/RF64 plus runtime CLI presets | RF64 native INFO import and embedded CUE ReplayGain writes are not supported. Rename/move stays on one filesystem and needs destination directories. Playback-only crossfade is not exported. |
| Linux desktop | SNI, global shortcuts, screen lock, opt-in scrobbling and ShellExec, cached MPRIS/notification art, configurable inline/open/export artwork | Actual compositor/tray implementations and online providers are not inferred from private-bus and mock coverage. |
| Packaging | Fedora RPM and Arch PKGBUILD from matching source/vendor archives, without C-linked FFmpeg or RPM Fusion requirements | Arch recipe and desktop metadata checks are distinct from an actual signed package or distribution publication. |
| Outside 1.0.0 | No original C plugin loader, no Windows/macOS port, no MQA, no VST/ProjectM host, no automatic update or installer | See the [Windows follow-up](TODO-windows.md); other excluded requests are not prerequisite release work. |

## Open issues

| ID | Topic | Owner | Disposition | Acceptance check | State |
| --- | --- | --- | --- | --- | --- |
| #3408 | gtkui: Save Playlist should write back to the loaded file, with a separate Save Playlist As | ddb-gtk4 | default-feature | At 7b51c96, native GTK Save independently updated the active JSON or M3U8 after restart. Save As rebound only the second tab to PLS. Unbound Save suggested the tab name but not the last export folder; portal behavior remains untested. | Implemented |
| #3374 | Stereo to mono (left channel) | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #3368 | Hotkeys for keyboard-centric navigation | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3360 | Criticism/notes about Game Music Emu implementation | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #3357 | Playlist column sort arrows don't respect gtk-alternative-sort-arrows GTK setting | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #3355 | Add a persistent "original order" index field, independent of playlist sort state | ddb-core | default-feature | Core preserves manual positions through sorted drags, insertion, restart and undo. GTK Edit → Sort by → Original Order restored all six occurrence IDs including duplicate paths at 460d7e6. A distinct visible original-index field is still missing. | Implemented |
| #3336 | Empty tray menu | ddb-gtk4 | dropped-legacy | Do not reproduce Windows- or Cocoa-only implementation behavior in GTK4. | Planned |
| #3334 | Nighty Builds on Github too | packaging | optional-module | Use distro updates and local release artifacts; other channels are not required for Fedora or Arch. | Planned |
| #3332 | No scan library on startup | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3329 | Add support for the global shortcuts desktop portal interface | ddb-desktop | default-feature | Opt-in X11 global shortcut was exercised in a private X server. The Wayland portal adapter has no real compositor test. | Implemented |
| #3325 | Multiple rows for the playlist tabs | ddb-gtk4 | default-feature | Multiline playlist tabs are outside the approved 1.0.0 scope. | Excluded |
| #3313 | Group duration and total tracks number | ddb-core | default-feature | Playlist group headings show track counts and aggregate known duration. A deterministic projection test covers mixed known and unknown lengths. | Verified |
| #3302 | Media Library: search the full query result not just title | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3296 | Medialib: prevent erasing library index on missing folders | ddb-medialib | fix-by-design | Temporary directories and simulated mount identities cover a missing root, an exposed underlying directory, cache migration and recovery without wiping other roots. | Verified |
| #3288 | Media Library: Support Multi-Group Files | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3269 | Right Click Popups Invisible or Under Main Window | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #3268 | EQ improvements, inconsitent dragging and overlapping fix | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #3259 | Add Hotkeys for Yes/No File delete dialog box (gtk_widget_add_accelerator) | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3252 | Warn user on first metadata edit | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3231 | Configurable scrolling direction | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3227 | Add UI clarification for: "could not open audio device (Device or resource busy)" | ddb-output-alsa | fix-by-design | Verify typed negotiation/EBUSY failures and recovery at the saved audio position. | Planned |
| #3218 | Media Library Playlist that always reflects contents of current selection | ddb-medialib | default-feature | A library selection can populate its dedicated live playlist. Full original library interaction parity is not verified. | Implemented |
| #3209 | Portable configuration feature request | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #3205 | Hyprland Waybar - No System Tray Icon | ddb-desktop | fix-by-design | Implement SNI registration from watcher and host events; verify late host/recovery separately from physical Waybar/Hyprland sessions. | Implemented |
| #3200 | Prioritize the display of external and embedded covers | ddb-desktop | default-feature | Inline preview, viewer, export, and desktop artwork use the same Embedded/Directory/Parent policy; cover reads and cache work stay off the GTK thread. | Implemented |
| #3186 | Media library doesn't load symbolic links | ddb-medialib | default-feature | The library traversal follows approved symlinks without directory cycles; isolated fixture covers the repeated path. | Verified |
| #3183 | FR: Please add ProjectM Visualizer | ddb-gtk4 | optional-module | ProjectM/legacy visualizer hosts are excluded from this release. | Excluded |
| #3179 | Random Shuffle Tracks across open playlists | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #3174 | Playback Queue: after queue ends, continue playing from position before queue started | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #3161 | Better control of output plugin+device | ddb-audio | default-feature | An unavailable explicitly named PipeWire sink fails without redirecting in a private graph. Wider output control, buffering preferences and hardware hot swap remain unverified. | Implemented |
| #3149 | Replay albums within playlists [enhancment] | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #3143 | PSF/MiniPSF not looped properly | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #3142 | Media library folder tree expansion state persistence | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3140 | auto-name playlist should work when using drag-n-drop | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #3136 | Application hangs completely reconnecting to NFS volume if file is missing | ddb-vfs | fix-by-design | Use a stalled/disconnected test stream or missing file and check timely typed results with no stale events. | Planned |
| #3116 | Unable to Play E-AC-3 Files in .M4A Container. | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #3113 | (feature request) xdg-desktop-portal file picker | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3102 | Know which track we stopped at when using Ctrl m | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #3099 | Medialib: Configurable album art size | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3095 | Horizontal Scrolling with Shift+Wheel | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3094 | Feature request: some suggestions for a media library plugin | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #3089 | volume in GUI doesn't match CLI | ddb-dsp | fix-by-design | Check that views share the volume curve and that rear channels map correctly. | Planned |
| #3086 | Stuttering and Slowdown when playing 192KHz 32 Bit Float WAV files | ddb-audio | fix-by-design | Exercise rate boundaries, jitter and disconnects under variable render buffers while keeping the UI tap independent. | Planned |
| #3083 | Configure playback control buttons | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3051 | Dark Mode on Windows | ddb-gtk4 | dropped-legacy | Windows dark mode is deferred past the Linux-only release. | Deferred |
| #3050 | Introduce display language setting | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3049 | DeaDBeeF should respect and use Windows display language | ddb-gtk4 | dropped-legacy | Windows display language is deferred past the Linux-only release. | Deferred |
| #3043 | Feature Request: Allow mapping moving up/down playlist and add new play/pause/play function. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3030 | Hidden 'Open Files(s)' window makes deadbeef unresponsive | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #3025 | Tray icon context-menu remains open when it loses focus on Windows | ddb-gtk4 | dropped-legacy | Windows tray focus behavior is deferred past the Linux-only release. | Deferred |
| #3023 | Choosing visible metadata fields in Selection Properties | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #3020 | Feature request: support for sort titles/artists/albums as fields | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #3019 | Add options to prioritize MP3 tags, and ignore any tags but the first found, in order of priority | ddb-tags | default-feature | MP3 source order and first-tag-only are persisted options; other containers prefer native tags. | Implemented |
| #3018 | Feature Request/Enhacement: Arbitrary Audio Track Selection/Export For Supported Formats | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #3009 | Unnecessary caching of `folder.jpg` album art | ddb-desktop | fix-by-design | Exercise status protocol without idle work and ensure cache reuse/invalidation. | Planned |
| #2993 | Feature request: read encoder from id3 of mp3s | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #2983 | System tray icon causes frames to be dropped during Steam games | ddb-desktop | fix-by-design | Exercise status protocol without idle work and ensure cache reuse/invalidation. | Planned |
| #2966 | wma lossless support | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2959 | Feature request: Playback history | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2940 | Plugin Request - Maloja Scrobbling | ddb-desktop | optional-module | Only the opt-in Last.fm and ListenBrainz providers are in scope. | Excluded |
| #2932 | Hope to add buffer option | ddb-audio | default-feature | Verify hot swap, buffering limits, rate-change recovery and explicit fallback with deterministic outputs. | Planned |
| #2929 | gtk: album art appears half of the size it should on a high DPI display | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #2927 | Deadbeef crash detector triggers on Linux after shutting down / signing out from X session | ddb-app | fix-by-design | Real process exits cleanly with SIGTERM, SIGINT and quit; can restart and restore paused state without a crash prompt. | Verified |
| #2924 | KDE Deletion via trash | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2922 | Saving a custom playlist grouping template | ddb-gtk4 | default-feature | Persist custom grouping independently of whether grouping is enabled; separate grouping identity from display text; apply each configured bar and highlight style. | Planned |
| #2920 | Hot keys for time navigation | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2915 | [Feature Request] Opus in webm container | ddb-decoders | default-feature | Probe the named media fixture and compare format, duration and PCM reference. | Planned |
| #2914 | Overwrite config as a symbolic link as a file | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2911 | Tracks not sorted in order when ordering by tracks with letters | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2905 | Add a button to refresh network stream metadata (currently playing track on each station) | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #2890 | In "shuffle albums" mode, wrong behavior when pressing "Previous" while first track of an album is playing | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2873 | Feature Request: 2SF Plugin | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2871 | Separate playlists window with hotkey | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2848 | can't "delete from disk" via shortcut key | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2847 | [Request] Finding cover art in parent directory | ddb-desktop | default-feature | Album artwork searches the parent of recognized CD/disc folders when enabled. No unrelated parent directories are traversed. | Implemented |
| #2843 | Request: Please Add deadbeef-infobar-ng Plugin To SF Plugin Page | ddb-plugin-api | dropped-legacy | No legacy dynamic C plugin download, loader or plugin-store administration. | Planned |
| #2842 | Custom Shell Commands - Reload Target Metadata | ddb-desktop | default-feature | Explicit argv-only ShellExec can reload exact selected local whole-file tags after success; no automatic shell execution. | Implemented |
| #2829 | [Request] Volatile, non-destructive metadata editing | ddb-tags | default-feature | Virtual metadata editing is excluded; explicit guarded file writes are supported. | Excluded |
| #2827 | Skip to next album ignores shuffle mode | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2825 | Cocoaui: Scope: attempting to play a playlist of deleted files would show oscilloscope of "random" data | ddb-gtk4 | dropped-legacy | Do not reproduce Windows- or Cocoa-only implementation behavior in GTK4. | Planned |
| #2812 | [Feature Request] De-emphasis of pre-emphasised audio sources | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #2806 | Hotkey doesn't work on Windows | ddb-gtk4 | dropped-legacy | Windows hotkeys are deferred past the Linux-only release. | Deferred |
| #2805 | MP3, Mono, 11025Hz = distorted playback and possible crash | ddb-decoders | fix-by-design | Native mono MP3 at 11,025 Hz preserves gapless length and matches an independent PCM oracle; four seeks match linear playback. No physical ALSA or visualizer coverage for this fixture. | Implemented |
| #2797 | Feature request: audio channel muting | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #2788 | Request: Upload each (or at least the most recent) releases to Github Release Page | packaging | optional-module | Use distro updates and local release artifacts; other channels are not required for Fedora or Arch. | Planned |
| #2787 | Feature request: save multiple tabs as one playlist | ddb-playlist | default-feature | Round-trip the named format and regress path resolution relative to its original location. | Planned |
| #2784 | [Request] merge all selected tracks into one file when converting | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #2782 | [Request] Scrollbar Auto Hide - New Feature? | ddb-gtk4 | optional-module | Default behavior unaffected when the optional desktop or visualization behavior is disabled. | Planned |
| #2768 | gtkui: autosort is not triggered when dragging items to another play list | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2764 | [BUG] Windows 10 fails to play anything. | ddb-output-pipewire | dropped-legacy | A native Windows audio backend is a post-1.0.0 task. | Deferred |
| #2756 | [Feature request] Fill tags based on filename | ddb-tags | default-feature | Compiled filename templates have a reviewed preview, one-use apply ticket and checked tag writes. | Implemented |
| #2754 | [Feature request] Add "resizable" or "lock" property for playlist column | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2752 | [Feature request] Avaliability of "Refresh cover art" action for hotkey binding | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2748 | Separating config files by plugin | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2745 | Feature request: Cue sheet blacklist and whitelist | ddb-cue | default-feature | Check the resulting track ranges and fields, including alternate encodings, embedded versus external selection and RG preservation. | Planned |
| #2741 | Feature request: import existing playlists | ddb-playlist | default-feature | Round-trip the named format and regress path resolution relative to its original location. | Planned |
| #2734 | Make the playling visible as an option in View Menu -&gt; PlayList | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2710 | Media library viewer displaying large album covers in a grid (like foo_facets) | ddb-medialib | default-feature | GTK virtual album cover grid and folder tree operate with local artwork. Embedded artwork and all view options are not verified. | Implemented |
| #2708 | feature request: queue files in directory and play selected | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2706 | Enhancement: Create new playlist by dragging a folder into the playlist manager | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2681 | Rating metadata remapping for various file / tag formats | ddb-tags | default-feature | Expose a normalized 0–5 metadata rating and the corresponding 0–1 MPRIS user rating; container-specific mappings remain subject to round-trip fixtures. | Implemented |
| #2671 | CLI seeking support | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #2668 | Feature request - To stop playing music in x minutes | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2606 | feature request: fuzzy search bar: would be crazy good for quick music selection. | ddb-core | default-feature | In a private GTK session, fuzzy search tolerates a typo and activates the matching playlist entry by stable ID. | Verified |
| #2588 | [Request] Customizable Playlist browser widget | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2579 | Enqueue shouldn't steal focus | ddb-app | fix-by-design | Enqueue IPC does not raise the window. | Planned |
| #2566 | [Feature request] Love Button for last.fm | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #2544 | (Feature request) Do not play again already played random albums | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2537 | add state of creation to filetag | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2530 | (feature) metadata properties extra functions | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #2522 | Radio not displaying album art | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2511 | Improvement: drag and drop a file on the main window should open the file | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2502 | Cannot make shortcut with Meta key | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2498 | Oga files don't play unless they're renamed to 'ogg' or 'opus' | ddb-decoders | fix-by-design | Native Ogg Vorbis probes as `.oga` or without an extension and reproduces its length and seeks. This evidence does not cover native Ogg Opus. | Implemented |
| #2490 | How to get internet radio station id from stream metadata | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #2483 | Queue manager available? | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2475 | Cuesheet loading order | ddb-cue | default-feature | Check the resulting track ranges and fields, including alternate encodings, embedded versus external selection and RG preservation. | Planned |
| #2470 | request: show multiline comments in scrollable textarea | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2464 | Highlight new tracks | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #2440 | Add to Playlist by Right Click | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2435 | [Feature request] Last.fm scrobbler API v2 support: to submit both artist and album artist tags | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #2398 | Toggle to swap artist and song title for streaming radio? | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #2393 | Filter playlist on ID3 tags | ddb-core | default-feature | The live filter accepts tag-scoped expressions; a configurable multi-pane faceted browser is not implemented. | Implemented |
| #2386 | Noise after sharp disconnect | ddb-audio | fix-by-design | Exercise rate boundaries, jitter and disconnects under variable render buffers while keeping the UI tap independent. | Planned |
| #2383 | Any way of increasing prebuffer length? | ddb-audio | default-feature | Verify hot swap, buffering limits, rate-change recovery and explicit fallback with deterministic outputs. | Planned |
| #2377 | [Feature Request] Run command on song change | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #2372 | Implementing a crystalizer and stereo plugins? | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #2365 | Recently added and recently played autoplaylists | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2359 | Converter preset titles with reserved filesystem characters prevent save | ddb-converter | fix-by-design | Changing a preset title must not change or escape its storage path. | Planned |
| #2356 | ReplayGain scanner won't use all cores | ddb-rg | default-feature | Parallel album scanning equals the serial reference, including scoped CUE ranges; full GTK scan dialog parity is pending. | Implemented |
| #2350 | Mac: Track properties don't update immediately after Apply is pressed | ddb-gtk4 | dropped-legacy | Do not reproduce Windows- or Cocoa-only implementation behavior in GTK4. | Planned |
| #2348 | Linux: deadlock after ALSA plugin fails to find a suitable output format to play the file | ddb-output-alsa | fix-by-design | Verify typed negotiation/EBUSY failures and recovery at the saved audio position. | Planned |
| #2347 | Image & cuesheet: Replaygain not written to cuesheet | ddb-cue | default-feature | At 7b51c96, GTK analyzed frames 3200–192000 (end exclusive) in a single-image external CUE, wrote only track 02 gain and peak, then reloaded that row. CP1251, CRLF, album tags and FLAC were unchanged. Vorbis-comment CUE read/write tests do not establish embedded GTK write-back. | Implemented |
| #2344 | Selection properties GUI module: please make text selectable | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2336 | Wrong bitrate for MP3 files with CBR | ddb-decoders | fix-by-design | Compare codec selection, rate, valid sample bits and independently measured length or bitrate as appropriate. | Planned |
| #2333 | A possible way to prevent lockups of some external DACs | ddb-audio | default-feature | Verify hot swap, buffering limits, rate-change recovery and explicit fallback with deterministic outputs. | Planned |
| #2332 | [feature request] VST plugin host | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #2329 | Playlist selection jumps to the next track and back during handling of an unplayable network stream | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2316 | More consistent colour override behaviour | ddb-gtk4 | default-feature | Persist custom grouping independently of whether grouping is enabled; separate grouping identity from display text; apply each configured bar and highlight style. | Planned |
| #2314 | Replace intltool with gettext | packaging | fix-by-design | No intltool or Autotools dependency. | Planned |
| #2287 | Swapping tracks in shuffle mode doesn't change position in internal playlist | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2281 | [feature request] middle click on album art - open image with default viewer | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2275 | [feature request] deadbeef appimage | packaging | optional-module | Use distro updates and local release artifacts; other channels are not required for Fedora or Arch. | Planned |
| #2259 | Saving large playlists might interrupt playback | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2245 | PREGAP in cue sheet is ignored | ddb-cue | fix-by-design | Checked exact INDEX 00 and synthetic PREGAP separately across consecutive ranges and file boundaries. | Verified |
| #2236 | A way to show original radio station title instead of currently playing song info | ddb-vfs | fix-by-design | Use a stalled/disconnected test stream or missing file and check timely typed results with no stale events. | Planned |
| #2195 | Feature Request: m3u playlist converter windows-&gt;linux format | ddb-playlist | default-feature | Round-trip the named format and regress path resolution relative to its original location. | Planned |
| #2187 | After resorting playlist a selected/playing track is not visible | ddb-core | fix-by-design | Exercise the corresponding revision, queue, seek or restore invariant without touching the audio callback. | Planned |
| #2183 | Request for reordering items in context menu | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2182 | [Feature Request] "AAA" mode | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2170 | Random mode accross all playlists | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2169 | MOGG file format support | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2158 | Add configurable colors for Selected Playing track background / foreground | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2131 | Load .cue file when opening large wav/flac/ape directly. | ddb-cue | default-feature | CLI opened a FLAC image and automatically exposed exactly the tracks from its sibling sheet. | Verified |
| #2130 | [Feature Request] Support FluidSynth for MIDI | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2124 | Playback position should move to next track following "Stop after current" event | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2122 | Equalizer as just another customizable control. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2116 | [Feature Request] Expanded view of multi-value tag fields | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #2086 | [Feature Request] Mod3 / Hyper key recognition. | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2085 | ListenBrainz Plugin | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #2084 | Combine Pause and Play in tray | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #2077 | Playing a missing file from playlist cache results in a confusing error | ddb-vfs | fix-by-design | Use a stalled/disconnected test stream or missing file and check timely typed results with no stale events. | Planned |
| #2073 | Make Pause visibly dark if a song is playing and can be stopped. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2048 | Add "repeat album" option | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #2046 | [Feature request] .sid files support for "STIL.txt" | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2043 | ahx and fc13/fc14 format support | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #2018 | [Feature Request] Override GTK theme on all parts of application | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #2012 | DSD plays at 16 bit resolution on Linux when 32 bit format is available | ddb-dsd | fix-by-design | FIR writes F32/S32 and preserves significant low bits; synthetic SNR and delay-aligned exact PCM seek verified. | Verified |
| #2007 | Add command line option to resume playback only if paused or stopped | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #1999 | [Feature request] m-TAGS support | ddb-tags | optional-module | Use fixture sidecars, tracker metadata or the configured metadata provider only when enabled. | Planned |
| #1992 | [Feature request] loop/shuffle button | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1988 | [Feature request] auto name playlists in the playlist browser | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #1983 | Add M3U track listing support for multi-track game-music-emu formats | ddb-playlist | optional-module | Read the gated ASX or NEZ variant and check station URI or subsong timing. | Planned |
| #1976 | Keep Album Art Until Next Album Is Loaded | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #1972 | Changing ALSA resampling option only takes effect on the next track, instead of immediately | ddb-output-alsa | fix-by-design | Verify typed negotiation/EBUSY failures and recovery at the saved audio position. | Planned |
| #1962 | Add a way to manually select character encoding of CUE files when opening them in UI | ddb-cue | default-feature | Per-source encoding can be supplied to the CUE engine; negative and override fixtures are tested. | Implemented |
| #1948 | [Feature request] Add support for iso.flac, iso.ape, rar.ape, rar.flac | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #1938 | please support chinese .cue files or Add files detect .cue files encoding | ddb-cue | default-feature | GBK and Windows-1251 sidecars autodetect; CLI opened synthetic GBK without manual override. | Verified |
| #1931 | Feature request: Make column configuration playlist specific | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1921 | More EQ bands/parametric EQ needed | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #1916 | Change plain search to fuzzy search | ddb-core | default-feature | Query terms can span tag fields and ignore repeated whitespace, with an explicit fuzzy mode. Core and GTK search tests exercise the same query implementation. | Verified |
| #1883 | How to stop the JACK server automatically when the music stops? | ddb-audio | dropped-legacy | Do not control the JACK server from the player; only release streams the player owns. | Planned |
| #1859 | Feature request: Silence removal plugin | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #1858 | Feature request: Guess metadata from filepath | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #1839 | ALSA: Provide option to release device when sampling changes | ddb-output-alsa | default-feature | Exercise native device/format transitions and compare hardware PCM precision. | Planned |
| #1812 | Number of plays counter | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #1798 | Feature request - Option to save playlists using relative paths | ddb-playlist | default-feature | At 7b51c96, GTK Save As with Write relative paths stored relative audio and CUE paths in JSON and two relative entries in PLS. Reopening PLS resolved both; the Core relocation test also reopened JSON after moving the media tree. Ordinary Save after restart is not a persistent relative-path policy. | Verified |
| #1744 | GME: Can't play certain SAP files correctly, requires a new plugin using libASAP | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #1734 | Identify and separate custom fields of metadata in multi-track file | ddb-cue | default-feature | Check the resulting track ranges and fields, including alternate encodings, embedded versus external selection and RG preservation. | Planned |
| #1725 | Supporting external command line decoders | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #1713 | custom command, convert audio file and cp all *jpg files of that audio folder to a dir simultaneously | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #1689 | Tray icon: Bind any (extra) mouse button to action | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #1684 | Converter doesn't support copying album art to converted files | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #1682 | Indicate playback status in the tray icon | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #1669 | Remove from queue command line option | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #1663 | Fragmented AAC MP4 (dash ftyp) support | ddb-decoders | default-feature | Probe the named media fixture and compare format, duration and PCM reference. | Planned |
| #1653 | DSD DoP support - encapsulate DSD in PCM, for sending to external DAC | ddb-dsd | default-feature | Both DoP wire widths, marker continuity under underrun and DSP bypass verified on the software output. Physical DAC lock not tested. | Implemented |
| #1650 | Mac OS: playlists not exposed to VoiceOver and missing button labels | ddb-gtk4 | dropped-legacy | Do not reproduce Windows- or Cocoa-only implementation behavior in GTK4. | Planned |
| #1631 | MQA support | ddb-audio | optional-module | Enable only explicitly; preserve the exact PCM/DSD paths. | Planned |
| #1611 | Improve deletion warning of tracks that are excerpts of a single ripped file | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1608 | Statusnotifier plugin doesn't work in Ubuntu/Unity, MATE 1.18, LXDE, KDE [tray, statusicon] | ddb-desktop | fix-by-design | SNI runs on the desktop service without a GTK status icon. Wayland tray host behavior is not verified. | Implemented |
| #1606 | StatusIcon is not displayed in GNOME + Wayland | ddb-desktop | fix-by-design | The optional SNI integration avoids the GTK status icon and degrades when no watcher owns the bus name. A live tray host is not verified. | Implemented |
| #1604 | GTKUI: "Save playlist as..." dialog doesn't have any way of selecting output format, except manually entering the file extension | ddb-gtk4 | default-feature | At 7b51c96, selecting PLS instead of M3U8 in GTK Save As suggested second.pls without typing. Accepting it wrote a parsed PLS v2 file with two entries; reopening restored both. | Verified |
| #1603 | FFMPEG tag writing | ddb-tags | default-feature | Trailing ID3 write/read preserved the generated DSF audio payload. | Verified |
| #1590 | Converter: add an option to strip or escape Windows/Samba reserved characters from filenames | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #1585 | Support extended PCM format handling, like foobar's decode postprocessor service | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #1577 | Statistics in "Properties" tab of "Track properties" menu | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #1570 | Option: preload whole track to RAM | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #1556 | Title formatting 2.0 in shellexec | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #1548 | Page Up & Page Down in playlist seem to be hardcoded at 10 lines. | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #1545 | Ability to make background transparent, even false transparency would be great | ddb-gtk4 | optional-module | Default behavior unaffected when the optional desktop or visualization behavior is disabled. | Planned |
| #1526 | Adding new option: open containing folder | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1502 | gtkui: Themeable playlist tabs | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1494 | Is there an option to switch deadbeef to mono? | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #1489 | Add an option to prevent window size changing | ddb-gtk4 | optional-module | Default behavior unaffected when the optional desktop or visualization behavior is disabled. | Planned |
| #1482 | Tray Icon: Ability to customize menu | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #1462 | Customize which fields are shown in the status bar | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1364 | gtkui: use JSON format for layout config and move the configuration to a separate file | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1362 | gtkui: add saving and loading of UI layouts | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1296 | audio plugins should be automatically switch to available sound server. | ddb-audio | default-feature | Verify hot swap, buffering limits, rate-change recovery and explicit fallback with deterministic outputs. | Planned |
| #1254 | 24-bit TAK play as 32-bit, which causes converted files to be 32 bit as well | ddb-decoders | fix-by-design | Compare codec selection, rate, valid sample bits and independently measured length or bitrate as appropriate. | Planned |
| #1230 | converter: The WAVE extensible header should be used for anything &gt;16bps or &gt;2 channels | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #1220 | option to sort by "adding date" | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #1217 | Wavpack hybrid: better display of codec type when using .wv+.wvc? | ddb-decoders | default-feature | Probe the named media fixture and compare format, duration and PCM reference. | Planned |
| #1201 | Tags not working for .wav files | ddb-tags | default-feature | WAVE RIFF INFO field write and read passed on a synthetic file. | Verified |
| #1189 | Per-track EQ settings | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #1183 | vis glitch: large audio buffer (or low samplerate) leads to low-frequency visualization updates | ddb-audio | fix-by-design | Exercise rate boundaries, jitter and disconnects under variable render buffers while keeping the UI tap independent. | Planned |
| #1176 | rightclick menu on freespace in playlist | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #1164 | Allow defining a set of default tags | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #1131 | Proposal for finding local album covers based on complex mapping from track metadata to local file paths | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #1116 | Make the converter utilize all available CPU cores | ddb-converter | default-feature | Bounded parallel WAVE export, order, abort cleanup and metadata staging pass. Other encoders and full GUI parity are pending. | Implemented |
| #1109 | Feature Request: Third-party plugins browser and installer. | ddb-plugin-api | dropped-legacy | No legacy dynamic C plugin download, loader or plugin-store administration. | Planned |
| #1093 | deadbeef --nowplaying: Support for "paused" status | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #1086 | Add build in file browser; plugin one is not being fixed anymore | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1064 | MTP portable device support | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #1057 | Port foo_dsp_fsurround FreeSurround component (source code available) | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #1043 | Please separate color settings for tabs and playlist columns | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #1031 | writing album art into tags | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #1024 | fetch album art via ffmpeg plugin | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #1017 | Last played tracks log | ddb-core | default-feature | Actual GTK at 1ed3f42 shows persisted time-ordered CUE history in the Design pane and View dialog; explicit replay uses exact EntryId/range, absent entries stay unavailable, and Clear is confirmed and durable. Final reference comparison remains open. | Implemented |
| #999 | Play files without extensions? | ddb-decoders | default-feature | Probe the named media fixture and compare format, duration and PCM reference. | Planned |
| #986 | [GTK] Automatic tab name | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #984 | Allow editing metadata for chained OGG files (subtracks) | ddb-tags | fix-by-design | Edit only the chosen chained Ogg logical stream and compare the others. | Planned |
| #980 | config files, seperate runtime info from setup info | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #978 | Feature: certain combinations of receivers/wiring/speakers require custom channel remap | ddb-dsp | fix-by-design | Check that views share the volume curve and that rear channels map correctly. | Planned |
| #965 | Some MP4/AAC codings don't play gapless | ddb-decoders | fix-by-design | Trim MP4 AAC delay and padding exactly once and compare the decoded frame count. | Planned |
| #950 | Cross-fading | ddb-audio | optional-module | Enable only explicitly; preserve the exact PCM/DSD paths. | Planned |
| #949 | Lock playlist (prevent changes) | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #938 | .hvl - hively tracker decoder port | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #918 | ISO9660 VFS plugin | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #909 | A-B repeat feature | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #906 | Converter don't show converting progress | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #905 | Create new playlist after dragging a folder onto tab bar | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #861 | Load artwork in hidden subfolders | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #858 | Create a button for playback/looping mode switching. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #848 | Ability to lock column set and sorting in song list | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #838 | auto-playlist for all music | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #837 | CUETools возможности | ddb-cue | default-feature | Check the resulting track ranges and fields, including alternate encodings, embedded versus external selection and RG preservation. | Planned |
| #835 | Select/Return Current Playlist and Index from Command Line | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #825 | Support for Monkey’s Audio APL link files | ddb-cue | default-feature | Check the resulting track ranges and fields, including alternate encodings, embedded versus external selection and RG preservation. | Planned |
| #817 | Постановка на паузу при активации screensaver'а (блокаровании экрана) | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #808 | add shuffle folders mode | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #794 | Support for unofficial ID3v2-frame TSO2 | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #791 | track properties: add next/prev buttons, show full file path above tabs | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #778 | add a function to write output to disk | ddb-audio | optional-module | Enable only explicitly; preserve the exact PCM/DSD paths. | Planned |
| #767 | Расширить эквалайзер в области низких частот | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #764 | Add presets to converter plugin UI | ddb-converter | default-feature | Exercise batch cancellation, output format, filename collision policy, progress and tag/art round trip. | Planned |
| #758 | Alsa output - show only HW cards | ddb-output-alsa | default-feature | Exercise native device/format transitions and compare hardware PCM precision. | Planned |
| #744 | Индикация включения опции "Остановить после текущей" | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #743 | Плейлисты m3u с относительными путями к файлам | ddb-playlist | default-feature | Round-trip the named format and regress path resolution relative to its original location. | Planned |
| #741 | Daemonize | ddb-app | default-feature | Run and control a single headless server from a second process. | Planned |
| #726 | tell user about wrong last.fm password | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #724 | Add sort by file modification time | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #722 | Search for playlist entries with wildcards or/and regex. | ddb-core | default-feature | GTK playlist search exercises separate wildcard and regex queries against the same multi-track fixture. | Verified |
| #721 | Rename playlist title on a double click. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #705 | add and option to force 32bit float output to the driver, with the conversion done before softvolume | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #690 | Adding music folder renders deadbeef window unusable while scanning | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #686 | Shellexec and multiple selected files | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #683 | SACD ISO Playback | ddb-dsd | default-feature | Raw stereo and six-channel SACD areas: exact packet seeks, stable stream selection and text. DST is not supported. | Implemented |
| #680 | add option to align column title with its contents | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #679 | Deadbeef needs USF/miniUSF support | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #676 | Dynamic and soundfont loading? | ddb-decoders | optional-module | Probe for the requested optional codec and compare its reference playback or report unsupported. | Planned |
| #675 | stop after queue | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #674 | add option to delete empty folder after deleting files | ddb-gtk4 | optional-module | Default behavior unaffected when the optional desktop or visualization behavior is disabled. | Planned |
| #671 | радиостанции из плейлистов asx | ddb-playlist | optional-module | Read the gated ASX or NEZ variant and check station URI or subsong timing. | Planned |
| #670 | Option to prevent suspending | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #669 | media library | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #664 | icecast directory | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #661 | Add Playback Follows Cursor Checkbox | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #657 | DeaDBeeF Pro SLS Support | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #655 | "Add to another playlist" action / context menu item | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #654 | Monitor changes in a folder | ddb-medialib | default-feature | Check scanning, symlink handling, grouped queries, paged cover grids and a live selection list. | Planned |
| #651 | Длительность альбома / группы треков | ddb-core | default-feature | Group headings total track lengths without claiming a full duration when some entries lack a known length. | Verified |
| #645 | Please add --start-stop in the same way as --play-pause | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #642 | Keyboard shortcuts for tab navigation | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #638 | xspf playlist support | ddb-playlist | default-feature | Round-trip the named format and regress path resolution relative to its original location. | Planned |
| #637 | File renaming based on tags | ddb-tags | default-feature | Round-trip typed ordered values and compare the item-specific fields and unchanged audio payload. | Planned |
| #634 | playback for MP3 in WAV (RIFF) container | ddb-decoders | default-feature | Probe the named media fixture and compare format, duration and PCM reference. | Planned |
| #631 | MilkDrop visualization plugin | ddb-gtk4 | optional-module | Default behavior unaffected when the optional desktop or visualization behavior is disabled. | Planned |
| #630 | LIRC remote control support | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #627 | Tab with the playback queue | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #625 | GVFS support | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #621 | UPnP server | ddb-desktop | optional-module | UPnP streaming requires explicit enablement and shares only configured tracks; no LAN server by default. | Planned |
| #611 | Add order and looping buttons on menu bar | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #610 | Option "Edit Column-&gt;Alignment-&gt;Middle" | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #609 | place cursor at top when adding folder | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #603 | Play item in context menu | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #602 | add support for --queue to specific playlist | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #601 | auto name playlist after opening files (with cue) | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #595 | Small floating window with control buttons | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #594 | add muzicbrains support with extended GUI | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #592 | Double click on a blank playlist to add a directory | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #591 | include a checkbox in the file dialog to keep it open after adding a file/selection, a la audacious | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #590 | Noise shaping / dithering when reducing signal bit depth | ddb-dsp | optional-module | Use the corresponding effects, postprocess or depth-reduction fixture only when enabled. | Planned |
| #584 | Jamendo support | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #583 | An option to create a new playlist automatically when adding files or folders | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #576 | Choice of views like Foobar Layout Quick setup | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #574 | Add ability to rename a radio station in the playlist, and ignore the original name that comes from the server | ddb-vfs | default-feature | Check HTTP/ICY metadata, station identity, prebuffer cap and directory parsing with local data. | Planned |
| #569 | Close playlist on double-click. | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #568 | add apev2 read/write support to GME and DUMB plugins | ddb-tags | optional-module | Use fixture sidecars, tracker metadata or the configured metadata provider only when enabled. | Planned |
| #564 | Увеличить максимальную громкость | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #563 | Остановка воспроизведения после выбранного трека | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #562 | Play automatically when I add a playlist | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #552 | Save album art to folder | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #551 | drag'n'drop from the search results | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #546 | [Last.fm plugin] add scrobbler "loved track" feature | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #544 | Всплывающее окошко при изменении громкости | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #543 | Per-playlist sorting / playback options | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #540 | Prefetch all album covers in a given playlist / library, and store in disk cache - without waiting until they become visible | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #539 | Немедленное воспроизведение несмотря на общее кол-во файлов | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #538 | Larger display of song time/position | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #537 | поддержка DAAP (расшаривание медиа через LAN, как в iTunes) | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #532 | Multiscrobbling in last.fm scrobbler | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #525 | Can't use addition mouse buttons as hotkeys | ddb-gtk4 | default-feature | Check the item-specific GTK interaction, typed core action, retained layout or format prompt with stable IDs. | Planned |
| #521 | Add console option for hidding to tray | ddb-cli | default-feature | Run the requested control command over the private socket and check the resulting snapshot. | Planned |
| #520 | add search box to main window | ddb-gtk4 | default-feature | The main playlist has an inline live search. The GTK regression observes its filtered rows and checks activation after switching playlists. | Verified |
| #519 | Управление выбором обложки альбома (screenshot incl.) | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #518 | separate grouping string and display string | ddb-gtk4 | default-feature | Layout accepts independent group-key and label title formats; regression keeps one group for tracks with different display tags and selects its most common label. | Verified |
| #516 | Do not change th position of cursor when jumping in playlist | ddb-gtk4 | fix-by-design | Test focused/empty/large GTK lists and verify responsive operations under controlled changes. | Planned |
| #515 | Possibility to use PCM instead of software mixer | ddb-output-alsa | default-feature | Exercise native device/format transitions and compare hardware PCM precision. | Planned |
| #514 | Streamripper plugin | ddb-vfs | optional-module | Resolve or record the requested source type only when its provider is enabled. | Planned |
| #510 | Плагин audio limiter | ddb-dsp | default-feature | Measure response, gain and channel mapping; check per-track state with PCM only. | Planned |
| #504 | Remove dead and duplicate items feature | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #503 | Play Last.fm radio streams | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #502 | Disable cover art for single file | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #498 | Возможность изменить действие по скроллу на статусной иконке | ddb-desktop | default-feature | Check the named SNI, shortcut, artwork or explicit local action under a controlled desktop bus. | Planned |
| #497 | сообщение о выходе новой версии | packaging | optional-module | Use distro updates and local release artifacts; other channels are not required for Fedora or Arch. | Planned |
| #496 | Last.fm: store tracks on disk for later submission | ddb-desktop | optional-module | Verify consent and graceful behavior when the host/provider or extension is unavailable. | Planned |
| #495 | Список последних плейлистов | ddb-core | default-feature | Assert the item-specific playlist ordering, identity, persistence or transport behavior on deterministic state. | Planned |
| #494 | Discogs Tagger | ddb-tags | optional-module | Use fixture sidecars, tracker metadata or the configured metadata provider only when enabled. | Planned |
| #203 | Reload data for cue sheet | ddb-cue | fix-by-design | Reload from the original sheet with track-title precedence and replace only matching subtracks. | Planned |

## Open and closed unmerged pull requests

| ID | Topic | Owner | Disposition | Acceptance check | State |
| --- | --- | --- | --- | --- | --- |
| #3411 | gtkui: save playlists back to their file, and add Save Playlist As | ddb-playlist | default-feature | At 7b51c96, loading a second playlist created a named tab; reopening it switched tabs. Dirty Close prompted, Undo restored clean Close, and origin changes stayed local to the saved tab. At 75a5f24 lossy exports warned and retained dirty state across restart. Save errors and portal chooser behavior still need GUI checks. | Implemented |
| #3392 | playlist: autosort newly added tracks by default | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3367 | Let the gtk3 plugin build with clang-23. | ddb-gtk4 | dropped-legacy | Exclude GTK3 build or Cocoa-only behavior. | Planned |
| #3347 | UI improvements | ddb-dsp | fix-by-design | Verify defaults and ReplayGain fallback with an explicit, non-Cocoa path. | Planned |
| #3335 | cocoaui: let playlist key events fall back to menu shortcuts | ddb-gtk4 | dropped-legacy | Exclude GTK3 build or Cocoa-only behavior. | Planned |
| #3319 | Add threshold config options for prev_or_restart action | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3196 | gtkui: fix auto-naming playlists regression (#3195) | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #3192 | Opus artwork | ddb-tags | default-feature | A generated Ogg Opus cover was extracted byte-for-byte; native playback codec coverage is separate. | Verified |
| #3164 | Add a listenbrainz submission plugin | ddb-desktop | optional-module | ListenBrainz is opt-in and can retry through the offline queue. | Planned |
| #3129 | adplug: update upstream library and add OPL synth options | ddb-decoders | optional-module | Probe optional decoders in the configured build and verify native preference and availability. | Planned |
| #3119 | Tests: add .gitignore | ddb-integration | fix-by-design | Reproducing tests is deterministic, checks status and writes no repository artifacts. | Planned |
| #3118 | formatting: run clang-format | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #3115 | support relative paths when loading DBPL playlists | ddb-playlist | default-feature | Opened all eight relative rows of the original DBPL v1.2 fixture without importing the fixture into the project. | Verified |
| #3073 | Update docs | packaging | default-feature | Build commands and dependencies in README work in a clean container. | Planned |
| #3067 | Add an "enqueue" action to the context menus | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #3056 | Update deadbeef.desktop.in | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #3041 | Update translators.txt | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2981 | Remove the register keyword in C++ code | ddb-decoders | dropped-legacy | Do not carry legacy codec build switches or vendor patches into the Rust workspace. | Planned |
| #2978 | tf: implement and test $get(), $put(), and $puts() | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2977 | package: ship common.h, too | ddb-plugin-api | dropped-legacy | Rust contracts replace C plugin metadata/SDK. | Planned |
| #2946 | adplug: Fix compile error with C++17 | ddb-decoders | dropped-legacy | Do not carry legacy codec build switches or vendor patches into the Rust workspace. | Planned |
| #2941 | Fix for Dockerfile smell DL3009 | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #2906 | Feature/multithreaded converter | ddb-converter | default-feature | Parallel WAVE conversion and cancellation pass; not all original encoder presets are implemented. | Implemented |
| #2883 | Load artwork from parent folder | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #2862 | Fix "make check" failed | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #2839 | gtkui: improve sort by custom dialog | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2817 | wip: F/plt sortby date | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2770 | gtkui: autosort after dropping files into playlist | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2749 | streamer: stop after current now works like fb2k (#2124) | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2686 | gtkui: extend gui syntax with a label item | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2624 | pulse: try to use sample rates above 192kHz if possible | ddb-output-pipewire | default-feature | `tests/live_pipewire.sh --hires` verifies actual 384/768 kHz graph rates, S32LE quad format and a finite render/drain in a private software graph. Physical clock switching remains unverified. | Verified |
| #2614 | Update ko.po | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2613 | Update LINGUAS | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2580 | netbsd build warnings/errors fixes | packaging | dropped-legacy | Do not port NetBSD/OpenBSD build or Autotools patches or history-only resynchronization; preserve separately mapped Linux behavior. | Planned |
| #2572 | aac: fix division by zero on malformed mp4a atoms with 0 sample_rate | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #2557 | pltbrowser: re-enable inline plt name editing | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2515 | ID3v2 frame sizes are before unsynchronisation | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #2431 | Add macos menu bar icon to toggle play/pause | ddb-gtk4 | dropped-legacy | Exclude GTK3 build or Cocoa-only behavior. | Planned |
| #2395 | main: fix hang when no gui available | ddb-app | fix-by-design | Simultaneous starts produce one server; no absent-display hang without explicit headless mode. | Planned |
| #2340 | New AAC and Ogg Encode profiles update | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #2338 | Update faac and ogg converter config profiles | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #2315 | hotkeys: don't fire global hotkeys with the system typematic | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #2311 | Ignore duplicate items | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2310 | fix potential buffer overflow in on_group_by_custom_activate | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2302 | rg scanner: updates now identical files in all playlists | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2299 | gtkui: add "Remove dead items" feature; fixes half of https://github.… | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2289 | unmark ddb_playback_state_t as deprecated | ddb-plugin-api | dropped-legacy | Rust contracts replace C plugin metadata/SDK. | Planned |
| #2263 | WIP: Test Fix for #1602 | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #2238 | gettext/intl fixup | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #2230 | Two new play modes | ddb-core | optional-module | Enable filtered next-track behavior with artist and rating fixtures. | Planned |
| #2228 | aac: If no AAC tracks were found, close the .mp4 file before returning | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #2223 | Masively update for translation. | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2190 | Implement remaining string title formatting funcs | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2178 | Automatic playlist sorting | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2150 | Replaygain dialogs enlarged | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2146 | gtkui: Play next song when current removed from disc | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2114 | Estonian translation | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2103 | tf: implement $stripprefix and $swapprefix | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2102 | coreaudio: when picking samplerate, compare to the next nearest, not itself | ddb-output-pipewire | dropped-legacy | CoreAudio not ported; native Linux negotiation compares supported tuples. | Planned |
| #2096 | cocoaui: Shrink album art to fit if it is taller than the reserved space | ddb-gtk4 | dropped-legacy | Exclude GTK3 build or Cocoa-only behavior. | Planned |
| #2089 | tf: Allow arbitrary strings in %tracknumber% and %track number% | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2078 | *regression* - actually make the back button play the previous track | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2075 | lastfm: fix scrobbling when skipping tracks and playing the same track | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #2058 | Add Windows support | ddb-app | dropped-legacy | A Windows port and Windows icons are out of scope. | Planned |
| #2055 | Update README.md | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #2027 | configure.ac: Fix autoreconf. | packaging | dropped-legacy | Do not port NetBSD/OpenBSD build or Autotools patches or history-only resynchronization; preserve separately mapped Linux behavior. | Planned |
| #2026 | po: Fix pl.po. | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #2009 | Correct signed-unsigned char conversion. | ddb-decoders | fix-by-design | Do not carry signed C character arithmetic forward; compare notice-preserving Rust codec byte parsing and check supported architectures. | Planned |
| #1949 | alsa: fix for very hires audio | ddb-output-alsa | fix-by-design | ALSA software null accepts 384 kHz packed 24-bit and a short final write. Physical rate, readiness and xrun recovery are unverified. | Implemented |
| #1946 | Update zh_TW.po | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #1929 | junklib: add more id3 field mappings | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1922 | Update extra.c | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #1918 | Update sv.po | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #1917 | Fix signed char errors on ARM/PPC, fix GCC 7 warnings | ddb-decoders | fix-by-design | Do not carry signed C character arithmetic forward; compare notice-preserving Rust codec byte parsing and check supported architectures. | Planned |
| #1901 | fix #1900 | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1865 | fix invalid desktop file | assets | fix-by-design | Launcher names, action groups and X11 identity match the binary. | Planned |
| #1852 | Add M_PI definition to files, where it can be missing | ddb-rg | fix-by-design | Use Rust constants for scan math and verify finite reference outputs. | Planned |
| #1847 | Added option for showing playing status on tray icon (initial sketches, need help) | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1843 | Check for zlib when gme plugin is selected | ddb-decoders | dropped-legacy | Do not carry legacy codec build switches or vendor patches into the Rust workspace. | Planned |
| #1833 | process cue files internally / get rid of the cue playlist plugin | ddb-cue | fix-by-design | One source model/track range builder handles native binary FLAC CUESHEET, textual embedded CUE and sidecars. | Verified |
| #1819 | Changing design of the seekbar | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1816 | main: call pl_init() after conf_init() | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1776 | tf: $repeat should accept zero repeat count | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1765 | basic cue sheet syntax checking | ddb-cue | default-feature | The CUE parser reports unknown directives separately and still returns indexed tracks. | Implemented |
| #1760 | tf: added $len and $len2 | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1754 | Fixed compile warnings | ddb-core | fix-by-design | Build Rust title formatting under the supported compiler and regression-test the expression grammar. | Planned |
| #1751 | Update README.md | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #1710 | fix: notifications | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #1707 | fix column format index for year on edit | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1705 | Added a translateable AppData file for Linux software galleries | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #1704 | Fixed serious compiler warnings | ddb-decoders | fix-by-design | Do not carry signed C character arithmetic forward; compare notice-preserving Rust codec byte parsing and check supported architectures. | Planned |
| #1703 | Fix regression in trkproperties | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1698 | Increment playlist column format index | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1686 | notify: Add support for non-legacy artwork plugin | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1676 | Fix plugin actions internationalization | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1649 | Improve translation | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #1647 | Minor tweaks taken from OpenBSD port of deadbeef | packaging | dropped-legacy | Do not port NetBSD/OpenBSD build or Autotools patches or history-only resynchronization; preserve separately mapped Linux behavior. | Planned |
| #1643 | start playing in stopped state on TOGGLE_PAUSE (fix issue #1642) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1640 | Issue 1562 | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1639 | convgui: a bit more verbose status display | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #1638 | add OpenBSD sndio backend | ddb-output-alsa | dropped-legacy | BSD sndio is not a Linux backend. | Planned |
| #1636 | $replace formatting function | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1634 | converter: build fix | ddb-converter | dropped-legacy | No old C build patch. | Planned |
| #1632 | Title Formatting in the encoder command line | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #1625 | Avoid mktemp and use mkstemp instead | ddb-converter | fix-by-design | Concurrent output collisions, source alias and error cleanup do not corrupt input or prior output. | Planned |
| #1619 | Fix build failures on armv6 | ddb-decoders | fix-by-design | Do not carry signed C character arithmetic forward; compare notice-preserving Rust codec byte parsing and check supported architectures. | Planned |
| #1563 | Few questions | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1546 | artwork: fix album art retrieval for m4a files. | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #1527 | ffmpeg: enumerate all extensions supported by ffmpeg. | ddb-decoders | optional-module | Probe optional decoders in the configured build and verify native preference and availability. | Planned |
| #1524 | Support webm in ffmpeg plugin. | ddb-decoders | optional-module | Probe optional decoders in the configured build and verify native preference and availability. | Planned |
| #1519 | Update deadbeef.desktop.in | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #1516 | Tokenised playlist search | ddb-core | default-feature | Tested tokenized queries across tag fields, quoted terms and tag-scoped terms. The GTK inline filter consumes the same matcher. | Verified |
| #1495 | Assorted FreeBSD fixes | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #1488 | gtkui: splitter: add children always with resize property set to FALSE | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1446 | Allow empty button labels for button widgets | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1441 | hotkeys: reload metadata from playlist tabs now reloads whole playlist (fixes #1424) | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1434 | Fix useless warnings for non-existing menus. | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1423 | ffmpeg: also split track into track/number, closes #1209 | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1410 | gtkui: make DB_EV_FOCUS_SELECTION work properly again, fix some cursor and scroll edge cases | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1402 | gtkui: make DB_EV_FOCUS_SELECTION work properly again | ddb-gtk4 | fix-by-design | Route selection-focus events only to the active list without losing its cursor. | Planned |
| #1395 | Cleaning conditional directives that break statements. | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #1392 | gtkui: fix jerky scrolling when resizing at the end of the listview | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1375 | gtkui: playlist message handling and sorting, search window, cursor following, playlist column editing | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1366 | Fix for segfault on "refresh coverart" | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #1359 | pulseaudio: fix double free in pulse_setformat() | ddb-output-pipewire | dropped-legacy | No direct PulseAudio backend; retain repeated-open behavior in the native replacement. | Planned |
| #1355 | Use XDG_RUNTIME_DIR for IPC socket (Bug #1353) | ddb-cli | fix-by-design | The same private per-user runtime socket supports GUI and headless use and does not dirty configuration. | Planned |
| #1344 | gtkui: playqueue removal on context menu, fix for #1335 | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1343 | fix playitem copy, allow playitem drop onto tab | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1339 | Fix precedence of album artist variants, add BAND | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1333 | gtkui: playlist autoresize | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1315 | gtkui: fix playlist header redraw after resize, fix horizontal scrollbar misdraw, change scrolling steps | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1314 | Playlist | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1312 | Refine behaviour of the mouse in the playlist header | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1300 | tf: add %date% | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1276 | Sync | packaging | dropped-legacy | Do not port original build system or upstream C-tree synchronization. | Planned |
| #1275 | Release pulseaudio instance when pausing and stopping. Closes #1218 | ddb-output-pipewire | default-feature | Private PipeWire with a software sink exercised pause/close/reopen; the playback engine tests resume from a released output. | Verified |
| #1274 | Fix some compiler warnings and make format of %playback_time% consistent with %length% | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1262 | tf: add $cut() (identical to $left()) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1261 | tf: add %directoryname% and %path% | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1260 | tf: add %filename% and %filename_ext% | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1253 | statusnotifier: fix crash when re-enabling plugin | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #1250 | Fix for uninitialized GError | ddb-desktop | fix-by-design | Re-register cleanly, bound work, avoid duplicate events and retry reporting only when enabled. | Planned |
| #1249 | Statusnotifier fixes | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1246 | Statusnotifier | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1243 | KDE5 Plasma system tray support | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #1240 | vorbis: respect --disable-vorbis | ddb-decoders | dropped-legacy | Do not carry legacy codec build switches or vendor patches into the Rust workspace. | Planned |
| #1222 | ddbtabstrip: add min/max tab size as #defines in header (no more change to ddbtabstrip.c req'd) | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1216 | gtkui: use column alignment also on column headers | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #76 | pltbrowser: avoid flickering on playlistchange, some minor refactoring and fix ddbtabstrip not being updated on column sort | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #70 | flac: support non-byte-aligned bit depths | ddb-decoders | default-feature | Reference PCM is bit-identical for valid 16/20/24/32-bit FLAC after exact seeks, including the wide side channel. | Verified |
| #69 | converter 2.0 | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #67 | coverart: fprintf-&gt;trace | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #66 | Converter 2.0 | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #62 | Converter | ddb-converter | fix-by-design | Concurrent output collisions, source alias and error cleanup do not corrupt input or prior output. | Planned |
| #38 | Remove trailing whitespaces | docs | dropped-legacy | Formatting-only change to original C code; Cargo fmt governs the replacement. | Planned |
| #24 | fix UA "Shuffle albums" translation | assets | default-feature | Keep translator credit and validate the applicable locale translations, including runtime selection and independent stable action IDs. | Planned |
| #14 | Merge pull request #3 from Alexey-Yakovenko/master | packaging | dropped-legacy | Do not port NetBSD/OpenBSD build or Autotools patches or history-only resynchronization; preserve separately mapped Linux behavior. | Planned |

## Merged reference pull requests

| ID | Topic | Owner | Disposition | Acceptance check | State |
| --- | --- | --- | --- | --- | --- |
| #3416 | vfs_zip: add lazy zlib zran checkpoints for fast seeking in deflated entries | ddb-vfs | fix-by-design | Verify archive seeks or asynchronous source operations without discarding the intended behavior. | Planned |
| #3415 | vfs_zip: use zip_fseek() for O(1) seeking on uncompressed (ZIP_STORED) entries | ddb-vfs | fix-by-design | Verify archive seeks or asynchronous source operations without discarding the intended behavior. | Planned |
| #3412 | Support scrolling the macOS volume slider | ddb-dsp | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3410 | junklib: fix reading, writing and converting the ID3v2.2/2.3 date | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #3409 | gtkui: name the playlist after the loaded file (fixes #3402) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3407 | junklib: add option to read and write ID3v2 TPE2 as album artist | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #3405 | gtkui: medialib: fix long freezes when the list is rebuilt | ddb-medialib | fix-by-design | Do not enumerate collapsed descendants eagerly. | Planned |
| #3399 | Validate SHN channel count and block size, fix long2d overflow | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #3398 | Bounds-check WMA Pro/Voice codec-specific data length | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #3397 | Fix integer overflow in ALAC allocate_buffers() | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #3393 | playlist: autosort newly added tracks | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3390 | Increase maximum APEv2 frame size | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #3385 | gtkui: medialib: show album art on tracks (None / Folders / Tracks / Folders and tracks) | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3384 | gtkui: add Track Cover Art playlist column | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3381 | Added a config field to lyrics plugin to search lyrics in specific fields. | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #3380 | lyrics: fall back to "unsynced lyrics" when there is no "lyrics" field | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #3378 | wavpack: simplify DSD compatibility handling | ddb-dsd | fix-by-design | Native raw, Fast and High DSD preserve bit coordinates across a mixed stream; synthetic stereo bytes and seeks match `wvunpack`. Multichannel compressed groups and full PCM parity remain unverified. | Implemented |
| #3377 | Language override preferences for Windows and Linux | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3376 | metacache: shrink the string header | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #3375 | cocoaui: allow dragging tracks from playlist into other apps | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3373 | cocoaui: add "Enqueue incoming files by default" option to preferences | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3372 | mp4: write tmpo, cpil and pcst as integers, so that iTunes can see them | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #3371 | cocoaui: allow pasting clipboard contents in external apps | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3370 | wavpack: add native DSD DoP output | ddb-dsd | default-feature | Compare normalized DSD samples and DoP wire payloads against reference bytes. | Planned |
| #3363 | sid plugin: Allow selecting clock speed | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3345 | Fix ReplayGain fallback behaviour #3323 | ddb-dsp | fix-by-design | Verify defaults and ReplayGain fallback with an explicit, non-Cocoa path. | Planned |
| #3340 | po: Enable Georgian translation | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3312 | ffap: fix aligned memory free on windows | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3295 | gtkui: Build fix | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3289 | Fix nightly build badges | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3283 | medialib requires jansson as well | ddb-medialib | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3279 | gtkui: Make seekbar respond only to primary mouse button | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #3278 | gtkui: Implement mouse forward and back buttons | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3271 | gtkui: prevent total playtime from being cast to int (fixes #3270) | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #3260 | build(deps): bump dawidd6/action-download-artifact from 3 to 6 in /.github/workflows | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3255 | cocoaui: Modernize DdbTabStrip look - Part 2 | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3253 | Error and continue loading other plugins for #3241 | ddb-plugin-api | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3248 | Adds mode for album art widget: Mix of playing/selected track | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3247 | Stop after queue | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3246 | Action for opening preferences with DSP tab selected | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3245 | Ability to copy field in the selection properties widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #3243 | cocoaui: Modernize DdbTabStrip look. | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3242 | Expose config saving/loading widgets in the GTKUI API | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3239 | cocoaui: Set Application category to Music | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3238 | Change padding for Lyrics view on Mac | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3237 | cocoaui: Improve Liquid Glass icon. | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3236 | cocoaui: Add Sidebar toggle button and tracking separator | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3234 | cocoaui: Use SafeArea Layout Guide for sidebar. | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3233 | cocoaui: Fix extra NSSplitView subviews present in hierarchy | ddb-gtk4 | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #3230 | Add an "enqueue" action to the context menus of files and directories | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #3224 | Add option to always resume session in paused state (fixes #3222) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3216 | Install Inno Setup on windows runner | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3210 | Windows: update dispatch (fixes #3202) | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3189 | Check for equality of the APE frames count to zero | ddb-decoders | fix-by-design | Validate codec format, rate and allocation bounds and release source resources on failure. | Planned |
| #3181 | Update .desktop file with `StartupWMClass` | assets | fix-by-design | Launcher names, action groups and X11 identity match the binary. | Planned |
| #3167 | Windows: update dispatch + include version in executable properties | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3163 | Add ffmpeg plugin on Windows (fixes #3159) | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3131 | fix plt_load_from_buffer | ddb-playlist | fix-by-design | DBPL base path and selected-range export are scoped to user intent. | Planned |
| #3128 | fix #3127 (autosort) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3125 | fix: test script doesn't fail if output directory already exists | ddb-integration | fix-by-design | Reproducing tests is deterministic, checks status and writes no repository artifacts. | Planned |
| #3124 | fix: test for arm64 architecture properly in MP3DecoderTests | ddb-integration | fix-by-design | Reproducing tests is deterministic, checks status and writes no repository artifacts. | Planned |
| #3117 | fix: playlist plugins were not saving ranges correctly | ddb-playlist | fix-by-design | DBPL base path and selected-range export are scoped to user intent. | Planned |
| #3101 | ffmpeg: update API to support FFMPEG 7 | ddb-decoders | optional-module | Probe optional decoders in the configured build and verify native preference and availability. | Planned |
| #3092 | deadbeef.h: fix too early deprecation of streamer_get_playing_track | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3076 | plugins: cdda: cdtext: Try reading magic track 0 first for album artist / title | ddb-vfs | optional-module | Check CD text, charset and exact per-sector seek only when provider is enabled. | Planned |
| #3042 | Correct email adress Luna Jernberg | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3037 | Windows branch update | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3015 | Plugin directory selection fixes | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3010 | notify: restore mechanism for reusing notifications (fixes #2996) | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #3007 | feat: commands for next/previous album that respect shuffle settings | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #3005 | .gitignore: add build/ testbuild/ dist/ dirs | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #3004 | tests: refactor build logic into a Makefile | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2999 | Windows fixes for argument parsing and portaudio | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2998 | tests: propagate exit code from running tests properly | ddb-integration | fix-by-design | Reproducing tests is deterministic, checks status and writes no repository artifacts. | Planned |
| #2989 | Fix deadbeef.desktop launcher | assets | fix-by-design | Launcher names, action groups and X11 identity match the binary. | Planned |
| #2988 | dsp: fix memory leak in DoP code | ddb-audio | fix-by-design | No temporary allocation in the passthrough render callback. | Planned |
| #2984 | Feature/tf get put | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2980 | test: restore cpp libs even if tests fail | ddb-integration | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2979 | test: allowing selecting test suites | ddb-integration | default-feature | Test suites are selectable. | Planned |
| #2972 | Fix typos | ddb-cue | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2957 | configure: Use AC_SYS_LARGEFILE | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2954 | Add experimental DoP support. | ddb-dsd | default-feature | Compare normalized DSD samples and DoP wire payloads against reference bytes. | Planned |
| #2952 | Add bit depth override option. | ddb-dsp | default-feature | Measure selected valid precision and independent tempo/pitch behavior. | Planned |
| #2945 | Flip ignore_archives value when setting from flags. | ddb-vfs | fix-by-design | Verify archive seeks or asynchronous source operations without discarding the intended behavior. | Planned |
| #2938 | Cast to long long when printing %lld | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2935 | cocoaui: fix "Show in Finder" context menu item | ddb-gtk4 | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2907 | check_dir: mkdir first and if EEXIST check stat (avoid races conditions) | ddb-converter | fix-by-design | Concurrent output collisions, source alias and error cleanup do not corrupt input or prior output. | Planned |
| #2902 | Fix access to 'stock' string past scope | ddb-converter | fix-by-design | Concurrent output collisions, source alias and error cleanup do not corrupt input or prior output. | Planned |
| #2900 | cocoaui: add "Show in Finder" context menu item | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2896 | Shuffle before play | ddb-core | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2891 | oss: cleanup the header handling | ddb-output-alsa | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2876 | cocoaui: fix centered artwork (try 2) | ddb-desktop | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2875 | cocoaui: fix artwork center and right align when using high DPI displays | ddb-desktop | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2874 | Fix the build for clang 16 | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2868 | Fix building with GNU intl | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2867 | junklib: Do not define LIBICONV_PLUG for OpenBSD | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2866 | Make sure to unlock the mutex in conf_free() before calling mutex_free() | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2863 | Fix "make check" failed | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2861 | Fix build with ffmpeg 5.0+ | ddb-decoders | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2859 | Fix the build with musl | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2854 | Fix Windows build + small fixes | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2840 | gtkui: improve sort by custom dialog | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2834 | actionhandler ask for confirmation to remove playlist. | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2821 | add selection metadata widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2811 | Increase by 4 the maximum album art file size | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2800 | gtkui: fix race condition in artwork cache | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2730 | gtkui: fix subgroup titles being truncated at the wrong width | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2728 | windows_postbuild: add gdk-pixbuf dependencies | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2725 | gtkui: Use symbolic icons on GTK3 for the DSP tab toolbar | ddb-dsp | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2723 | glade: fix typecast for combo box code generator | unassigned | pending | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2722 | gtkui: redesign dsp tab with toolbar | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2718 | gtkui: Set plugaction object data again after refactoring | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2715 | gtkui: fix tabstrip colors to match theme unless overridden | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2714 | Listview header render code and get_tab_under_cursor fix | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2713 | gtkui: add missing g_string_free for plugin_report handler | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2712 | gtkui: fix keyboard nav on tabstrip | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2707 | gtkui: add new playlist button tweaks | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2705 | gtkui: add new playlist button for tabstrip | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2699 | new tasks.json format for vscode | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2693 | gtkui: add popup menu for volumebar in non-design mode | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2691 | gtkui: extend gui syntax with label item | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2688 | windows-installer: allow non-administrator install (fixes #2683) | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2687 | gtkui: implement scale property for DdbVolumeBar | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2673 | exec_cmdline implementation + small fixes | ddb-cli | default-feature | Execute control and relative volume actions over IPC. | Planned |
| #2672 | Medialib build and artwork fixes | ddb-medialib | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2660 | Updated ffmpeg plugin to implement decoder2 API | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2659 | Update OPUS plugin to implement decoder2 API | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2653 | medialib: fix linux build | ddb-medialib | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2652 | do not explicitly link kqueue library for libdispatch | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2642 | Implement column alignment for cocoaui on medialib branch | ddb-medialib | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2617 | Update ko.po | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2616 | Update translators.txt | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2615 | Update LINGUAS | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2607 | gtkui: 'Add To Front Of Playback Queue' option in right-click dialog | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2600 | Update translators.txt | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2595 | Sanitize paths for artwork-legacy | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2587 | gtkui: Add scroll event handler to seekbar widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2586 | gtkui: accept drag and drop on main window | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2585 | Non-modal preferences dialog | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2581 | Fix typo in the changelog | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2577 | windows_postbuild: fix parsing for unresolved libs | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2576 | sndfile: clean up sndfile_free. | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2575 | sndfile: inital support of RIFF tags. | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #2567 | tftintutil: add byteindex for pango attributes | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2562 | tf: ignore whitespace args to $rgb | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2561 | gtkui: don't render dimmed/colorized text on selection | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2560 | gtkui: use shared code to parse dim/rgb escape sequences | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2559 | gtkui: sorth plugin list alphabetically | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2558 | gtkui: ellipsize value column in track properties | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2556 | gtkui: fix missing transient for playlist rename dialog | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2555 | gtkui: tweak focus rect for playlist tab | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2554 | gtkui: fix entry_dialog positioning | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2553 | gtkui: focusable playlist tabs with keyboard support | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2552 | gtkui: Don't confirm remove playlist if empty | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2551 | gtkui: fix rename the right plt_idx | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2550 | add action_rename_current_playlist | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2549 | gtkui: plugin report menu item | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2546 | gtkui: group title dimmed/colorized text support | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2545 | tf: Implement $rgb() function | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2543 | hotkeys: Previous or restart current rack action | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #2542 | premake5: export all symbols on windows | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2541 | Upload artifacts with github actions | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2539 | gtkui: New plugin preferences UI | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2533 | junklib: add support for disc subtitle tags in ID3 and APE tags | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #2527 | psf: fix getting a relative directory error on windows | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2526 | psf module small fixes | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2513 | fixed typos | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2510 | premake script update | packaging | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2489 | gtkui: Update titlebar based on TF update interval | ddb-core | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2488 | gtkui: add parent menu for widgets | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2486 | Add two generated files to .gitignore | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2485 | New vscode debug config for autotools builds | packaging | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2480 | Windows branch update | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2478 | gtkui: fix logwindow/widget scroll detection | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2476 | gtkui: Fix warning when there is no log action | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2473 | main: Make socket path use XDG_RUNTIME_DIR if set again | ddb-cli | fix-by-design | The same private per-user runtime socket supports GUI and headless use and does not dirty configuration. | Planned |
| #2472 | gtkui: fix file filter for the GtkFileChooserNative implementation | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2467 | Prevent leaking file descriptors when loading and playing ALAC files | ddb-decoders | fix-by-design | A synthetic native 24-bit ALAC file decodes and seeks bit-exactly; an instrumented media source is dropped once on both successful playback and failed decoder open. | Verified |
| #2447 | medialib: windows clang support | ddb-medialib | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2445 | medialib: get medialib building and running on Linux | ddb-medialib | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2443 | travis: cancel windows build if make fails | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2441 | Linux: Move files to trash | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2422 | artwork: more updates | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2421 | artwork small fixes | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2419 | Windows branch merge | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2410 | travis: add missing VERSION variable | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2405 | Add windows build to travis | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2404 | Windows branch update | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2379 | Windows branch merge | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2376 | alac: fix for no decoder config | ddb-decoders | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2366 | Add last_modified title format keyword | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2363 | Add soundtouch to premake / windows_postbuild fix | packaging | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #2352 | fix syntax error in deadbeef.h | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2341 | New AAC and Ogg Encode profiles update | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2337 | vfs_curl: SHOUTcast server support | ddb-vfs | default-feature | Read split HTTP/ICY records with identical audio and station metadata. | Planned |
| #2334 | Windows branch merge | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2328 | artwork-legacy: add fallback to *.png | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2318 | Illumos/SVR4 build fixes | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2300 | Improved remove playlist feature | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2288 | rg scanner: time calculation bug fixed | ddb-rg | fix-by-design | Drive scan progress from frame counts. | Planned |
| #2270 | Better Remove From Disk | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2269 | streamer: fix allocation size | ddb-audio | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2265 | windows: is_relative_path fix for windows | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2260 | gtkui: fix a couple of issues in the playlist menu that were introduced with the autosort and duplicate playlist features | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2255 | premake5: add missing wcwidth | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2251 | Track Gain All Unscanned Files In Playlist | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2243 | Bugfix for #2231 | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2226 | Values from selection_playback_time are not rounded | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2222 | Path raw fix | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2219 | Add playback_time_ms title format keyword | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2214 | fix artwork ifdef position | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2210 | Start minimized to tray | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2194 | Title formatting, Part 2 | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #2161 | volume command line argument supports increment format #2005 | ddb-cli | default-feature | Execute control and relative volume actions over IPC. | Planned |
| #2156 | gtkui: fixes crash when removing playlist widget from layout | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2155 | Windows branch update | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2153 | gtkui: GNOME is phasing out AppMenu so we check if desktop prefers to… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2152 | gtkui: use newer GTK popup menu apis for correct behavior under wayla… | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2151 | gtkui: restore window position relative to the monitor DeaDBeeF is cu… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2149 | gtkui: refactor out gtkui_thread function as the UI never ran in its … | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2147 | gtkui: fix missing bits since switching from name to id for output_pl… | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2142 | gtkui: Fix errors when certain playlist bitmaps are missing. | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2141 | gtkui: Fix performance regression with some tall album art images | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2135 | gtkui: scale album art to largest dimension | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2088 | Update WildMidi plugin to support ".midi" extension as well as ".mid" | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2069 | flac/junklib/vorbis/mp4tagutil: format replaygain tags correctly | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #2068 | artwork: added relative path support in the image mask | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #2065 | Fix use-after-free bug | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2061 | Fix scrolling with arrow keys with pinned nested subgroups | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2057 | alsa: fix a missing mutex unlock | ddb-output-alsa | fix-by-design | Readiness at hi-res rates and no stuck lock after an output failure. | Planned |
| #2044 | Implement subgroups for GTK | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #2035 | Move fopen out of pl_lock in decoders | ddb-vfs | fix-by-design | Verify archive seeks or asynchronous source operations without discarding the intended behavior. | Planned |
| #2031 | Move from deprecated function get_plugin_dir() | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2028 | Makefile.am: Fix distcheck. | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2024 | gtkui: another round of transient-for fixes | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #2023 | gtkui: use single-linked list for output device names | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2016 | gtkui: Ensure single-instance | ddb-app | fix-by-design | Simultaneous starts produce one server; no absent-display hang without explicit headless mode. | Planned |
| #2014 | gtkui: move wingeom_restore call after window_init_hooks | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2010 | streamer: fix signalling of DB_EV_PAUSED | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #2008 | premake: Add missing rules for aac plugin and glib-compile-resources | ddb-decoders | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1993 | Fixed GTK3 warning | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1981 | Fix for issue #1979 | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1969 | Update medialib.c | ddb-medialib | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1967 | Set plugins API to newest for all plugins | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1966 | hotkeys: exclude 'Toggle In Playback Queue' from playlist menu | ddb-core | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1965 | gtkui: exclude 'Remove Track(s) from playlist' from playlist drop-down menu + update api version | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1964 | gtkui: splitter: Use smaller handle size in locked mode and refactor some of the code | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1963 | gtkui: log_window: use the same shadow type as the log_view widget | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1939 | Chinese Po File Translation completion | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1936 | rename start/end sample variables back to 0.7.2 names to avoid breaking API | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1935 | Revert "support showing subindexes as separate tracks in playlist" | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1925 | cue: style fixes... | ddb-cue | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1924 | cue: map SONGWRITER &gt; composer | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1888 | cocoaui: dnd visual line indicator | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1878 | More work on dnd in the CocoaUI | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1870 | Add DB_ACTION_NOT_FOR_PLAYLIST flag | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1869 | main: fix when executable in path | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1868 | main: rework directory search | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1864 | Update build status link | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1863 | gtkui: fix behaviour when clicking in empty listview region | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1855 | cdda: convert cd text if it's not UTF-8 | ddb-vfs | optional-module | Check CD text, charset and exact per-sector seek only when provider is enabled. | Planned |
| #1850 | travis: require sudo for linux build | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1848 | conf: release lock after failing to load config | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1828 | rg_scanner: add makefile | ddb-rg | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1827 | hotkeys: add "move tracks up/down" option | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1821 | gtkui: fix background rendering of playlist rows on GTK3 | ddb-gtk4 | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1818 | cue: ISRC only applies to the current track | ddb-cue | fix-by-design | Scope ISRC to its track and apply nonzero image origin exactly once. | Planned |
| #1813 | (cdimage+cue) support showing subindexes as separate tracks in playlist | ddb-cue | optional-module | Expose subindexes as markers without adding unintended subtracks. | Planned |
| #1810 | main: implement --volume command line option, Fixes #1785 | ddb-cli | default-feature | Execute control and relative volume actions over IPC. | Planned |
| #1809 | add cue playlist plugin (tracks/cdimage+cue support) | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1807 | gtkui: use raw value column instead of display column when saving met… | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1806 | Losslessly reduce the size of SVG images. | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1804 | hotkeys: Add "Add/Remove From Playback Queue" option | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1803 | gtkui: add hotkey for track properties | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1801 | pltbrowser: add option to disable double-click playlist switch | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1799 | gtkui: use GtkApplication model | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1795 | gtkui: fix group spacing calculation during resize | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1794 | junklib: integrate the USLT tag with trkproperties | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1790 | add linux task to vscode config | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1789 | gtkui: refactor preset column types code | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1786 | gtkui: add even argument to column data draw functions | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1781 | gtkui: add sort format to columns | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1780 | gtkui: don't use pango's alpha attributes | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1777 | tf: implement $pad and $pad_right | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1775 | gtkui: fix transient map for add location dialog | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1773 | Cuesheet commands are not case sensitive | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1772 | gtkui: add groups spacing preferences item (fixes #1745) | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1771 | gtkui: allow double-clicking plugins in list to open config dialog | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1770 | tf: fix typo in HAS_DIMMED macro | ddb-core | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1769 | gtkui: fix vertical separator in preference dialog | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1767 | better way to handle "extra tags" from cue sheets (and support more t… | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1764 | gtkui: added support for dim and bright text in playlist columns | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1762 | tf: added $len | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1759 | tf: added $insert | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1757 | tf: added $repeat | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1756 | generate "Total tracks" field from cuesheet (closes #640) | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1752 | support SONGWRITER tag in cue sheet (closes #844) | ddb-cue | default-feature | Parse item-specific CUE syntax, source references, fields and markers without leaking scope. | Planned |
| #1748 | Gtk log viewer | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1742 | blargg_endian: Fails to build on non-x86 with musl | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1732 | Add zh_CN localization into deadbeef.desktop.in | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #1720 | gtkui: display total time of selected tracks in the statusbar (Closes: #1575) | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1697 | fix and enhance deadbeef.desktop.in | assets | default-feature | Validate the launcher and localized AppStream data with the correct MIME and queue actions. | Planned |
| #1687 | junklib: split disc into disc/number for APEv2 tags | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1683 | cocoaui: Working dnd | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1664 | search: minor performance improvement | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1656 | Add ability to copy(duplicate) a playlist | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1655 | add year to column dropdown options | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1654 | trkproperties: use correct playlist to build track list | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1652 | gtkui: don't expand help link widget in add/edit column dialog | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1651 | gtkui: don't expand help link widget in group by dialog | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1645 | deadbeef.h: add logging api with va_list parameters | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1641 | add option to start in tray: tray.start_minimized | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1635 | convgui: mp4 tag checkbox | ddb-tags | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1633 | %_playlist_name% in title formatting | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1614 | cdda: fix error in sector counting after seek | ddb-vfs | optional-module | Check CD text, charset and exact per-sector seek only when provider is enabled. | Planned |
| #1584 | junklib: Fix for strict aliasing in compilation, prevents | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1583 | Liboggedit: Fix an outstanding serial number issue. | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #1573 | gtkui: add support for dragging playlist items from deadbeef to other… | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1566 | Fix some untranslateable strings and use more consistent naming in Rename Tab and Playlist dialogs | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1558 | gtkui: add copy/paste support | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1557 | Create help.zh_TW.txt | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1544 | gtkui: add new splitter widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #1540 | tf: Implement $num(n,len) (fixes #1279) | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1508 | aac over https fixes | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1484 | Associated deadbeef with the currently supported filetypes. (osx/cocoaui build) | packaging | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1477 | gtkui: fix crash because of uninitialized playlist | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1476 | gtkui: fix column auto resizing when deadbeef launches in maximized mode | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1467 | gtkui: remove debug output | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1453 | Work on cocoaui: File association in finder and converter panel filename preview | ddb-converter | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1448 | osx: Removing define for '/usr/local/bin/' encoder path in OSX. | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1445 | Fix missing conf_unlock() in import_column_config_0_6() | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1440 | Make %album artist% more consistent with foobar2000 and remove some gtk warnings | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1439 | pltbrowser: merge changes from master to disable inline editing because of some issues with GTK+ | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1430 | Create help.zh_TW.txt | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1429 | Update deadbeef.desktop.in | assets | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1428 | Update deadbeef.desktop.in | assets | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1427 | gtkui: pltmenu: use clicked playlist to determine sensitivity of menu… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1422 | Text drawing changes | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1421 | tf: add %date% support and default case when %&lt;name&gt;% has no special handler | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1419 | utf8: return zero from u8_strcasecmp for strings that match exactly | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1417 | gtkui: just draw coverart once at song change | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1414 | gtkui: fix case sensitivity issues and make item order in tabs menu consistent with playlist context menu | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1413 | Minor fixes related to playlist column auto-sizing | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1412 | gtkui: refresh list when (de)selecting in huge playlists/groups instead of updating every single row and fix SHIFT group selection | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1408 | converter: add preview of output files to gtk ui | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1406 | use new get_system_dir API | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1405 | converter: use new tf in default file name | ddb-core | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1404 | converter: fix implicit declaration of plt_unref | ddb-converter | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1401 | pltbrowser: revert previous commit that removed gtk_tree_view_set_rul… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1400 | playlist: only clear existing selection in plt_search_process2 if requested | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1399 | gtkui: (re)fix trkproperties to allow the deletion of fields longer than 4,999 characters | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1397 | gtkui: add listview tooltips for columns and headers which are truncated | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1396 | pltbrowser: disable inline renaming of playlists because of a bug in … | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1393 | gtkui: fix jerky scrolling when resizing at the end of the listview | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1390 | gtkui: auto-resize columns | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1388 | gtkui: add additional ref point (first visible track) to listview scr… | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1387 | gtkui: add additional menu separators in design mode context menu | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1384 | gtkui: make sure to redraw coverart widget when playback stops | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1383 | gtkui: fix drawing wrong row when toggling a group selection, and don't do duplicate draws for row selection changes | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1382 | gtkui: unsort playlist when a sorted column is removed | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1372 | Keep cursor position on playlist sort. | ddb-core | fix-by-design | Verify stable identities, one transaction, safe restore or exact title formatting behavior as applicable. | Planned |
| #1368 | gtkui: Double click on plt tab starts playback | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1356 | prefwin: block signals when initialising dialog | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1352 | gtkui: add widget title at the top of the design mode context menu item and use widget title for new tabs in the tab widget | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1350 | gtkui: add separator to pltmenu and make some pltmenu items insensitive when actions can't be applied | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1349 | gtkui: use separator between tabstrip and listview only in tabbed lis… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1342 | gtkui: completely disable drag and drop support in searchlist | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1338 | gtkui: deselect old selection when cursor follows playback (fixes #1336) | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1334 | oggedit: fix data type issues from libogg | ddb-tags | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1327 | gtkui: faster scrolling with gdk_window_scroll, improve drawng with theme transparency | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1326 | gtkui: fix nits 2 and 3 from issue #1321 | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1325 | gtkui: fix wrong drop pos when hovering album art | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1324 | gtkui: fix wrong track being dropped with drag and drop | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1323 | gtkui: fix crash on empty playlists | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1322 | Playlist column clipping, abstract treeview rendering and button styling | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1320 | Fix some issues with dragdrop position and selection | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1316 | gtkui: fix playlist header redraw after resize, fix horizontal scrolllbar misdraw, change scrolling steps | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1313 | gtkui: refactor and change selection and click handling in listview l… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1303 | Playlist artwork and rendering changes | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1299 | gtkui: fix wrong font description in pref dialog (fixes #1298) | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1295 | gtkui: new column dragging algorithm | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1292 | emit compile warning | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1291 | fix "undefined symbol: avcodec_free_frame avcodec_alloc_frame" with r… | ddb-decoders | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1278 | Fix widget artwork scaling for non-square images | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1271 | Tab widget: Add placeholder tab when last tab gets deleted, and ignore button press events from child widgets | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1269 | tf: use %track number% instead of old %track% in default config | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1268 | pltbrowser: fix memleak | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1266 | gtkui: show number of results in search window title | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1263 | Add a couple new tf fields | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #1252 | Read plugins dir from DEADBEEF_PLUGIN_DIR if available | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1247 | gtkui: fix use after free in column config loading | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1244 | gtkui: listview: always update range of hscrollbar when setting up hs… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1242 | Support for original release date | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #1236 | Refactor album art drawing in listview and expand tabs in gtk3 ui | ddb-gtk4 | default-feature | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1227 | gtkui: set focus to first focusable widget (which is playlist by defa… | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1219 | rename zip_file_t to ddb_zip_file_t in vfs_zip.c to fix build with li… | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1215 | Fix some column resizing bugs and improve performance | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #1213 | fix crash when sort format is NULL, e.g. with album art column | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #1206 | pltbrowser: add playing column and don't activate playlist on right | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #84 | tf: try to extract disctotal from disc field and strip disctotal from di... | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #83 | tf: add greater and strcmp function | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #82 | tf: add left function | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #81 | gtkui: add escaping of " and / in tabs widget, update playlist grouping to support tf and reorder popup menu of tabs widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #80 | gtkui: enable tab widget | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #79 | gtkui: update selection properties on playlistswitch and only react on s... | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #78 | gtkui: fix search_process being called twice for every search entry | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #77 | pltbrowser: avoid flickering on playlistchange, some minor refactoring and fix ddbtabstrip not being updated on column sort | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #75 | pltbrowser: add inline editing and F2 shortcut to edit playlist name | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #74 | pltbrowser: add sorting when clicking column header and fix manual sorting with dnd | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #73 | gtkui: allow font styling of selected and playing track without override... | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #72 | pltbrowser: add more mouse support, make columns configurable, add duration column, hightlight current playlist | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #71 | pltbrowser: switch playlist on drag-motion event | ddb-gtk4 | default-feature | Validate the corresponding tray-free GTK4 layout, row action, theme, localization or dialog. | Planned |
| #68 | coverart: fprintf-&gt;trace | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #65 | Allow decimal semi-tone values in soundtouch | ddb-dsp | default-feature | Measure selected valid precision and independent tempo/pitch behavior. | Planned |
| #64 | converter: skip when destination file is source file | ddb-converter | fix-by-design | Concurrent output collisions, source alias and error cleanup do not corrupt input or prior output. | Planned |
| #63 | cda: fix readpos calculation | ddb-vfs | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #61 | cda: curly brackets, dialog layouts, device parsing | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #60 | converter: add skip option when file exists | ddb-converter | default-feature | Cancellable bounded conversion respecting codec capability, argv templates and overwrite policy. | Planned |
| #59 | artwork.h into install list, improve pref handling and updates | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #58 | musl libc fixes | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #57 | Configurable image for missing artwork, pref dialog, fix for Widget scaling (issues #655, #724, and #1222) | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #56 | pluginconf fixes, cda error handling and drive speed pref | ddb-vfs | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #55 | cda: build changes for libcdparanoia library | packaging | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #54 | cda: use libcdparanoia and make the cddb thread work even if the drive is lost | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #53 | cda: support multiple CD audio drives | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #52 | Allow cdparanoia for ripping CDs (converter) | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #51 | Fix for #1077, add open2 to flac and vorbis, tidy ups in cdda | ddb-vfs | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #50 | cda: alternate metadata | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #49 | artwork: MusicBrainz plus various fixes | ddb-desktop | default-feature | Exercise SNI/artwork/lyrics/notification requests with controlled local fixtures. | Planned |
| #48 | plugins: de-dupe GUI names list (fixes #1188) | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #47 | artwork: small fixes | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #46 | Coverart: don't draw until after image lookup, dynamic pixbuf cache, fix a GDK scaling issue | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #45 | More cover art stuff | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #44 | Coverart, thread safety, pixbuf cache | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #43 | Fix gobject_ref assertion | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #42 | Column grouping in search box | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #41 | Fix crash in gtkui when artwork plugin isn't available and remove unused listview iter | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #40 | gtkui: fix visual artifacts in gtk3 version (album art showed up in stat... | ddb-gtk4 | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #39 | Artwork: reset, shutdown, fixes, and scanning zip files | ddb-vfs | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #37 | Add center alignment to playlist columns and use right alignment in default column set for the duration column | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #36 | gtkui: fix break in config compatibility that was introduced with config... | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #35 | gtkui: draw only one group title when group is pinned and some other min... | ddb-gtk4 | fix-by-design | GTK4 regression for named interaction and focused/selected row identity. | Planned |
| #34 | gtkui: alternate row color only within a group | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #33 | gtkui: add custom colors for playlist columns | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #32 | Remove expired cache pixbuf, don't just ignore it | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #31 | Fix cache reset and expired pixbuf cache (see issue #1179) | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #30 | Artwork fixes | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #29 | Possible freezing fix | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #28 | gtkui: make appearence (fonts/colors) more configurable | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #27 | Stricter mutex protection, fix stdio errors and compiler warnings | packaging | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #26 | Artwork plugin ideas for comment, not ready for release yet | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #25 | Add option to toggle headerbars of selection properties and pltbrowser | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #23 | hotkeys/gtkui: add "skip to ..." entries | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #22 | Float output with conditionals for fixed point and tremor | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #21 | gtkui: set columns of selection properties widget to auto-size | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #20 | Add item column to pltbrowser and frame to pltbrowser and selection properties widgets | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #19 | Fix jpeg CMYK and grayscale transparency, add jpeg bicubic | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #18 | Bilinear downscale tweaks, bicubic, data types. Sanity check needed? | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #17 | albumart.org URL fix | ddb-desktop | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #16 | Artwork resizing | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #15 | Streaming artwork | ddb-desktop | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #13 | Flac bitrate calculation | ddb-decoders | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #12 | Libvorbisfile bug | ddb-decoders | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #11 | Configure changes | ddb-tags | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #10 | Full release of oggedit | ddb-tags | default-feature | Read/write the requested binary or structured tag field without changing the audio. | Planned |
| #9 | Ogg converter presets for Opus and OggFlac | ddb-converter | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #8 | liboggedit build framework | ddb-tags | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #7 | Preserve file permissions from the original file | ddb-tags | fix-by-design | Check old tag representations, binary payloads, bounded reads and preservation after atomic rewrite. | Planned |
| #6 | Fix cuesheets to work when startsample is non-zero (see issue #1082) | ddb-cue | fix-by-design | Scope ISRC to its track and apply nonzero image origin exactly once. | Planned |
| #5 | gtkui: fix calculation of album art column position (hscrollpos was igno... | ddb-gtk4 | fix-by-design | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #4 | Fix crash in stop_after_album_check if next=0 | ddb-core | default-feature | Match item-specific title formatting, playlist, search, history or playback scope against independent expectations. | Planned |
| #3 | gtkui: improve performance of album art drawing in playlist | ddb-gtk4 | default-feature | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |
| #2 | fix missing symbol AudioOutputUnitStart by adding the AudioUnit framework for coreaudio | packaging | fix-by-design | Review the platform-specific patch against its modern Linux replacement before excluding behavior. | Candidate |
| #1 | Drop unused Suggests field in Debian control file. | unassigned | pending | Verify the named behavior on the applicable module and record a reproducible acceptance check. | Candidate |

## Original plugin compatibility

| Original plugin | Owner | Disposition | Acceptance check | State |
| --- | --- | --- | --- | --- |
| aac | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| adplug | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| alac | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| alsa | ddb-output-alsa | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| applemusictap | ddb-output-pipewire | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| artwork | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| cdda | ddb-vfs | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| cocoaui | ddb-gtk4 | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| converter | ddb-converter | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| coreaudio | ddb-output-pipewire | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| dca | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| dsp_libsrc | ddb-dsp | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| dumb | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| fdk | ddb-decoders | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| ffap | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| ffmpeg | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| flac | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| gme | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| gtkui | ddb-gtk4 | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| hotkeys | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| lastfm | ddb-desktop | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| liboggedit | ddb-tags | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| lyrics | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| m3u | ddb-playlist | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| medialib | ddb-medialib | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| mms | ddb-vfs | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| mono2stereo | ddb-dsp | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| mp3 | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| mpris | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| musepack | ddb-decoders | default-feature | Native SV7 stereo and SV8 mono/stereo produce verified frame counts and match an independent FFmpeg PCM oracle after codec priming. Exact seek replays decoder state; older variants and all UI/package paths are not verified. | Implemented |
| notify | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| nullout | ddb-output-null | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| opus | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| oss | ddb-output-alsa | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| pltbrowser | ddb-gtk4 | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| portaudio | ddb-output-pipewire | fix-by-design | Verify equivalent behavior using the native Linux replacement. | Planned |
| psf | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| pulse | ddb-output-pipewire | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| rg_scanner | ddb-rg | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| sc68 | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| shellexec | ddb-desktop | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| shellexecui | ddb-gtk4 | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| shn | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| sid | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| sndfile | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| soundtouch | ddb-dsp | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| supereq | ddb-dsp | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| tta | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| v2m | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| vfs_curl | ddb-vfs | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| vfs_zip | ddb-vfs | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| vorbis | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| vtx | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| waveout | ddb-output-pipewire | dropped-legacy | Exclude this backend, platform API or bundled implementation. | Planned |
| wavpack | ddb-decoders | default-feature | Verify the corresponding supported capability and user entry point. | Planned |
| wildmidi | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |
| wma | ddb-decoders | optional-module | Verify only in the configured feature build, or report unsupported. | Planned |

## Original core and shared code

| Source | Owner | Notes |
| --- | --- | --- |
| src/Apple | ddb-app | Exclude implementation specific to macOS or Windows. |
| src/ConvertUTF | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| src/Makefile.am | packaging | Replace the legacy build instructions with Cargo. |
| src/actionhandlers.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/actionhandlers.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/actionhelp.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/actionhelp.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/buffered_file_writer.c | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| src/buffered_file_writer.h | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| src/cocoautil.h | ddb-app | Exclude implementation specific to macOS or Windows. |
| src/cocoautil.m | ddb-app | Exclude implementation specific to macOS or Windows. |
| src/conf.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/conf.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/coreplugin.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/coreplugin.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/cueutil.c | ddb-cue | Preserve user-visible behavior with Rust ownership and contracts. |
| src/cueutil.h | ddb-cue | Preserve user-visible behavior with Rust ownership and contracts. |
| src/decodedblock.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/decodedblock.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/dsp.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/dsp.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/dsppreset.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/dsppreset.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/escape.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/escape.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/fft.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/fft.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/handler.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/handler.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/junklib.c | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| src/junklib.h | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| src/logger.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/logger.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/main.c | ddb-app | Preserve user-visible behavior with Rust ownership and contracts. |
| src/md5 | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/messagepump.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/messagepump.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/metacache.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/metacache.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/moduleconf.h | ddb-app | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playlist.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playlist.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playmodes.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playmodes.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playqueue.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/playqueue.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/plmeta.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/plmeta.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/pltmeta.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/pltmeta.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/plugins.c | ddb-plugin-api | Preserve user-visible behavior with Rust ownership and contracts. |
| src/plugins.h | ddb-plugin-api | Preserve user-visible behavior with Rust ownership and contracts. |
| src/premix.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/premix.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/replaygain.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/replaygain.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/resizable_buffer.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/resizable_buffer.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/ringbuf.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/ringbuf.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/scriptable | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/sj_to_unicode.h | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| src/sort.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/sort.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/streamer.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/streamer.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/streamreader.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/streamreader.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/tf.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/tf.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/threading.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/threading_pthread.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/u8_lc_map.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/u8_uc_map.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/undo | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/utf8.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/utf8.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| src/vfs.c | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| src/vfs.h | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| src/vfs_stdio.c | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| src/viz.c | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/viz.h | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| src/volume.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| src/volume.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/Makefile.am | packaging | Replace the legacy build instructions with Cargo. |
| shared/README | packaging | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/analyzer | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/ctmap.c | ddb-plugin-api | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/ctmap.h | ddb-plugin-api | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/deletefromdisk.c | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/deletefromdisk.h | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/eqpreset.c | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/eqpreset.h | ddb-dsp | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/filereader | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/growableBuffer.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/growableBuffer.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/mp4tagutil.c | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/mp4tagutil.h | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/parser.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/parser.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/plpaste.c | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/plpaste.h | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/pluginsettings.c | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/pluginsettings.h | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/relocate.c | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/relocate.h | ddb-vfs | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/scope | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/scriptable | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/spectrogram | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/tftintutil.c | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/tftintutil.h | ddb-gtk4 | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/trkproperties_shared.c | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/trkproperties_shared.h | ddb-tags | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/undo | ddb-core | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/vectorscope | ddb-audio | Preserve user-visible behavior with Rust ownership and contracts. |
| shared/windows | ddb-app | Exclude implementation specific to macOS or Windows. |

## Expanded workspace requirements

These local IDs extend the mandatory acceptance checks without renumbering or replacing upstream inventory. Implemented denotes partial or local integration evidence; software samples, GUI, live session and physical outputs are separate conditions. Keep software/physical routes clearly distinguished in test logs.

| ID | Topic | Owner | Disposition | Acceptance check | State |
| --- | --- | --- | --- | --- | --- |
| PW-NATIVE | Native DSD over PipeWire | ddb-output-pipewire | default-feature | Verify SPA exact native tuple, MSB/LSB and signed interleave, exclusive route, selected-sink negotiation including Pro Audio AUX0/AUX1 without remixing, DSF LSB/DFF MSB byte witnesses and no fallback; private manually linked 88.2k words/s software route at 0a38407 captured all 1,441,792 bytes without gaps. The app at 8681c8d also carried the same full payload with BE/+4/AUX0/AUX1 in the private manual-link graph. Policy auto-link and hardware are unverified. | Implemented |
| PW-DOP | Opt-in DoP 1.1 over PipeWire | ddb-output-pipewire | default-feature | Direct S32 software 176.4k/352.8k/705.6k passed; b8dbe66 at 705.6k delivers 706,560 exact frames and independently drains to automatic stop. Actual cd3f103 selects explicit packed-only S24_3LE at 352.8k (354,304 exact frames and EOF); wrong 48k clock refused without media. In 75a5f24 software-only tests, a transition from a qualified rate to observed wrong clock failed in less than 1 ms rather than waiting through the startup grace. Initial unknown/wrong clock still waits without submitting media. Hardware and real session-manager routes remain separate. | Implemented |
| DSD-PCM | DSD to 64-bit FIR-decimated PCM | ddb-dsd | default-feature | Actual 2011803 Sound settings: DSD64 Auto produced 88.2-kHz F32; explicit 16:1/50 kHz produced 176.4-kHz F32 after restart. Incompatible 32:1/50 kHz failed explicitly. Native DSD/DoP bypass unchanged; DSP/hardware comparison remains separate. | Implemented |
| ALSA-DIRECT | Exclusive direct ALSA DSD and DoP | ddb-output-alsa | default-feature | Require the actual opened hardware PCM handle for native DSD, validated DoP, and strict PCM. Private tests refuse software aliases without frames or fallback; physical endpoint and DAC evidence remain open. | Implemented |
| SIGNAL-PATH | Live source, DSP, wire and sink diagnostics | ddb-audio | default-feature | Exact and rejected routes observed privately; live Null and wrong-clock GTK tests cover clicked active/rejected states. No inference of hardware bit integrity from unknowns. Final GUI comparison remains open. | Implemented |
| DSP-PEQ | Parametric EQ and AutoEq/EqualizerAPO import | ddb-dsp | default-feature | Bounded centered PK/LSC/HSC importer and real playback stage passed reference curves, channel and exact-mode bypass tests. Actual Sound device-profile import/save/restart was exercised at 852e114; full DSP settings and per-track interaction remain open. | Implemented |
| DSP-BS2B | BS2B crossfeed | ddb-dsp | default-feature | Compare reference channel response and parameters; verify mono/non-stereo policy, reset and off-RT rebuild. | Planned |
| DSP-FIR | FIR Convolver WAV import | ddb-dsp | default-feature | Test bounded impulses and all supported channel layouts/rates, verify dry/bypass/latency, off-RT loading and no allocations in processing. | Planned |
| ANALYTICS | Track DR, true peak and integrated LUFS | ddb-rg | default-feature | Independent intersample sine and loudness oracle passed. True peak is unknown at unmeasured rates; DR metric and legacy ReplayGain are separate. GUI properties/columns remain open. | Implemented |
| FLAC-MD5 | FLAC STREAMINFO PCM integrity | ddb-decoders | default-feature | External flac comparisons pass for 16/20/24/32-bit, six-channel and 32-bit joint stereo; independent mismatch/unset/corruption checks pass. Actual GTK Properties verifies a synthetic six-channel file; Cancel re-enables verification, and the file SHA/mtime stay unchanged. Final GUI comparison remains open. | Implemented |
| SMART-LISTS | Bounded dynamic query playlists | ddb-medialib | default-feature | Typed parser and bounded revisioned index validated with a changing synthetic library. Actual GTK create/edit/rescan on c06bb1c used confirmed library facts, preserved the same tab across restart, refused stale reviews and refused queueing a live result. Present in 75a5f24; exact disconnect/offline recovery and final comparative audit remain open. | Implemented |
| LEGACY-MIGRATION | Legacy config, DBPL, columns, TF and EQ | ddb-playlist | default-feature | Exact GTK 75a5f24 verified selected original-format DBPL import, explicit one-preference approval, duplicate refusal and same IDs/ranges/queue after restart, with original bytes unchanged. Column/grouping and Title Formatting settings and loaded EQ remain review-only; complete migration and final audit remain open. | Implemented |
| GUI-METER | VU/Peak/LUFS Design Mode widget | ddb-gtk4 | default-feature | Actual 8f8ba82 Null/Xvfb shows stereo −15 dBFS, approximately 0 VU and −15.1 LUFS from a synthetic calibration signal. All six measured tabs, clearing on pause/stop and reopening Classic were exercised. Final resize/design placement review remains open. | Implemented |
| GUI-EXPANSIONS | GTK entry points for DSP, Smart Lists, verification and migration | ddb-gtk4 | default-feature | Real files and app state, errors and cancellation, presets and saved restart, not placeholder panels; include Phase 4 evidence. | Planned |
| PROBE-AUDIO | Read-only CLI PipeWire and ALSA inventory | ddb-cli | default-feature | Verified private PipeWire advertised 96k PCM and native DSD, synthetic ALSA proc, missing and closed states; no graph mutation or playback stream. Equivalent GUI diagnostics remain to audit. | Implemented |
| REMOTE-OFF | Default-build remote isolation | packaging | fix-by-design | Default manifest/RPM do not enable remote-api, ordinary compiled app opens no listener; Fedora spec and lockfile MSRV audit remain green. | Planned |
| REMOTE-API | Opt-in local Web/WebSocket control | ddb-app | optional-module | Explicit enable for loopback and deliberate LAN auth; origin and bounded-input/connection tests, no arbitrary file/network/execution access, separate MSRV build. | Planned |

| PREROLL-TRANSITION | Per-device 0–1000 ms silence after rate/mode change | ddb-audio | default-feature | Actual 852e114 app queues exact 26,304 zeros for PCM 44.1k→192k at 137 ms; Null confirms frozen playhead. Native BE/LE and both DoP carriers passed private Null byte/marker checks. Real cd3f103 client queued exact 24,167 marked pre-roll + 178,176 media frames, but one isolated downstream graph inserted zeros before the intact final short buffer. Downstream continuity/hardware are open. | Implemented |
| DEVICE-PROFILES | Exact PipeWire and ALSA output profiles | ddb-core | default-feature | Exact private sink test observed different Native/PCM paths with identical media; explicit DoP consent and runtime failure policy are tested. The actual Sound editor saved, reopened and removed a synthetic exact profile without modifying another. In-process switching remains open. | Implemented |
| SPECTROGRAM | Track Spectrogram with high-resolution bandwidth | ddb-decoders | default-feature | Actual track context action covers antiphase PCM, a bounded CUE segment and DSD source/analysis clocks, with disclosed FIR bandwidth and cancellation. Separate live rolling spectrum/spectrogram was verified on real synthetic PCM at 8f8ba82. Final GUI comparison remains open. | Implemented |
| ABX-TESTER | Loudness-matched blind ABX trial | ddb-audio | default-feature | Exact 7195a00 GTK compared two local PCM tracks using shared A/B/X/Y, explicit Replay after EOF, seek, and an aggregate p-value after the final trial; wrong-rate and normal-playing refusals leave transport and controls intact. At 7516dcf a private named PipeWire software route verified one-track active PEQ versus bypass at matched loudness; monitors measured approximately 6 dB contrast at the test frequency. Arbitrary preset pairs and physical output remain outside this evidence. | Implemented |
| DITHER | TPDF and noise-shaped narrowing | ddb-dsp | default-feature | TPDF/noise-shaped statistics, Playback integer narrowing and explicit Converter integer WAVE narrowing have software coverage. A fixed software wire captured deterministic per-mode changes on native S16 after fractional DSP and on F32 to S32, but not on unchanged PCM/F32/exact paths. Wide sources are not silently sent as S16 to a restrictive endpoint. Real Playback and Converter GTK controls exist; their full output-difference and restart matrix remains open. | Implemented |
| CHAPTERS | MKA, M4B, Opus and Ogg chapters | ddb-decoders | default-feature | GTK expanded QuickTime ALAC chapters at 9843856 and single-link Ogg FLAC at 9175c4f (24-bit, two exact native seek suffixes); chained Ogg stayed unsplit. MKA A_FLAC playback passed, as did bounded MKA PCM16/24/32 lengths and far seeks at d9e800d. At 7b51c96 a bounded PCM24 MKA yielded four chapters and two gap rows; independent native PCM matched both GTK seek suffixes. Unknown-size Segment stayed unsplit. At 3a2242c opt-in Opus expanded three short chapters; the default build refused that file. Broader editions and unrestricted Opus remain open. | Implemented |
| BOOKMARK-RESUME | Explicit bookmarks and thresholded position auto-save | ddb-core | default-feature | Actual 730d6a3 GTK sets, restarts, resumes and clears a short track; the Playback tab opt-in 60s threshold autosaves a 70s source. Independent same-URI CUE checks preserve separate ranges/offsets and refuse a range without a point. Stale replaced-file, nonlocal/nonfinite sources and default-off are tested. | Implemented |
| SLEEP-INHIBIT | Optional active-playback D-Bus sleep inhibitor | ddb-desktop | default-feature | Actual GTK toggle persisted in cf15b42. Fake logind FD EOF on Pause/Stop/quit and ScreenSaver fallback cookie release were observed; fallback prevents idle, not system suspend. Real host acceptance remains open. | Implemented |
| GTK-1TO1 | Phase 4 per-feature wired GTK acceptance before final RPM | ddb-gtk4 | default-feature | For every applicable matrix capability and new or backend-only feature, show actual entry point, working command/result, paired or scenario screenshots with SHA, and repeat fixes; no mandatory missing/blocked/stub rows before final rpmbuild. | Planned |

## Verification scope and remaining work

The rows above report only the applicable evidence. Verified software output does not establish physical DAC behavior.
Measured single-track ReplayGain write-back was exercised in the real GTK Audio Analysis dialog. On a whole local FLAC, only the confirmed track comments change; album tags and audio bytes are preserved. For an explicitly referenced local external CUE, a separate scope notice identifies the sheet. The exact Windows-1251/CRLF witness at 5b53482 inserted or replaced only the selected track's two REM values; the audio files and playlist state remained unchanged until an explicit Apply Reload, and playback and replaced-source guards refused writes. This is not verification of bulk album write-back or embedded CUE updates.

Current integration suites exercise exact FLAC seeks with and without seek tables; embedded and sidecar CUE; bit-identical contiguous image playback; DoP marker continuity and DSP bypass; uncompressed SACD; WAVE export; and IPC/process lifecycle. The live PipeWire test uses a private software sink, not a DAC.

The rewrite does not yet provide full original player parity. In particular:

- SACD ISO and DFF DST support independently checked shared-segment DSD64 profiles, including split stereo frame tails in a shared SACD sector and the tested five-channel shared-table layout. Arbitrary multichannel layouts and other compression profiles remain unsupported. MKA chapter import requires a simple supported edition with native A_FLAC exact seek. Other MKA codecs and unsupported editions retain the playable whole-file entry where possible. Native WavPack-DSD raw/Fast/High and Musepack SV7/SV8 were verified on synthetic stereo files; their complete historical-format coverage is not established. APE support is partial; native Opus, trackers and several historical codecs remain unverified. Optional local FFmpeg supplies PCM fallback for verified formats only.
- Physical DoP/native DSD device lock, hot-unplug, highest advertised rates and click-free transitions need an idle compatible device and explicit hardware testing.
- GTK4 parity beyond the tested workflows remains open, including parts of tag editing, conversion dialogs, library/artworks, tray/shortcuts on real desktop hosts and other optional UI panels.
- Title Formatting coverage is a scoped comparison; source-level fixture checks do not cover all original public interfaces. Legacy platforms and APIs marked as dropped are not part of Linux compatibility.

Run `python3 scripts/check-feature-matrix.py` with the original inventory available for a coverage check. The `--release` option additionally rejects pending mandatory upstream and expanded workspace verification. A package build is not evidence of full feature parity.
