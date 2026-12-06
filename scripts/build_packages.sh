#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="0.2.0"
ARCH_DEB="amd64"
ARCH_PAC="x86_64"
DIST="$ROOT/dist"
BUILD="$ROOT/target/package-build"

command -v cargo >/dev/null 2>&1 || { echo "error=cargo_not_found"; exit 1; }

echo "build.release=1"
cargo build --release --bin zinit --bin zctl

rm -rf "$BUILD"
mkdir -p "$DIST" "$BUILD/deb" "$BUILD/pac"

# Common payload
install -Dm755 "$ROOT/target/release/zinit" "$BUILD/common/usr/bin/zinit"
install -Dm755 "$ROOT/target/release/zctl"  "$BUILD/common/usr/bin/zctl"
install -Dm644 "$ROOT/README.md" "$BUILD/common/usr/share/doc/zinit/README.md"
install -Dm644 "$ROOT/LICENSE"   "$BUILD/common/usr/share/doc/zinit/LICENSE"

# --------------------
# Debian package (.deb)
# --------------------
DEBROOT="$BUILD/deb/root"
mkdir -p "$DEBROOT/DEBIAN" "$DEBROOT/usr/bin" "$DEBROOT/usr/share/doc/zinit"
cp -a "$BUILD/common/usr/bin/zinit" "$DEBROOT/usr/bin/zinit"
cp -a "$BUILD/common/usr/bin/zctl"  "$DEBROOT/usr/bin/zctl"
cp -a "$BUILD/common/usr/share/doc/zinit/README.md" "$DEBROOT/usr/share/doc/zinit/README.md"
cp -a "$BUILD/common/usr/share/doc/zinit/LICENSE" "$DEBROOT/usr/share/doc/zinit/LICENSE"

SIZE_KB=$(du -sk "$DEBROOT/usr" | awk '{print $1}')
cat > "$DEBROOT/DEBIAN/control" <<EOF
Package: zinit
Version: ${VERSION}
Section: admin
Priority: optional
Architecture: ${ARCH_DEB}
Maintainer: Nexsus <nexsus@users.noreply.github.com>
Installed-Size: ${SIZE_KB}
Description: Minimal single-threaded PID 1 init and service supervisor
 zinit is a small PID 1 init/supervisor for Linux with ZonexFS integration,
 single-threaded epoll/signalfd/timerfd event loop, and UNIX socket control plane.
EOF

DEB_OUT="$DIST/zinit_${VERSION}_${ARCH_DEB}.deb"
rm -f "$DEB_OUT"
( cd "$BUILD/deb" && mkdir -p pkg && cp -a root/DEBIAN pkg/DEBIAN && mkdir -p pkg/usr && cp -a root/usr/* pkg/usr/ )

# Build deb with ar+tar (no dpkg-deb dependency required)
( cd "$BUILD/deb/pkg" && \
  tar --owner=0 --group=0 -czf ../control.tar.gz -C DEBIAN . && \
  tar --owner=0 --group=0 -czf ../data.tar.gz -C . ./usr && \
  echo "2.0" > ../debian-binary )
( cd "$BUILD/deb" && ar rcs "$DEB_OUT" debian-binary control.tar.gz data.tar.gz )

echo "package.deb=$DEB_OUT"

# --------------------
# Arch package (.pkg.tar.zst)
# NOTE: no /usr/sbin directory in Arch package.
# --------------------
PACROOT="$BUILD/pac/root"
mkdir -p "$PACROOT/usr/bin" "$PACROOT/usr/share/doc/zinit"
cp -a "$BUILD/common/usr/bin/zinit" "$PACROOT/usr/bin/zinit"
cp -a "$BUILD/common/usr/bin/zctl"  "$PACROOT/usr/bin/zctl"
cp -a "$BUILD/common/usr/share/doc/zinit/README.md" "$PACROOT/usr/share/doc/zinit/README.md"
cp -a "$BUILD/common/usr/share/doc/zinit/LICENSE" "$PACROOT/usr/share/doc/zinit/LICENSE"

SIZE_BYTES=$(du -sb "$PACROOT" | awk '{print $1}')
cat > "$BUILD/pac/.PKGINFO" <<EOF
pkgname = zinit
pkgver = ${VERSION}-1
pkgdesc = Minimal single-threaded PID 1 init and service supervisor
url = https://github.com/nexsus/zinit
builddate = $(date +%s)
size = ${SIZE_BYTES}
arch = ${ARCH_PAC}
license = MIT
EOF

PAC_OUT="$DIST/zinit-${VERSION}-${ARCH_PAC}.pkg.tar.zst"
rm -f "$PAC_OUT"
if command -v zstd >/dev/null 2>&1; then
  ( cd "$BUILD/pac" && tar --owner=0 --group=0 -cf - .PKGINFO -C "$PACROOT" usr | zstd -T0 -19 -o "$PAC_OUT" )
elif command -v bsdtar >/dev/null 2>&1; then
  ( cd "$BUILD/pac" && bsdtar --format pax --zstd -cf "$PAC_OUT" .PKGINFO -C "$PACROOT" usr )
else
  echo "error=no_zstd_or_bsdtar_for_arch_package"
  exit 1
fi

echo "package.arch=$PAC_OUT"
