#!/bin/sh
# Bangun asteros_0.1.4_amd64.deb + AsterOS-x86_64.AppImage all-in-one.
# Prasyarat di folder kerja: asteros-backend (binary), asteros-payload.zip,
# runtime/shell/index.html + runtime/backend/*.mjs (disiapkan workflow).
# AppImage memakai appimagetool bila ada / diunduh workflow ke ./appimagetool.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
WORK=${1:-linux-pkg}
VERSION=0.1.4
mkdir -p "$WORK/out"

stage() { # $1 = akar usr
  mkdir -p "$1/lib/asteros" "$1/share/asteros/runtime/shell" \
           "$1/share/asteros/runtime/backend" "$1/share/applications" \
           "$1/share/doc/asteros/licenses"
  cp asteros-backend "$1/lib/asteros/asteros-backend"
  chmod 755 "$1/lib/asteros/asteros-backend"
  # Node resmi terbundel (workflow mengunduh+verifikasi checksum):
  # terminal Linux asli tanpa install Node manual.
  cp node-bin/node "$1/lib/asteros/node"
  chmod 755 "$1/lib/asteros/node"
  cp node-bin/LICENSE "$1/share/doc/asteros/licenses/LICENSE-NODE.txt"
  cp "$ROOT/packaging/allinone/asteros-launcher.sh" "$1/lib/asteros/asteros-launcher"
  chmod 755 "$1/lib/asteros/asteros-launcher"
  cp asteros-payload.zip "$1/share/asteros/asteros-payload.zip"
  cp runtime/shell/index.html "$1/share/asteros/runtime/shell/index.html"
  cp runtime/backend/server.mjs runtime/backend/monitor-live.mjs \
     "$1/share/asteros/runtime/backend/"
  cp "$ROOT/packaging/allinone/payload-manifest.json" "$1/share/asteros/"
  cp "$ROOT"/packaging/allinone/licenses/*.txt "$1/share/doc/asteros/licenses/"
  cat > "$1/share/applications/asteros.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=AsterOS
Comment=WebOS AsterOS all-in-one (shell + backend + Linux + Android + ArtCraft)
Exec=asteros
Terminal=false
Categories=System;
EOF
}

# ---- .deb ----
DEB="$WORK/deb"
rm -rf "$DEB"; mkdir -p "$DEB/DEBIAN" "$DEB/usr/bin"
stage "$DEB/usr"
ln -s ../lib/asteros/asteros-launcher "$DEB/usr/bin/asteros"
cat > "$DEB/DEBIAN/control" <<EOF
Package: asteros
Version: $VERSION
Section: misc
Priority: optional
Architecture: amd64
Maintainer: AsterOS
Depends: python3, libc6
Description: AsterOS all-in-one WebOS
 Shell + backend Rust + payload lengkap terkompresi (Linux minimal,
 Tinydroid 0.11.1 Apache-2.0, alpine-android Droiduin Apache-2.0,
 ArtCraft office) diekstrak saat pertama jalan ke
 ~/.local/share/asteros/payload.
EOF
chmod 0755 "$DEB/DEBIAN"; chmod g-s "$DEB/DEBIAN" || true
dpkg-deb --build --root-owner-group "$DEB" "$WORK/out/asteros_${VERSION}_amd64.deb"

# ---- AppImage ----
APP="$WORK/AsterOS.AppDir"
rm -rf "$APP"; mkdir -p "$APP/usr/bin"
stage "$APP/usr"
ln -s ../lib/asteros/asteros-launcher "$APP/usr/bin/asteros"
cat > "$APP/AppRun" <<'EOF'
#!/bin/sh
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
export ASTEROS_LIB="$HERE/usr/lib/asteros"
export ASTEROS_SHARE="$HERE/usr/share/asteros"
exec "$HERE/usr/lib/asteros/asteros-launcher" "$@"
EOF
chmod 755 "$APP/AppRun"
cp "$APP/usr/share/applications/asteros.desktop" "$APP/asteros.desktop"
# Ikon wajib AppImage: pakai ikon host bila ada, selain itu PNG 1x1 jujur.
if [ -f "$ROOT/host-tauri/src-tauri/icons/icon.png" ]; then
  cp "$ROOT/host-tauri/src-tauri/icons/icon.png" "$APP/asteros.png"
else
  python3 -c "import base64,pathlib;pathlib.Path('$APP/asteros.png').write_bytes(base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII='))"
fi
chmod -R a+rX "$APP" || true
TOOL=${APPIMAGETOOL:-./appimagetool}
ARCH=x86_64 "$TOOL" --appimage-extract-and-run "$APP" "$WORK/out/AsterOS-x86_64.AppImage"
ls -l "$WORK/out"
sha256sum "$WORK/out"/*
