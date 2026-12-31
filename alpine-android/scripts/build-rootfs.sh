#!/bin/sh
# Bangun rootfs Alpine x86_64 + cage headless + Droiduin (glibc) untuk AsterOS.
# Jalan di host Linux x86_64 apa pun (tidak butuh docker/root):
#   sh scripts/build-rootfs.sh [--musl-jdk] [--no-tar]
# Hasil: rootfs/ + asteros-alpine-android-rootfs.tar.zst + evidence/ukuran.txt
set -eu
cd "$(dirname "$0")/.."
ROOT=$PWD
CACHE=$ROOT/cache; ROOTFS=$ROOT/rootfs
mkdir -p "$CACHE" evidence
MUSL_JDK=0; TAR=1
for a in "$@"; do case $a in
  --musl-jdk) MUSL_JDK=1;; --no-tar) TAR=0;;
  *) echo "argumen tak dikenal: $a" >&2; exit 2;; esac; done

ALPINE_BRANCH=v3.25
MINIROOTFS=alpine-minirootfs-3.25.0-x86_64.tar.gz
MINIROOTFS_SHA256=2ca566adec81d9e0002c2a50366c3a139236bfc9b5763165fd02809613bab568
APK_STATIC=apk-tools-static-3.0.15-r0.apk
DROIDUIN_VER=0.4.8
DROIDUIN_DEB=droiduin_${DROIDUIN_VER}_amd64.deb
DROIDUIN_SHA256=e2ef472198a86885e4731b7fed683521c5df52d918fe2a0a6b98bc6aaba99ab4

fetch() { # url file sha256(optional)
  if [ ! -f "$CACHE/$2" ]; then nice -n 10 curl -fsSL --retry 5 -o "$CACHE/$2.part" "$1" && mv "$CACHE/$2.part" "$CACHE/$2"; fi
  if [ -n "${3:-}" ]; then echo "$3  $CACHE/$2" | sha256sum -c - >/dev/null || { echo "SHA256 TIDAK COCOK: $2" >&2; exit 1; }; fi
}
fetch "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64/$MINIROOTFS" "$MINIROOTFS" "$MINIROOTFS_SHA256"
fetch "https://dl-cdn.alpinelinux.org/alpine/$ALPINE_BRANCH/main/x86_64/$APK_STATIC" "$APK_STATIC"
fetch "https://github.com/allenguarnes/droiduin/releases/download/v$DROIDUIN_VER/$DROIDUIN_DEB" "$DROIDUIN_DEB" "$DROIDUIN_SHA256"

# --- rootfs Alpine (musl) ---
for m in dev/shm proc dev/null dev/zero dev/full dev/random dev/urandom dev/tty; do umount "$ROOTFS/$m" 2>/dev/null || true; done
rm -rf "$ROOTFS"; mkdir -p "$ROOTFS"
tar -xzf "$CACHE/$MINIROOTFS" -C "$ROOTFS"
cat > "$ROOTFS/etc/apk/repositories" <<EOF
https://dl-cdn.alpinelinux.org/alpine/$ALPINE_BRANCH/main
https://dl-cdn.alpinelinux.org/alpine/$ALPINE_BRANCH/community
EOF
cp /etc/resolv.conf "$ROOTFS/etc/resolv.conf" 2>/dev/null || echo 'nameserver 1.1.1.1' > "$ROOTFS/etc/resolv.conf"

# apk statis dari host, --root ke rootfs (tanpa chroot/docker)
mkdir -p "$CACHE/apk-static"
tar -xzf "$CACHE/$APK_STATIC" -C "$CACHE/apk-static" sbin/apk.static 2>/dev/null || tar -xzf "$CACHE/$APK_STATIC" -C "$CACHE/apk-static"
APK=$(find "$CACHE/apk-static" -name 'apk.static' -o -name apk | head -1)
# cage=wlroots kiosk (headless+pixman), grim=screencopy, wtype=virtual-keyboard,
# wlrctl=virtual-pointer+keyboard, wlr-randr=atur ukuran output, gcompat=diuji (lihat README),
# dbus+pipewire=daemon musl untuk Droiduin (protokol soket, libc bebas beda proses)
PKGS="grim wtype wlrctl wlr-randr gcompat dbus pipewire ca-certificates tzdata libdrm pixman libxkbcommon eudev-libs libseat seatd libdisplay-info libliftoff libinput-libs wayland-libs-server wayland-libs-client"
[ "$MUSL_JDK" = 1 ] && PKGS="$PKGS openjdk25-jre-headless"
nice -n 10 "$APK" --root "$ROOTFS" --initdb --no-cache --allow-untrusted \
  --repositories-file "$ROOTFS/etc/apk/repositories" add $PKGS

