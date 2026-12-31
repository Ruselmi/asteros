#!/bin/sh
# Sesi Android headless untuk AsterOS (jalan DI DALAM rootfs Alpine).
#   asteros-android-session <file.apk|nama.paket> [lebarxtinggi]
# - cage (wlroots) headless + renderer pixman (tanpa GPU), satu jendela penuh.
# - Droiduin membuka APK; renderer raster (CPU) agar tidak butuh EGL/GPU.
# - Frame: grim (zwlr_screencopy_v1) -> /run/asteros/frame.jpg (JPEG q70,
#   atomik, FRAME_INTERVAL bawaan 0.08 dtk ~12 fps) untuk streaming ke
#   jendela AsterOS; frame.png ditulis berkala untuk bukti screenshot.
# - Input: tulis baris ke FIFO /run/asteros/input:
#     tap X Y | move X Y | key Return | key Escape | type teks bebas
#   diteruskan via wlrctl (virtual-pointer) dan wtype (virtual-keyboard).
set -u
APP=${1:?pakai: session.sh <file.apk|paket> [WxH]}
SIZE=${2:-540x960}
export HOME=${ASTEROS_HOME:-/root}
export XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/asteros/xdg}
export DROIDUIN_HOST=none DROIDUIN_AUDIO=${DROIDUIN_AUDIO:-null}
export DROIDUIN_RENDERER=${DROIDUIN_RENDERER:-raster}
export DROIDUIN_CAPTION=off
# Sandbox user-namespace Droiduin butuh kernel+AppArmor yang mendukung;
# di chroot/container tanpa itu, matikan agar aplikasi tetap start.
export DROIDUIN_NO_USERNS=${DROIDUIN_NO_USERNS:-1}
mkdir -p "$XDG_RUNTIME_DIR" /run/asteros; chmod 700 "$XDG_RUNTIME_DIR"
rm -f /run/asteros/input /run/asteros/frame.png /run/asteros/frame.jpg /run/asteros/ready
mkfifo /run/asteros/input

# bus sesi dbus (portal/notifikasi degradasi tanpanya, tapi lebih baik ada)
if command -v dbus-daemon >/dev/null && [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
  eval "$(dbus-launch --sh-syntax 2>/dev/null)" || true
  export DBUS_SESSION_BUS_ADDRESS
fi
# PipeWire (audio) opsional: DROIDUIN_AUDIO=null melewatinya
if [ "$DROIDUIN_AUDIO" != null ] && command -v pipewire >/dev/null; then
  pipewire >/run/asteros/pipewire.log 2>&1 &
fi

# pasang APK bila diberi file; nama paket hasil install dicetak droiduin
PKG=$APP
if [ -f "$APP" ]; then
  echo "[session] install $APP"
  nice -n 10 droiduin install "$APP" > /run/asteros/install.log 2>&1; rc=$?
  cat /run/asteros/install.log
  [ $rc -eq 0 ] || { echo "[session] install GAGAL rc=$rc"; exit $rc; }
  PKG=$(droiduin list 2>/dev/null | awk 'NR==1{print $1}')
  # bila banyak aplikasi, ambil dari log install bila ada pola paket
  P=$(grep -oE '[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+' /run/asteros/install.log | tail -1)
  [ -n "${P:-}" ] && PKG=$P
  echo "[session] paket: $PKG"
fi
echo "$PKG" > /run/asteros/package
OUTPUT_W=${SIZE%x*}; OUTPUT_H=${SIZE#*x}; export OUTPUT_W OUTPUT_H

# inner: jalan sebagai aplikasi cage; frame-loop & input-dispatch adalah
# klien Wayland terpisah ke soket yang sama (screencopy/virtual-input).
cat > /run/asteros/inner.sh <<EOF
#!/bin/sh
export XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR OUTPUT_W=$OUTPUT_W OUTPUT_H=$OUTPUT_H
# atur ukuran output headless (bila cage mendukung output-management)
wlr-randr --output HEADLESS-1 --custom-mode $SIZE >/run/asteros/wlr-randr.log 2>&1 || true
( n=0; while :; do
    if grim -t jpeg -q 70 /run/asteros/frame.tmp.jpg 2>/run/asteros/grim.log \
       && [ -s /run/asteros/frame.tmp.jpg ]; then
      mv /run/asteros/frame.tmp.jpg /run/asteros/frame.jpg 2>/dev/null; touch /run/asteros/ready
    fi
    n=$((n+1))
    if [ $((n % 25)) -eq 1 ]; then
      grim /run/asteros/frame.tmp.png 2>/dev/null && [ -s /run/asteros/frame.tmp.png ] && mv /run/asteros/frame.tmp.png /run/asteros/frame.png 2>/dev/null
    fi
    sleep \${FRAME_INTERVAL:-0.08}
  done ) &
/opt/asteros-android/input-dispatch.sh </run/asteros/input >/run/asteros/input.log 2>&1 &
echo "[inner] droiduin run $PKG (WAYLAND_DISPLAY=\$WAYLAND_DISPLAY)"
exec nice -n 10 droiduin run --log --verbose "$PKG"
EOF
chmod +x /run/asteros/inner.sh

echo "[session] cage headless $SIZE, renderer pixman; frame=/run/asteros/frame.jpg input=/run/asteros/input"
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_HEADLESS_OUTPUTS=1 WLR_LIBINPUT_NO_DEVICES=1 \
  exec cage -- /run/asteros/inner.sh
