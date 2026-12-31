#!/bin/sh
# Uji nyata di VM/laptop Linux x86_64 (butuh root untuk chroot+mount):
#   sudo sh scripts/test-chroot.sh [file.apk] [WxH] [detik-tunggu]
# Mount /proc + /dev/shm ke rootfs, jalankan sesi headless, tunggu frame,
# kirim tap+key lewat FIFO input, simpan screenshot ke evidence/shot.png.
set -eu
cd "$(dirname "$0")/.."
APK=${1:-cache/F-Droid.apk}; SIZE=${2:-540x960}; WAIT=${3:-90}
[ -d rootfs/usr/lib/droiduin ] || { echo "rootfs belum dibangun: sh scripts/build-rootfs.sh" >&2; exit 1; }
mkdir -p rootfs/proc rootfs/dev/shm rootfs/tmp evidence
cp "$APK" rootfs/tmp/test.apk
rm -f rootfs/run/asteros/frame.png rootfs/run/asteros/ready
mount -t proc proc rootfs/proc 2>/dev/null || true
for d in null zero full random urandom tty; do
  touch "rootfs/dev/$d"; mount --bind "/dev/$d" "rootfs/dev/$d" 2>/dev/null || true
done
mount -t tmpfs tmpfs rootfs/dev/shm 2>/dev/null || true
cleanup() {
  kill "$SESS" 2>/dev/null || true
  sleep 1; kill -9 "$SESS" 2>/dev/null || true
  for m in dev/shm proc dev/null dev/zero dev/full dev/random dev/urandom dev/tty; do
    umount "rootfs/$m" 2>/dev/null || true
  done
}
nice -n 10 timeout -k 5 $((WAIT + 60)) chroot rootfs /opt/asteros-android/session.sh /tmp/test.apk "$SIZE" \
  > evidence/session.log 2>&1 &
SESS=$!
trap cleanup EXIT INT TERM
i=0
while [ $i -lt "$WAIT" ]; do
  if [ -f rootfs/run/asteros/frame.png ] && [ "$(stat -c%s rootfs/run/asteros/frame.png)" -gt 8000 ]; then break; fi
  kill -0 "$SESS" 2>/dev/null || { echo "sesi mati lebih awal, lihat evidence/session.log"; tail -30 evidence/session.log; exit 1; }
  sleep 2; i=$((i + 2)); echo "  tunggu frame... ${i}s ukuran=$(stat -c%s rootfs/run/asteros/frame.png 2>/dev/null || echo 0)"
done
sleep 5
cp rootfs/run/asteros/frame.png evidence/shot-1.png
echo "shot-1: $(stat -c%s evidence/shot-1.png) byte"
# uji input balik: tap tengah + tombol Escape, lalu frame kedua
( echo "tap 450 910" ) > rootfs/run/asteros/input || true
sleep 4
cp rootfs/run/asteros/frame.png evidence/shot-2.png 2>/dev/null || true
echo "shot-2: $(stat -c%s evidence/shot-2.png 2>/dev/null || echo tidak-ada) byte"
tail -20 evidence/session.log
