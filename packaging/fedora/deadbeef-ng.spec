%bcond_without ffmpeg
%bcond_with retro_codecs
%bcond_with remote_api

Name:           deadbeef-ng
Version:        1.0.3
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
BuildRequires:  pkgconfig(libadwaita-1) >= 1.6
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
BuildRequires:  dbus-daemon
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
DeaDBeeF-ng is a modular audio player for Linux with playlists, cue sheets,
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
install -Dm0755 "${CARGO_TARGET_DIR:-target}/release/deadbeef-ng" %{buildroot}%{_bindir}/deadbeef-ng
install -Dm0644 assets/deadbeef-ng.desktop %{buildroot}%{_datadir}/applications/deadbeef-ng.desktop
install -Dm0644 assets/deadbeef-ng-enqueue.desktop %{buildroot}%{_datadir}/applications/deadbeef-ng-enqueue.desktop
install -Dm0644 assets/io.github.deadbeef_ng.metainfo.xml %{buildroot}%{_datadir}/metainfo/io.github.deadbeef_ng.metainfo.xml
install -Dm0644 assets/io.github.deadbeef_ng.mime.xml %{buildroot}%{_datadir}/mime/packages/io.github.deadbeef_ng.mime.xml
install -Dm0644 assets/deadbeef-ng.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/deadbeef-ng.svg
install -Dm0644 assets/deadbeef-ng-symbolic.svg %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps/deadbeef-ng-symbolic.svg
for size in 16x16 24x24 32x32 48x48 64x64 128x128 256x256 512x512; do
    install -Dm0644 "assets/icons/hicolor/${size}/apps/deadbeef-ng.png" \
        "%{buildroot}%{_datadir}/icons/hicolor/${size}/apps/deadbeef-ng.png"
done
install -Dm0644 assets/deadbeef-ng.1 %{buildroot}%{_mandir}/man1/deadbeef-ng.1
install -Dm0644 assets/completions/deadbeef-ng.bash %{buildroot}%{_datadir}/bash-completion/completions/deadbeef-ng
install -Dm0644 assets/completions/_deadbeef-ng %{buildroot}%{_datadir}/zsh/site-functions/_deadbeef-ng
install -Dm0644 assets/completions/deadbeef-ng.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/deadbeef-ng.fish

%check
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_RELEASE_DEBUG=2
"${CARGO_TARGET_DIR:-target}/release/deadbeef-ng" --version
"${CARGO_TARGET_DIR:-target}/release/deadbeef-ng" --help
python3 scripts/check-msrv.py --offline
env -u DISPLAY -u WAYLAND_DISPLAY cargo test --release --workspace --offline --locked -- --skip live_pipewire

desktop-file-validate assets/deadbeef-ng.desktop assets/deadbeef-ng-enqueue.desktop
appstream-util validate-relax --nonet assets/io.github.deadbeef_ng.metainfo.xml

%files
%license %{_licensedir}/%{name}/LICENSE-MIT
%license %{_licensedir}/%{name}/LICENSE-APACHE
%license %{_licensedir}/%{name}/third-party
%doc README.md
%{_bindir}/deadbeef-ng
%{_datadir}/applications/deadbeef-ng.desktop
%{_datadir}/applications/deadbeef-ng-enqueue.desktop
%{_datadir}/metainfo/io.github.deadbeef_ng.metainfo.xml
%{_datadir}/mime/packages/io.github.deadbeef_ng.mime.xml
%{_datadir}/icons/hicolor/scalable/apps/deadbeef-ng.svg
%{_datadir}/icons/hicolor/symbolic/apps/deadbeef-ng-symbolic.svg
%{_datadir}/icons/hicolor/*/apps/deadbeef-ng.png
%{_mandir}/man1/deadbeef-ng.1*
%{_datadir}/bash-completion/completions/deadbeef-ng
%{_datadir}/zsh/site-functions/_deadbeef-ng
%{_datadir}/fish/vendor_completions.d/deadbeef-ng.fish
