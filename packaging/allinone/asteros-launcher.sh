#!/bin/sh
# Launcher AsterOS Linux (.deb / AppImage): ekstrak payload all-in-one
# sekali ke ~/.local/share/asteros/payload, lalu jalankan backend Rust
# dan buka shell di browser bawaan. ASTEROS_NO_BROWSER=1 untuk uji CI.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# .deb: /usr/lib/asteros + /usr/share/asteros; AppImage: usr/lib + usr/share di AppDir.
LIB=${ASTEROS_LIB:-$HERE}
SHARE=${ASTEROS_SHARE:-$HERE/../share/asteros}
[ -f "$SHARE/asteros-payload.zip" ] || SHARE=$HERE
DATA=${ASTER_DATA:-$HOME/.local/share/asteros/data}
PAYLOAD_DIR=${ASTEROS_PAYLOAD_DIR:-$HOME/.local/share/asteros/payload}
mkdir -p "$DATA" "$PAYLOAD_DIR"
if [ ! -f "$PAYLOAD_DIR/.terkstrak-0.1.3" ]; then
  echo "AsterOS: mengekstrak payload lengkap (sekali saja) ke $PAYLOAD_DIR ..."
  python3 - "$SHARE/asteros-payload.zip" "$PAYLOAD_DIR" <<'PY'
import pathlib, sys, zipfile
src, dst = sys.argv[1], pathlib.Path(sys.argv[2])
with zipfile.ZipFile(src) as z:
    for info in z.infolist():
        name = info.filename
        if name.startswith("payload/"):
            name = name[len("payload/"):]
        if not name or name.endswith("/"):
            continue
        target = dst / name
        target.parent.mkdir(parents=True, exist_ok=True)
        with z.open(info) as r, target.open("wb") as w:
            while True:
                chunk = r.read(1 << 20)
                if not chunk:
                    break
                w.write(chunk)
        print("  ", name, target.stat().st_size)
PY
  touch "$PAYLOAD_DIR/.terkstrak-0.1.3"
fi
export ASTER_ROOT=${ASTER_ROOT:-$SHARE/runtime}
export ASTER_DATA=$DATA
export ASTER_VERSION=${ASTER_VERSION:-0.1.3}
export ASTER_PAYLOAD_DIR=$PAYLOAD_DIR
# Node terbundel di paket (terminal asli tanpa install Node manual).
[ -x "$LIB/node" ] && export ASTER_NODE=$LIB/node
export PORT=${PORT:-8787}
"$LIB/asteros-backend" &
BACKEND_PID=$!
trap 'kill $BACKEND_PID 2>/dev/null || true' INT TERM EXIT
i=0
while [ $i -lt 60 ]; do
  if python3 -c "import urllib.request,sys; d=urllib.request.urlopen('http://127.0.0.1:$PORT/api/health',timeout=2).read().decode(); sys.exit(0 if 'asteros-backend' in d else 1)" 2>/dev/null; then
    echo "AsterOS sehat di http://127.0.0.1:$PORT/ (payload: $PAYLOAD_DIR)"
    break
  fi
  i=$((i+1)); sleep 0.5
done
if [ "${ASTEROS_NO_BROWSER:-0}" != "1" ]; then
  (xdg-open "http://127.0.0.1:$PORT/" >/dev/null 2>&1 || true) &
fi
wait $BACKEND_PID
