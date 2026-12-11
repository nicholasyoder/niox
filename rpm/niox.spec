# Built by build.sh, which fills in the version (from the workspace
# Cargo.toml) and makes both sources: the tree, and its crates.io
# dependencies vendored by `cargo vendor`, so the build runs offline (e.g.
# in mock).
%{!?niox_version: %global niox_version 0}

# Rust release builds carry no debug info to split out.
%global debug_package %{nil}

Name:           niox
Version:        %{niox_version}
Release:        1%{?dist}
Summary:        Share one keyboard and mouse across Linux machines over the LAN
License:        MPL-2.0
URL:            https://github.com/nicholasyoder/niox
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

ExclusiveArch:  %{rust_arches}
BuildRequires:  cargo >= 1.100
BuildRequires:  rust >= 1.100
BuildRequires:  systemd-rpm-macros
BuildRequires:  firewalld-filesystem
# niox-session's audio: libroc and libpipewire, with bindgen (libclang)
# generating libroc's bindings.
BuildRequires:  pkgconfig(roc) >= 0.4
BuildRequires:  pkgconfig(libpipewire-0.3)
BuildRequires:  clang-devel
# Checks niox-settings' .desktop file.
BuildRequires:  desktop-file-utils

Requires:       firewalld-filesystem
Requires(post): firewalld-filesystem

%description
niox shares one machine's keyboard and mouse with other Linux machines
over an encrypted UDP transport, switching between them with a hotkey.
nioxd runs as a system service from boot, so it works at the login screen
and on a host with nobody logged in. nioxctl shows and controls it.

%package session
Summary:        niox audio: the optional per-user service
Requires:       %{name}%{?_isa} = %{version}-%{release}
# The PipeWire server and its session manager: libpipewire alone isn't
# enough. (Fedora's desktops have them already.)
Requires:       pipewire
Requires:       wireplumber
Requires:       pipewire-pulseaudio
# The tray icon's theme directories.
Requires:       hicolor-icon-theme

%description session
niox-session is the optional, unprivileged half of niox, run per user
under systemctl --user. It carries audio over nioxd's encrypted
transport: a client's system audio plays on its host, mixed with the
host's other clients or following keyboard/mouse focus. It also shows
the tray icon. It's a separate package so that keyboard/mouse-only
installs don't need libroc or libpipewire. The user unit is enabled for
every user and starts for members of the niox group.

%package settings
Summary:        niox's settings window
Requires:       %{name}%{?_isa} = %{version}-%{release}
Requires:       hicolor-icon-theme
# winit, glutin, and the system font fallback dlopen these, so they aren't
# found automatically: EGL and GL (with a driver), Wayland, X11 for X11
# sessions, xkbcommon, and fontconfig.
Requires:       libglvnd-egl
Requires:       libglvnd-glx
Requires:       mesa-dri-drivers
Requires:       libwayland-client
Requires:       libwayland-egl
Requires:       libxkbcommon
Requires:       libxkbcommon-x11
Requires:       libX11-xcb
Requires:       libXcursor
Requires:       libXi
Requires:       fontconfig

%description settings
niox-settings is niox's settings window: this machine's public key and
port, its peers, the focus hotkey (set by pressing it), and audio. It
talks to nioxd over its local socket, so its user must be in the niox
group, and nioxd validates and writes every change. The tray icon opens
it. It's a separate package so that machines without a desktop don't need
its graphics libraries; nioxctl does the same from the command line.

%prep
%autosetup -n %{name}-%{version}
tar -xzf %{SOURCE1}
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
cargo build --release --frozen --offline -p nioxd -p nioxctl -p niox-session -p niox-settings

