%bcond_without ffmpeg
%bcond_with retro_codecs
%bcond_with remote_api

Name:           deadbeef-rs
Version:        1.0.0
Release:        4%{?dist}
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
BuildRequires:  pkgconfig(opus)
BuildRequires:  pkgconfig(wavpack)
%if %{with retro_codecs}
BuildRequires:  pkgconfig(libopenmpt)
BuildRequires:  pkgconfig(libgme)
%endif
BuildRequires:  desktop-file-utils
BuildRequires:  libappstream-glib
BuildRequires:  python3
%if %{with ffmpeg}
Recommends:     ffmpeg-free
%endif
Suggests:       flac
Suggests:       lame
Suggests:       opus-tools
Suggests:       vorbis-tools
Suggests:       wavpack
Requires:       hicolor-icon-theme
Requires:       shared-mime-info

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
%if %{without ffmpeg}
%global release_cargo_base --no-default-features --features cli,gtk4,mpris,pipewire,alsa,null-output,dsd,tray,medialib,hotkeys,notifications,sleep-inhibition,scrobbling
%else
%global release_cargo_base --bins
%endif
%if %{with retro_codecs}
%global release_cargo_retro --features retro-codecs
%endif
%if %{with remote_api}
%global release_cargo_remote --features remote-api
%endif
cargo build --package ddb-app --release --offline --locked %{release_cargo_base} %{?release_cargo_retro} %{?release_cargo_remote}

%install
install -Dm0644 LICENSE-MIT %{buildroot}%{_licensedir}/%{name}/LICENSE-MIT
install -Dm0644 LICENSE-APACHE %{buildroot}%{_licensedir}/%{name}/LICENSE-APACHE
python3 packaging/collect-licenses.py --rust-notices fedora --project-notices \
%if %{with retro_codecs}
    --feature retro-codecs \
%endif
%if %{with remote_api}
    --feature remote-api \
%endif
    %{buildroot}%{_licensedir}/%{name}/third-party
install -Dm0755 "${CARGO_TARGET_DIR:-target}/release/deadbeef-rs" %{buildroot}%{_bindir}/deadbeef-rs
install -Dm0644 assets/deadbeef-rs.desktop %{buildroot}%{_datadir}/applications/deadbeef-rs.desktop
install -Dm0644 assets/deadbeef-rs-enqueue.desktop %{buildroot}%{_datadir}/applications/deadbeef-rs-enqueue.desktop
install -Dm0644 assets/io.github.deadbeef_rs.metainfo.xml %{buildroot}%{_datadir}/metainfo/io.github.deadbeef_rs.metainfo.xml
install -Dm0644 assets/io.github.deadbeef_rs.mime.xml %{buildroot}%{_datadir}/mime/packages/io.github.deadbeef_rs.mime.xml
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

desktop-file-validate assets/deadbeef-rs.desktop assets/deadbeef-rs-enqueue.desktop
appstream-util validate-relax --nonet assets/io.github.deadbeef_rs.metainfo.xml

%files
%license %{_licensedir}/%{name}/LICENSE-MIT
%license %{_licensedir}/%{name}/LICENSE-APACHE
%license %{_licensedir}/%{name}/third-party
%doc README.md CHANGELOG.md
%{_bindir}/deadbeef-rs
%{_datadir}/applications/deadbeef-rs.desktop
%{_datadir}/applications/deadbeef-rs-enqueue.desktop
%{_datadir}/metainfo/io.github.deadbeef_rs.metainfo.xml
%{_datadir}/mime/packages/io.github.deadbeef_rs.mime.xml
%{_datadir}/icons/hicolor/scalable/apps/deadbeef-rs.svg
%{_mandir}/man1/deadbeef-rs.1*
%{_datadir}/bash-completion/completions/deadbeef-rs
%{_datadir}/zsh/site-functions/_deadbeef-rs
%{_datadir}/fish/vendor_completions.d/deadbeef-rs.fish

%changelog
* Fri Dec 18 2026 deadbeef-rs contributors - 1.0.0-4
- anchor track right-click context menu at the pointer coordinates
* Fri Dec 18 2026 deadbeef-rs contributors - 1.0.0-3
- remove classic mode toggle button from modern headerbar and fix AlertDialog Adwaita styling
* Fri Dec 18 2026 deadbeef-rs contributors - 1.0.0-2
- fix player bar cover stretch/mode-switch jump, enlarge transport icons, guard library pagination and disable Track Properties in Library mode
* Thu Dec 17 2026 deadbeef-rs contributors - 1.0.0-1
- prepare Linux 1.0.0 with offline vendored build inputs and desktop integration
* Thu Dec 17 2026 deadbeef-rs contributors - 0.1.1-1
- prepare the local X11 FLAC/DSF maintenance release
* Tue Dec 15 2026 deadbeef-rs contributors - 0.1.0-1
- add initial local package