# --- cage+wlroots dari source: headless+pixman saja ---
# Paket apk cage menarik mesa+LLVM (terukur 273 MiB) padahal renderer pixman
# tidak butuh GPU/EGL. Build sendiri: wlroots 0.20.2 + cage 0.3.1 (MIT),
# tanpa gles2/vulkan/gbm/xwayland. Hasil cage ~224K + libwlroots ~3,3M.
WLROOTS_TGZ=wlroots-0.20.2.tar.gz
WLROOTS_SHA256=972c7ac44b17828f4702bfae7cd8347346a3fb5b2c1076cfa2c3fcedac5ec343
CAGE_TGZ=cage-0.3.1.tar.gz
CAGE_SHA256=6dc1619665acd367e0174c93b234002549a66f55f1de9197d67f0305415babc8
fetch "https://gitlab.freedesktop.org/wlroots/wlroots/-/archive/0.20.2/$WLROOTS_TGZ" "$WLROOTS_TGZ" "$WLROOTS_SHA256"
fetch "https://github.com/cage-kiosk/cage/archive/refs/tags/v0.3.1/$CAGE_TGZ" "$CAGE_TGZ" "$CAGE_SHA256"
BUILDROOT=$CACHE/build-rootfs
if [ ! -x "$BUILDROOT/usr/bin/cage" ]; then
  for m in dev/shm proc dev/null dev/zero dev/full dev/random dev/urandom dev/tty; do umount "$BUILDROOT/$m" 2>/dev/null || true; done
  rm -rf "$BUILDROOT"; mkdir -p "$BUILDROOT"
  tar -xzf "$CACHE/$MINIROOTFS" -C "$BUILDROOT"
  cp "$ROOTFS/etc/apk/repositories" "$BUILDROOT/etc/apk/repositories"
  cp /etc/resolv.conf "$BUILDROOT/etc/resolv.conf" 2>/dev/null || true
  nice -n 10 "$APK" --root "$BUILDROOT" --initdb --no-cache --allow-untrusted \
    --repositories-file "$BUILDROOT/etc/apk/repositories" add \
    build-base meson ninja pkgconf wayland-dev wayland-protocols libdrm-dev \
    pixman-dev libxkbcommon-dev libinput-dev eudev-dev libseat-dev hwdata-dev \
    libdisplay-info-dev libliftoff-dev linux-headers >/dev/null
  mkdir -p "$BUILDROOT/src" "$BUILDROOT/proc" "$BUILDROOT/dev/shm"
  tar -xzf "$CACHE/$WLROOTS_TGZ" -C "$BUILDROOT/src"
  tar -xzf "$CACHE/$CAGE_TGZ" -C "$BUILDROOT/src"
  # chroot butuh /dev/null dkk; bind-mount per berkas (mknod sering ditolak)
  mount -t proc proc "$BUILDROOT/proc" 2>/dev/null || true
  for d in null zero full random urandom tty; do
    touch "$BUILDROOT/dev/$d"; mount --bind "/dev/$d" "$BUILDROOT/dev/$d" 2>/dev/null || true
  done
  mount -t tmpfs tmpfs "$BUILDROOT/dev/shm" 2>/dev/null || true
  nice -n 10 chroot "$BUILDROOT" /bin/sh -ec '
    cd /src/wlroots-0.20.2
    meson setup build --prefix=/usr --buildtype=release -Dexamples=false -Dxwayland=disabled \
      -Dcolor-management=disabled -Drenderers= -Dbackends=drm,libinput \
      -Dallocators=udmabuf >/tmp/wlr-setup.log 2>&1
    ninja -C build -j2 >/tmp/wlr-build.log 2>&1
    ninja -C build install >/dev/null
    cd /src/cage-0.3.1
    meson setup build --prefix=/usr --buildtype=release >/tmp/cage-setup.log 2>&1
    ninja -C build -j2 >/tmp/cage-build.log 2>&1
    ninja -C build install >/dev/null'
  for m in dev/shm proc dev/null dev/zero dev/full dev/random dev/urandom dev/tty; do umount "$BUILDROOT/$m" 2>/dev/null || true; done
