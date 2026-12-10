#!/usr/bin/env bash
# Builds niox's packages into target/dist/.
#
#   ./build.sh          the RPM, then the .deb
#   ./build.sh rpm      RPM + SRPM with rpmbuild (needs rpm-build, cargo, rust,
#                       firewalld-filesystem). For a clean-chroot build, run
#                       mock on the SRPM:  mock -r fedora-45-x86_64 target/dist/niox-*.src.rpm
#   ./build.sh deb      .deb, built in a debian:trixie container with podman
#                       (Debian's rustc is older than this workspace needs, and
#                       binaries built here would need Fedora's newer glibc)
#   ./build.sh mac      niox.app and a zip of it, on macOS: niox-mac as a
#                       universal binary (rustup targets aarch64-apple-darwin
#                       and x86_64-apple-darwin), signed with the identity in
#                       NIOX_SIGN_IDENTITY (see README.md; NIOX_SIGN_KEYCHAIN
#                       names its keychain if not the login one), or ad hoc
#                       without
#
# The RPM and .deb start from one source tarball of the working tree (tracked and
# untracked-but-not-ignored files). The RPM also gets the
# crates.io dependencies vendored, so rpmbuild and mock build offline.
#
# The version comes from the workspace Cargo.toml; the newest entries in
# debian/changelog and rpm/niox.spec's %changelog must match it.
set -euo pipefail

cd "$(dirname "$0")"
root=$PWD
what=${1:-all}

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
deb_version=$(sed -n '1s/^niox (\([^)-]*\)-[^)]*).*/\1/p' debian/changelog)
rpm_version=$(sed -n '/^%changelog/{n;s/.* - \([^-]*\)-[^-]*$/\1/p;q;}' rpm/niox.spec)
if [[ -z $version || $version != "$deb_version" || $version != "$rpm_version" ]]; then
    echo "version mismatch: Cargo.toml has '$version', debian/changelog has '$deb_version'," \
        "rpm/niox.spec's %changelog has '$rpm_version'" >&2
    exit 1
fi

out=$root/target/dist
work=$root/target/dist-work
rm -rf "$work"
mkdir -p "$out" "$work"

# niox.app: an accessory app whose executable is niox-mac. Its bundle id
# is the LaunchAgent's label, and a stable signing identity keeps the
# Accessibility grant (tied to the signature) across upgrades.
build_mac() {
    local targets=(aarch64-apple-darwin x86_64-apple-darwin)
    local t
    for t in "${targets[@]}"; do
        cargo build --locked --release -p niox-mac --target "$t"
    done
    local app=$work/niox.app
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    lipo -create -output "$app/Contents/MacOS/niox-mac" \
        "$root/target/${targets[0]}/release/niox-mac" "$root/target/${targets[1]}/release/niox-mac"
    sed "s/@VERSION@/$version/g" dist/macos/Info.plist >"$app/Contents/Info.plist"
    plutil -lint -s "$app/Contents/Info.plist"

    # The icon, from niox.svg: sips renders an SVG at its declared size.
    local iconset=$work/niox.iconset size
    mkdir -p "$iconset"
    sed 's/width="128" height="128"/width="1024" height="1024"/' dist/icons/niox.svg >"$work/niox-1024.svg"
    sips -s format png "$work/niox-1024.svg" --out "$work/niox-1024.png" >/dev/null
    for size in 16 32 128 256 512; do
        sips -z "$size" "$size" "$work/niox-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
        sips -z $((size * 2)) $((size * 2)) "$work/niox-1024.png" \
            --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns -o "$app/Contents/Resources/niox.icns" "$iconset"

    local identity=${NIOX_SIGN_IDENTITY:-}
    if [[ -z $identity ]]; then
        echo "warning: NIOX_SIGN_IDENTITY isn't set; signing ad hoc, so the" \
            "Accessibility grant won't survive an upgrade" >&2
        identity=-
    fi
    # NIOX_SIGN_KEYCHAIN: a keychain to find the identity in, if it isn't
    # in the default search list.
    codesign --force --options runtime --timestamp=none --sign "$identity" \
        ${NIOX_SIGN_KEYCHAIN:+--keychain "$NIOX_SIGN_KEYCHAIN"} "$app"
    codesign --verify --strict --verbose=1 "$app"
    codesign --display --requirements - "$app" 2>&1 | sed -n 's/^#* *designated => /designated requirement: /p'

    rm -rf "$out/niox.app" "$out/niox-$version-macos.zip"
    cp -R "$app" "$out/niox.app"
    # ditto keeps the signature's extended attributes; zip doesn't.
    ditto -c -k --keepParent "$app" "$out/niox-$version-macos.zip"
}

if [[ $what == mac ]]; then
    build_mac
    echo
    echo "Packages in $out:"
    ls -1 "$out"
    exit
fi

tarball=$work/niox-$version.tar.gz
git ls-files -z --cached --others --exclude-standard -- . |
    xargs -0 sh -c 'for f; do [ -e "$f" ] || [ -L "$f" ] && printf "%s\0" "$f"; done' sh |
    tar --null --files-from=- --transform "s,^,niox-$version/,S" -czf "$tarball"

build_rpm() {
    local top=$work/rpmbuild
    mkdir -p "$top/SOURCES"
    cp "$tarball" "$top/SOURCES/"
    (cd "$work" && cargo vendor --locked --manifest-path "$root/Cargo.toml" vendor >/dev/null &&
        tar -czf "$top/SOURCES/niox-$version-vendor.tar.gz" vendor)
    # The version goes into the spec itself, so the SRPM rebuilds as is.
    sed "s/^%{!?niox_version: %global niox_version 0}\$/%global niox_version $version/" \
        rpm/niox.spec >"$work/niox.spec"
    grep -q "^%global niox_version $version\$" "$work/niox.spec"
    rpmbuild -ba "$work/niox.spec" --define "_topdir $top"
    find "$top/RPMS" "$top/SRPMS" -name '*.rpm' -exec cp {} "$out/" \;
}

build_deb() {
    # rustup's toolchain and cargo's registry live in named volumes, so
    # rebuilds don't download them again.
    podman run --rm \
        -v "$tarball:/src/niox.tar.gz:ro,Z" \
        -v "$out:/out:Z" \
        -v niox-deb-rustup:/root/.rustup \
        -v niox-deb-cargo:/root/.cargo \
        docker.io/library/debian:trixie sh -euc "
            mkdir /build && cd /build
            tar -xzf /src/niox.tar.gz
            cd niox-$version
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -qq
            apt-get install -qq -y --no-install-recommends \
                build-essential ca-certificates curl >/dev/null
            # debian/control's Build-Depends.
            apt-get build-dep -qq -y --no-install-recommends ./ >/dev/null
            if [ ! -x /root/.cargo/bin/rustup ]; then
                curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain none
            fi
            export PATH=/root/.cargo/bin:\$PATH
            dpkg-buildpackage -us -uc -b
            cp ../niox_*.deb ../niox-session_*.deb ../niox-settings_*.deb /out/
        "
}

case $what in
    rpm) build_rpm ;;
    deb) build_deb ;;
    all) build_rpm; build_deb ;;
    *) echo "usage: $0 [rpm|deb|mac]" >&2; exit 2 ;;
esac

echo
echo "Packages in $out:"
ls -1 "$out"