%install
install -Dm755 target/release/nioxd %{buildroot}%{_bindir}/nioxd
install -Dm755 target/release/nioxctl %{buildroot}%{_bindir}/nioxctl
install -Dm755 target/release/niox-session %{buildroot}%{_bindir}/niox-session
install -Dm644 dist/nioxd.service %{buildroot}%{_unitdir}/nioxd.service
install -Dm644 dist/niox-session.service %{buildroot}%{_userunitdir}/niox-session.service
install -Dm755 target/release/niox-settings %{buildroot}%{_bindir}/niox-settings
install -Dm644 dist/niox-settings.desktop %{buildroot}%{_datadir}/applications/niox-settings.desktop
install -Dm644 dist/icons/niox.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/niox.svg
for icon in niox niox-focused niox-offline niox-disabled; do
    install -Dm644 dist/icons/$icon-symbolic.svg \
        %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps/$icon-symbolic.svg
done
install -Dm644 dist/niox.sysusers %{buildroot}%{_sysusersdir}/niox.conf
install -Dm644 dist/niox.firewalld.xml %{buildroot}%{_prefix}/lib/firewalld/services/niox.xml
# nioxd writes niox.toml (with a fresh keypair) on first start. It's not a
# packaged file, so upgrades and removal never touch it.
install -dm755 %{buildroot}%{_sysconfdir}/niox

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/niox-settings.desktop

%post
%firewalld_reload
# Enabled on install regardless of presets (like NKMS): KM is the point of
# installing it, and it has to be running at the login screen.
if [ $1 -eq 1 ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
    systemctl enable --now nioxd.service >/dev/null 2>&1 || :
fi

%preun
%systemd_preun nioxd.service

%postun
%systemd_postun_with_restart nioxd.service

%post session
# Enabled for every user on install regardless of presets, as nioxd is:
# installing it is how audio is opted into. ConditionGroup=niox keeps it
# from starting for users outside the niox group.
if [ $1 -eq 1 ]; then
    systemctl --global enable niox-session.service >/dev/null 2>&1 || :
fi

%preun session
%systemd_user_preun niox-session.service

%postun session
%systemd_user_postun_with_restart niox-session.service

%files
%license LICENSE
%doc README.md CHANGELOG.md
%{_bindir}/nioxd
%{_bindir}/nioxctl
%{_unitdir}/nioxd.service
%{_sysusersdir}/niox.conf
%{_prefix}/lib/firewalld/services/niox.xml
%dir %{_sysconfdir}/niox

%files session
%license LICENSE
%{_bindir}/niox-session
%{_userunitdir}/niox-session.service
%{_datadir}/icons/hicolor/symbolic/apps/niox*-symbolic.svg

%files settings
%license LICENSE
%{_bindir}/niox-settings
%{_datadir}/applications/niox-settings.desktop
%{_datadir}/icons/hicolor/scalable/apps/niox.svg

%changelog
* Fri Dec 11 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.4.0-1
- macOS keyboard/mouse client (niox-mac, menu bar item, universal niox.app
  packaging) and turning niox off and on ([niox] enabled, tray checkmark and
  disabled icon, nioxctl on/off).

* Wed Dec 09 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.3.2-1
- Audio reliability (real-time PipeWire path, paced FEC, Speex resampler,
  loss diagnostics), audio.latency_ms minimum raised to 50ms, and security
  fixes (snow 0.10.2, serde_json 1.0.157).

* Mon Nov 30 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.3.1-1
- Skip a client in the keyboard/mouse focus cycle without disconnecting it
  (config, nioxctl, tray menu, and niox-settings).

* Sun Nov 29 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.3.0-1
- Settings window (niox-settings subpackage), tray icon, config edits and
  hotkey capture over the control socket.

* Sat Nov 28 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.2.2-1
- Review fixes: media keys follow focus, one virtual device per device
  class, transport rekeying and handshake hardening (wire protocol 4).

* Fri Nov 27 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.2.1-1
- Lip sync: players on a client hold video back by the audio's delay to the
  host, the host's own output path included.

* Fri Nov 27 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.2.0-1
- Audio: clients' system audio plays on the host (niox-session subpackage).

* Thu Nov 26 2026 Nicholas Yoder <nicholasyoder@proton.me> - 0.1.0-1
- First packaged release: keyboard/mouse sharing with nioxd and nioxctl.