fi
# asteros-input: tap/move absolut (wlrctl hanya relatif) — 14K, MIT
if [ ! -x "$BUILDROOT/usr/bin/asteros-input" ]; then
  cp scripts/asteros-input.c "$BUILDROOT/src/"
  mount -t proc proc "$BUILDROOT/proc" 2>/dev/null || true
  for d in null zero full random urandom tty; do
    touch "$BUILDROOT/dev/$d"; mount --bind "/dev/$d" "$BUILDROOT/dev/$d" 2>/dev/null || true
  done
  mount -t tmpfs tmpfs "$BUILDROOT/dev/shm" 2>/dev/null || true
  nice -n 10 chroot "$BUILDROOT" /bin/sh -ec '
    cd /src
    wayland-scanner client-header wlroots-0.20.2/protocol/wlr-virtual-pointer-unstable-v1.xml wlr-virtual-pointer-unstable-v1-client-protocol.h
    wayland-scanner private-code wlroots-0.20.2/protocol/wlr-virtual-pointer-unstable-v1.xml wlr-virtual-pointer-protocol.c
    cc -O2 -Wall -o /usr/bin/asteros-input asteros-input.c wlr-virtual-pointer-protocol.c $(pkg-config --cflags --libs wayland-client)
    strip /usr/bin/asteros-input'
  for m in dev/shm proc dev/null dev/zero dev/full dev/random dev/urandom dev/tty; do umount "$BUILDROOT/$m" 2>/dev/null || true; done
fi
cp "$BUILDROOT/usr/bin/asteros-input" "$ROOTFS/usr/bin/asteros-input"
cp "$BUILDROOT/usr/bin/cage" "$ROOTFS/usr/bin/cage"
cp "$BUILDROOT/usr/lib/libwlroots-0.20.so" "$ROOTFS/usr/lib/libwlroots-0.20.so"
strip "$ROOTFS/usr/bin/cage" "$ROOTFS/usr/lib/libwlroots-0.20.so" 2>/dev/null || true
mkdir -p "$ROOTFS/usr/share/licenses/cage" "$ROOTFS/usr/share/licenses/wlroots"
cp "$BUILDROOT/src/cage-0.3.1/LICENSE" "$ROOTFS/usr/share/licenses/cage/" 2>/dev/null || true
cp "$BUILDROOT/src/wlroots-0.20.2/LICENSE" "$ROOTFS/usr/share/licenses/wlroots/" 2>/dev/null || true

# --- Droiduin .deb resmi (Apache-2.0, termasuk OpenJDK 25 JRE bawaan) ---
mkdir -p "$CACHE/debx"
( cd "$CACHE/debx" && ar x "../$DROIDUIN_DEB" )
tar -xJf "$CACHE/debx/data.tar.xz" -C "$ROOTFS" ./usr ./etc/apparmor.d 2>/dev/null || tar -xf "$CACHE/debx/data.tar.xz" -C "$ROOTFS" ./usr
cp "$ROOT/LICENSE-DROIDUIN" "$ROOTFS/usr/share/doc/droiduin/LICENSE.apache-2.0" 2>/dev/null || true

# --- Lapisan glibc asli (Debian trixie, glibc 2.41) ---
# gcompat saja tidak cukup untuk Droiduin+JVM (bukti di evidence/gcompat.txt).
# Library glibc ditaruh di path multiarch Debian (/lib/x86_64-linux-gnu) agar
# tidak bentrok soname dengan library musl di /usr/lib; loader glibc mencarinya
# sebagai direktori bawaan. Hanya .so yang diambil, bukan seluruh paket Debian.
GLIBC_DEBS="
pool/main/g/glibc/libc6_2.41-12+deb13u5_amd64.deb
pool/main/g/gcc-14/libgcc-s1_14.2.0-19_amd64.deb
pool/main/g/gcc-14/libstdc++6_14.2.0-19_amd64.deb
pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.1-1+deb13u1_amd64.deb
pool/main/libf/libffi/libffi8_3.4.8-2_amd64.deb
pool/main/e/expat/libexpat1_2.9.0-1~deb13u1_amd64.deb
pool/main/libp/libpng1.6/libpng16-16t64_1.6.48-1+deb13u6_amd64.deb
pool/main/b/brotli/libbrotli1_1.1.0-2+deb13u1_amd64.deb
pool/main/b/bzip2/libbz2-1.0_1.0.8-6_amd64.deb
pool/main/f/freetype/libfreetype6_2.13.3+dfsg-1+deb13u2_amd64.deb
pool/main/f/fontconfig/libfontconfig1_2.15.0-2.3_amd64.deb
pool/main/w/wayland/libwayland-client0_1.23.1-3_amd64.deb
pool/main/w/wayland/libwayland-egl1_1.23.1-3_amd64.deb
pool/main/libx/libxkbcommon/libxkbcommon0_1.7.0-2_amd64.deb
pool/main/libg/libglvnd/libglvnd0_1.7.0-1+b2_amd64.deb
pool/main/libg/libglvnd/libegl1_1.7.0-1+b2_amd64.deb
pool/main/libg/libglvnd/libgl1_1.7.0-1+b2_amd64.deb
pool/main/libg/libglvnd/libgles2_1.7.0-1+b2_amd64.deb
pool/main/libg/libglvnd/libglx0_1.7.0-1+b2_amd64.deb
pool/main/libx/libx11/libx11-6_1.8.12-1_amd64.deb
pool/main/libx/libxcb/libxcb1_1.17.0-2+b1_amd64.deb
pool/main/libx/libxau/libxau6_1.0.11-1_amd64.deb
pool/main/libx/libxdmcp/libxdmcp6_1.1.5-1_amd64.deb
pool/main/p/pipewire/libpipewire-0.3-0t64_1.4.2-1_amd64.deb
pool/main/d/dbus/libdbus-1-3_1.16.2-2_amd64.deb
pool/main/s/systemd/libsystemd0_257.13-1~deb13u1_amd64.deb
pool/main/libc/libcap2/libcap2_2.75-10+deb13u1+b3_amd64.deb
pool/main/v/vulkan-loader/libvulkan1_1.4.309.0-1_amd64.deb
"
mkdir -p "$ROOTFS/lib/x86_64-linux-gnu" "$CACHE/glibc-debs"
: > evidence/glibc-debs.lock.tmp
for p in $GLIBC_DEBS; do
  f=$(basename "$p")
  if [ ! -f "$CACHE/glibc-debs/$f" ]; then
    nice -n 10 curl -fsSL --retry 5 -o "$CACHE/glibc-debs/$f.part" "https://deb.debian.org/debian/$p"
    mv "$CACHE/glibc-debs/$f.part" "$CACHE/glibc-debs/$f"
  fi
  ( cd "$CACHE/glibc-debs" && sha256sum "$f" ) >> evidence/glibc-debs.lock.tmp
  rm -rf "$CACHE/glibc-x"; mkdir -p "$CACHE/glibc-x"
  ( cd "$CACHE/glibc-x" && ar x "../glibc-debs/$f" && tar -xf data.tar.* )
  # hanya library multiarch (+ loader); fontconfig config diambil terpisah di bawah
  cp -a "$CACHE/glibc-x/lib/x86_64-linux-gnu/." "$ROOTFS/lib/x86_64-linux-gnu/" 2>/dev/null || true
  cp -a "$CACHE/glibc-x/usr/lib/x86_64-linux-gnu/." "$ROOTFS/lib/x86_64-linux-gnu/" 2>/dev/null || true
