%bcond_with ffmpeg

Name:           deadbeef-rs
Version:        0.1.1
Release:        1%{?dist}
Summary:        Modular audio player for Linux

# Compiled Cargo dependencies, AppStream metadata and Fedora Rust notices.
License:        Apache-2.0 AND Apache-2.0 WITH LLVM-exception AND Artistic-2.0 AND BSD-2-Clause AND BSD-3-Clause AND CC0-1.0 AND CDLA-Permissive-2.0 AND ISC AND MIT AND MPL-2.0 AND Unicode-3.0 AND Unlicense
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.xz

BuildRequires:  cargo >= 1.82
BuildRequires:  rust >= 1.82
BuildRequires:  gcc
BuildRequires:  clang-devel
BuildRequires:  pkgconfig(gtk4)
BuildRequires:  pkgconfig(libpipewire-0.3)
BuildRequires:  pkgconfig(alsa)
BuildRequires:  desktop-file-utils
BuildRequires:  libappstream-glib
BuildRequires:  python3
%if %{with ffmpeg}
BuildRequires:  ffmpeg-free
Requires:       ffmpeg-free
%endif
Requires:       hicolor-icon-theme

%description
DeaDBeeF RS is a modular audio player for Linux with playlists, cue sheets,
and native PipeWire and ALSA output.

%prep
%autosetup -n %{name}-%{version}
tar --no-same-owner -xf %{SOURCE1}
mkdir -p .cargo
cat > .cargo/config.toml <<'CARGO_CONFIG'
[source.crates-io]
replace-with = "vendored-sources"
[source.vendored-sources]
directory = "vendor"
[net]
offline = true
CARGO_CONFIG

%build
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_DEBUG=2
cargo build --package ddb-app --release --offline --locked \
%if %{with ffmpeg}
    --features ffmpeg-extra
%else
    --bins
%endif

%install
install -Dm0644 LICENSE-MIT %{buildroot}%{_licensedir}/%{name}/LICENSE-MIT
install -Dm0644 LICENSE-APACHE %{buildroot}%{_licensedir}/%{name}/LICENSE-APACHE
python3 packaging/collect-licenses.py --rust-notices fedora --project-notices \
%if %{with ffmpeg}
    --feature ffmpeg-extra \
%endif
    %{buildroot}%{_licensedir}/%{name}/third-party
install -Dm0755 "${CARGO_TARGET_DIR:-target}/release/deadbeef-rs" %{buildroot}%{_bindir}/deadbeef-rs
install -Dm0644 assets/deadbeef-rs.desktop %{buildroot}%{_datadir}/applications/deadbeef-rs.desktop
install -Dm0644 assets/deadbeef-rs-enqueue.desktop %{buildroot}%{_datadir}/applications/deadbeef-rs-enqueue.desktop
install -Dm0644 assets/io.github.deadbeef_rs.metainfo.xml %{buildroot}%{_datadir}/metainfo/io.github.deadbeef_rs.metainfo.xml
install -Dm0644 assets/deadbeef-rs.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/deadbeef-rs.svg
install -Dm0644 assets/deadbeef-rs.1 %{buildroot}%{_mandir}/man1/deadbeef-rs.1
install -Dm0644 assets/completions/deadbeef-rs.bash %{buildroot}%{_datadir}/bash-completion/completions/deadbeef-rs
install -Dm0644 assets/completions/_deadbeef-rs %{buildroot}%{_datadir}/zsh/site-functions/_deadbeef-rs
install -Dm0644 assets/completions/deadbeef-rs.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/deadbeef-rs.fish

%check
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_DEBUG=2
"${CARGO_TARGET_DIR:-target}/release/deadbeef-rs" --version
"${CARGO_TARGET_DIR:-target}/release/deadbeef-rs" --help
python3 scripts/check-msrv.py --offline
env -u DISPLAY -u WAYLAND_DISPLAY cargo test --release --workspace --offline --locked -- --skip live_pipewire
%if %{with ffmpeg}
cargo test --release -p ddb-app --offline --locked --features ffmpeg-extra -- --skip live_pipewire
%endif
desktop-file-validate assets/deadbeef-rs.desktop assets/deadbeef-rs-enqueue.desktop
appstream-util validate-relax --nonet assets/io.github.deadbeef_rs.metainfo.xml

%files
%license %{_licensedir}/%{name}/LICENSE-MIT
%license %{_licensedir}/%{name}/LICENSE-APACHE
%license %{_licensedir}/%{name}/third-party
%doc README.md
%{_bindir}/deadbeef-rs
%{_datadir}/applications/deadbeef-rs.desktop
%{_datadir}/applications/deadbeef-rs-enqueue.desktop
%{_datadir}/metainfo/io.github.deadbeef_rs.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/deadbeef-rs.svg
%{_mandir}/man1/deadbeef-rs.1*
%{_datadir}/bash-completion/completions/deadbeef-rs
%{_datadir}/zsh/site-functions/_deadbeef-rs
%{_datadir}/fish/vendor_completions.d/deadbeef-rs.fish

%changelog
* Thu Dec 17 2026 deadbeef-rs contributors - 0.1.1-1
- prepare the local X11 FLAC/DSF maintenance release
* Tue Dec 15 2026 deadbeef-rs contributors - 0.1.0-1
- add initial local package
