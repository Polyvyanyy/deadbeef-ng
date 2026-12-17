# Windows compatibility, after 1.0.0

The 1.0.0 release targets Linux only. There is no Windows binary, installer,
CI job or support claim in this release.

Potential later work:

- Add a Windows audio backend (WASAPI) with an independent format, device
  hotplug and output-recovery test plan. See #2764 and PR #2058.
- Implement the Windows status area and its menu focus behavior (#3025).
- Integrate system dark mode and display-language preferences (#3051, #3049).
- Implement native global hotkeys with the Windows event model (#2806).
- Define a signed installer, CI and upgrade/uninstall workflows. Do not
  infer these from Linux packaging or add unattended browser downloads.

Keep D-Bus, portals, X11, PipeWire, ALSA and Linux filesystem services in
platform adapters. Reuse platform-neutral playback state, codecs, DSP,
playlists, tags and converter logic. Importing Windows-authored playlists
on Linux and generating portable filenames remain in the Linux scope.
