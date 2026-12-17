# Testing and packaging

Run the Fedora commands from the repository root in `distrobox enter fedora45`. Install the project build requirements, the Rust tools, `libappstream-glib`, `desktop-file-utils`, `xvfb-run` and its `xauth` dependency, `dbus-run-session`, and the RPM tools through the distribution. Keep the Cargo build directory separate for each checkout.

## Audio and desktop tests

```sh
cargo test --offline --locked -p ddb-integration
desktop-file-validate assets/*.desktop
appstream-util validate-relax --nonet assets/io.github.deadbeef_rs.metainfo.xml
```

The Rust fixtures include their own reference sample arrays. No library of music, physical DAC, playback server or media downloads are needed. To inspect the media with an independent decoder:

```sh
scratch=$(mktemp -d)
cargo run --offline --locked -p ddb-integration --example write-fixtures -- "$scratch/media"
for file in "$scratch"/media/*.flac; do
    flac --test "$file"
done
```

The FLAC writer emits verbatim subframes at 16, 20, 24 and 32 valid bits. It leaves the optional stream MD5 unset. Frame CRCs still apply, and the accompanying `.s32le` files hold signed stereo PCM with valid bits left-aligned. The small `tests/fixtures/*.flac` predictor vectors are independently produced by libFLAC from synthetic 32-bit PCM. Run `python3 tests/fixtures/make-compressed-flac.py DESTINATION` to regenerate them with libFLAC 1.5 or later. CUE sheets cover UTF-8, Windows-1251 and GBK. Stored INDEX 00 audio and explicit PREGAP silence are separate. DSF byte groups span the 4096-byte channel block boundary, with DFF interleaved references at the same rates. The SACD image includes stereo and six-channel TOCs and independent one-frame track payloads. It is only a decoder fixture, not a disc authoring template.

For the independent MP3, Vorbis and ALAC codec regressions, install an `ffmpeg` executable with `libmp3lame`, `libvorbis` and the ALAC encoder, then run `cargo test --offline --locked -p ddb-decoders --test native_codecs -- --include-ignored`. FFmpeg creates synthetic test files and the MP3 PCM reference; the tests exercise the native decoders without enabling `ffmpeg-extra`. The AIFF PCM and failed-open resource tests also run without FFmpeg.

Use real binaries for smoke tests:

```sh
cargo build --offline --locked --release --no-default-features --features cli,null-output
dbus-run-session -- python3 tests/e2e.py --headless target/release/deadbeef-rs
cargo build --offline --locked --release --features ffmpeg-extra
cargo build --offline --locked --release
xvfb-run -a dbus-run-session -- env GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none \
    python3 tests/e2e.py target/release/deadbeef-rs --album-artwork --waveform --long-ipc
```

The smoke test uses isolated config and state, drives the actual binary over
local IPC, and checks exit and restart. The album-artwork check needs system
FFmpeg with FLAC encoding and X11 capture. It gives a synthetic track three
different covers (embedded, next to the track, and one folder up), checks
the painted pixels of the inline Cover pane for each configured priority,
then advances to a track without artwork and checks that the old image is
cleared. This does not substitute cover-grid, notification, or MPRIS output
for the inline pane.
The waveform option checks painted peaks, the private bounded disk cache,
and clearing when playback stops. The long-runtime option starts a
separate headless profile beyond Linux's Unix socket path limit and opens
an escaped `file://` playlist through its running CLI instance.

The Linux 1.0.0 release gate does not require a comparison with the reference
player. The separate [visual comparison guide](gtk4-acceptance.md) can help
investigate discrepancies, but neither test establishes Wayland desktop
behavior, physical DSD/DoP delivery, or real PipeWire device recovery.

To exercise native PipeWire with no physical hardware, install the PipeWire daemon/client programs, WirePlumber, and `dbus-run-session`. Run:

```sh
bash tests/live_pipewire.sh
bash tests/live_pipewire.sh --hires
```

The helper launches a private graph and software sink, disables hardware monitors, and stops both daemons when the test exits. The hi-res mode checks four-channel S32LE at graph rates of 384 and 768 kHz with a finite render and drain, and checks that an unavailable named sink does not redirect to the software sink. These tests verify native transport and graph clocks, not automatic rate changes on a physical DAC or bit-perfect hardware delivery.

The media library retains a configured root's last index while the directory is unavailable or a previously mounted root exposes its underlying directory. An empty replacement directory does not erase known tracks. Deleting files from the same available root still updates the index. Legacy caches lack filesystem identity; they retain known tracks until a scan finds the volume's contents or the root is removed from the configuration. `cargo test --offline --locked -p ddb-medialib` verifies recovery with temporary directories and simulated mount identities; it does not mount a real volume.

