# DeaDBeeF RS 1.0.0

A Linux audio player written in Rust, with built-in modules and a GTK4 front end. It supports PipeWire and direct ALSA, playlists and a media library, CUE sheets and chapters, PCM DSP, ReplayGain, metadata editing, and conversion. It does not load the original DeaDBeeF C plugins.

- [Feature coverage and limits](docs/feature-matrix.md)
- [Changes in 1.0.0](CHANGELOG.md)
- [Release checks and known gaps](docs/release-status.md)
- [Windows follow-up, after 1.0.0](docs/TODO-windows.md)

## Build on Linux

The workspace targets Rust 1.82 and edition 2021. A native desktop build needs GTK4, PipeWire, ALSA, Opus and WavPack development packages. System `ffmpeg` and `ffprobe` provide additional decoders and encoder presets at runtime; no FFmpeg C library is linked. Available formats depend on that system build. The `retro-codecs` feature uses the system libopenmpt and libgme libraries. The `remote-api` feature is optional and does not open a listener by default.

```sh
cargo fetch --locked
cargo build --workspace --release --offline --locked
cargo test --workspace --offline --locked -- --skip live_pipewire
python3 scripts/check-msrv.py --offline
```

Use `deadbeef-rs --probe-audio` to inspect audio capabilities and `deadbeef-rs --help` for the CLI. For example:

```sh
deadbeef-rs --enqueue --playlist "Listening" -- album.cue
deadbeef-rs --nowplaying --nowplaying-tf '%artist% - %title%'
deadbeef-rs --portable="$HOME/music-profile"
```

## Build packages offline

From the release checkout with the locked Cargo cache available, create the two release input archives. They are the same for Fedora and Arch:

```sh
top="$PWD/target/rpm"
mkdir -p "$top/SOURCES" "$top/vendor-stage"
git archive --format=tar.gz --prefix=deadbeef-rs-1.0.0/ \
  -o "$top/SOURCES/deadbeef-rs-1.0.0.tar.gz" HEAD
cargo vendor --offline --locked --versioned-dirs "$top/vendor-stage/vendor" \
  > "$top/vendor-stage/vendor-config.toml"
tar -C "$top/vendor-stage" -cJf "$top/SOURCES/deadbeef-rs-1.0.0-vendor.tar.xz" vendor
```

- **Fedora:** install the spec's build requirements, then run `rpmbuild -ba --define "_topdir $top" packaging/fedora/deadbeef-rs.spec`. The default package recommends `ffmpeg-free`; external encoders are soft dependencies. Optional RPM switches are `--without ffmpeg`, `--with retro_codecs` and `--with remote_api`.
- **Arch:** put both archives next to a local copy of the PKGBUILD, replace the checksum placeholders with `updpkgsums`, then run `makepkg` as a non-root user. Set `DEADBEEF_RS_RETRO_CODECS=1` or `DEADBEEF_RS_REMOTE_API=1` to build the respective optional feature.

See [testing and packaging](docs/testing-and-packaging.md) for reference audio and desktop smoke-test details. Project code is licensed under [MIT or Apache-2.0](LICENSE.md).
