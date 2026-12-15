# DeaDBeeF RS

A Linux audio player in Rust, with built-in modules and a GTK4 front end. This workspace does not load DeaDBeeF C plugins. See [feature coverage](docs/feature-matrix.md) for what's implemented and verified.

## Development

The workspace uses Rust 1.82 and edition 2021. Native desktop builds require GTK4, PipeWire and ALSA development files. FFmpeg support is opt-in. Run Fedora verification inside `fedora45`:

```sh
distrobox enter fedora45
cargo fetch --locked
cargo test --offline --locked --workspace
cargo clippy --offline --locked --workspace --all-targets -- -D clippy::incompatible_msrv
python3 scripts/check-msrv.py --offline
```

[Testing and packaging](docs/testing-and-packaging.md) describes the audio references, desktop smoke test, and local RPM and Arch recipes.

Project code is available under [MIT or Apache-2.0](LICENSE.md).