## Minimum Rust verification

The lockfile and the metadata audit cover optional and target-specific dependencies, not only the packages built on the development host. This is complementary to Clippy. An undeclared dependency MSRV is not proof that a package compiles on Rust 1.82. Repeat the locked build and tests with an installed 1.82 toolchain to establish actual compiler compatibility, using the same native system requirements.

## Local Fedora packages

Only package a committed, clean revision. The project code is offered under MIT or Apache-2.0; the package license field also records third-party terms. Local source and vendor filenames do not imply a public release URL. Keep the matching source RPM with its binary RPM.

The packaging helper copies original Rust dependency notices for the selected host runtime graph, plus the distribution's Rust standard-library notices. Where the crate archive omits a notice, [the supplement index](../packaging/licenses/upstream.json) records exact release revisions and checksums. Identical files share their original bytes through relative links. The helper fails if a selected runtime crate's notice is missing. To audit the broader set of vendored sources, run `python3 packaging/collect-licenses.py --all-locked NEW_DIRECTORY`. This inventory includes build, test and non-Linux targets. The older Windows-only WinAPI import-library archives lack a revision stamp. Their actual payload and build files match the upstream revision in the supplement index by Git blob hash; their preserved license notices are bound to the published archive checksums in `Cargo.lock`. They are not part of the Linux binary. Review the source bundle before distributing it.

```sh
set -euo pipefail
spec=packaging/fedora/deadbeef-rs.spec
version=$(rpmspec -q --srpm --qf '%{VERSION}' "$spec")
topdir=$(mktemp -d)
mkdir -p "$topdir"/{SOURCES,SPECS,BUILD,BUILDROOT,RPMS,SRPMS,run}
test -z "$(git status --porcelain)"
git archive --prefix="deadbeef-rs-$version/" HEAD |
    gzip -n >"$topdir/SOURCES/deadbeef-rs-$version.tar.gz"
cargo fetch --locked
cargo vendor --offline --locked --versioned-dirs "$topdir/vendor" >/dev/null
tar --sort=name --numeric-owner --owner=0 --group=0 --mode=u+rwX,go+rX,go-w \
    --mtime="@$(git log -1 --format=%ct)" -C "$topdir" \
    -cJf "$topdir/SOURCES/deadbeef-rs-$version-vendor.tar.xz" vendor
archive_lock=$(tar -xOf "$topdir/SOURCES/deadbeef-rs-$version.tar.gz" \
    "deadbeef-rs-$version/Cargo.lock" | sha256sum)
test "$archive_lock" = "$(git show HEAD:Cargo.lock | sha256sum)"
git rev-parse HEAD >"$topdir/SOURCES/BUILD-COMMIT"
(cd "$topdir/SOURCES"; sha256sum *.tar.gz *.tar.xz > SHA256SUMS)
rpmbuild --define "_topdir $topdir" -ba "$spec"
rpmlint "$spec" "$topdir"/SRPMS/*.src.rpm "$topdir"/RPMS/*/*.rpm
rpm_file=$(find "$topdir/RPMS" -name "deadbeef-rs-$version-*.rpm" -print -quit)
# The locally built RPM is unsigned. Verify its digests before a dry run.
rpm --checksig --nosignature "$rpm_file"
sudo rpm -ivh --test --nosignature "$rpm_file"
(
    cd "$topdir/run"
    rpm2cpio "$rpm_file" | cpio -id --quiet
    ./usr/bin/deadbeef-rs --version
    ./usr/bin/deadbeef-rs --help
)
```

Use `--with ffmpeg` on the `rpmbuild` command to enable the optional feature with the distribution's `ffmpeg-free` executables. This is an optional local-file fallback, not a requirement of the default build. Package checks use the same Cargo release profile as the packaged binary; the earlier development checks use Cargo's default test profile. Network access is used in the explicit Cargo fetch step, not in the RPM build. The recipe is for local RPMs; a distribution submission has its own policy.

## Local Arch package

From Fedora, `bash -n packaging/arch/PKGBUILD` checks syntax only. To build on Arch, copy the clean source archive and PKGBUILD to one directory on the Arch host. Run `updpkgsums` against the archive, then run `makepkg --syncdeps` as a regular user. The Arch build itself still needs verification on Arch. The build and tests run with Cargo frozen after preparation fetches the locked sources. To build the optional FFmpeg feature, set `DEADBEEF_RS_FFMPEG=1` for the `makepkg` invocation; installing FFmpeg alone does not retrofit codec support into the default binary.