done
mv evidence/glibc-debs.lock.tmp evidence/glibc-debs.lock
# loader glibc menggantikan symlink gcompat di /lib64 (gcompat tetap terpasang
# untuk binary glibc lain yang diarahkan manual, tapi Droiduin/JVM pakai glibc asli)
mkdir -p "$ROOTFS/lib64"
ln -sf ../lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 "$ROOTFS/lib64/ld-linux-x86-64.so.2"
# fontconfig: pakai konfigurasi Alpine (musl) yang sama formatnya; pastikan ada
[ -f "$ROOTFS/etc/fonts/fonts.conf" ] || { mkdir -p "$ROOTFS/etc/fonts"; cp scripts/fonts.conf "$ROOTFS/etc/fonts/fonts.conf"; }

# --- skrip sesi AsterOS ---
mkdir -p "$ROOTFS/opt/asteros-android" "$ROOTFS/run/asteros" "$ROOTFS/root/.droiduin"
cp scripts/session.sh scripts/input-dispatch.sh "$ROOTFS/opt/asteros-android/"
chmod +x "$ROOTFS/opt/asteros-android/"*.sh
ln -sf /opt/asteros-android/session.sh "$ROOTFS/usr/local/bin/asteros-android-session" 2>/dev/null || true

# --- ukuran ---
{
  echo "tanggal: $(date -u +%FT%TZ)  musl_jdk=$MUSL_JDK"
  echo "minirootfs: $(stat -c%s "$CACHE/$MINIROOTFS") byte"
  echo "droiduin_deb: $(stat -c%s "$CACHE/$DROIDUIN_DEB") byte (v$DROIDUIN_VER, Apache-2.0, termasuk OpenJDK 25 JRE)"
  echo "glibc_debs_total: $(du -sb "$CACHE/glibc-debs" | cut -f1) byte"
  echo "rootfs_total: $(du -sb "$ROOTFS" | cut -f1) byte"
  du -sh "$ROOTFS/usr/lib/droiduin" "$ROOTFS/lib/x86_64-linux-gnu" "$ROOTFS/usr/lib" 2>/dev/null
  "$APK" --root "$ROOTFS" info -s 2>/dev/null | sort -k2 -n -r | head -15 || true
} | tee evidence/ukuran.txt

if [ "$TAR" = 1 ]; then
  nice -n 10 tar -I 'zstd -10 -T2' -cf asteros-alpine-android-rootfs.tar.zst -C "$ROOTFS" .
  ls -lh asteros-alpine-android-rootfs.tar.zst | tee -a evidence/ukuran.txt
  sha256sum asteros-alpine-android-rootfs.tar.zst | tee -a evidence/ukuran.txt
fi
echo "SELESAI: $ROOTFS"
