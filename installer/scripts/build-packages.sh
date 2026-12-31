#!/bin/sh
# Bangun paket AsterOS (.tar.gz) + packages.manifest.json dengan ukuran &
# SHA-256 asli. URL menunjuk GitHub Releases repo Ruselmi/asteros
# (placeholder sampai repo dibuat Rayhan; jangan push dari sini).
# Pakai: sh installer/scripts/build-packages.sh [versi]
set -eu
VERSI="${1:-v0.1.0}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DIST="$ROOT/installer/dist"
REPO="Ruselmi/asteros"
mkdir -p "$DIST"
cd "$ROOT"

# tar deterministik-ish: urutan nama, owner 0, mtime tetap, gzip -n
paket() { # id berkas -- path...
  id="$1"; berkas="$2"; shift 2
  echo "== $id -> $berkas"
  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime='2026-01-01' \
      -cf - "$@" | gzip -n -6 > "$DIST/$berkas"
}

# inti: shell + backend Rust + sidecar Node (wajib)
[ -x backend-rust/target/release/asteros-backend ] || {
  echo "backend-rust belum ter-build: cd backend-rust && cargo build --release" >&2; exit 1; }
mkdir -p "$DIST/.stage/shell" "$DIST/.stage/backend" "$DIST/.stage/backend-rust" "$DIST/.stage/data"
cp shell/index.html "$DIST/.stage/shell/"
cp backend/server.mjs backend/monitor-live.mjs "$DIST/.stage/backend/"
cp backend-rust/target/release/asteros-backend "$DIST/.stage/backend-rust/"
(cd "$DIST/.stage" && tar --sort=name --owner=0 --group=0 --numeric-owner \
   --mtime='2026-01-01' -cf - shell backend backend-rust data | gzip -n -6 \
   > "$DIST/asteros-inti-$VERSI.tar.gz")
rm -rf "$DIST/.stage"

# linux-minimal: unkernel + image Buildroot/Alpine + overlay container
paket linux-minimal "asteros-linux-minimal-$VERSI.tar.gz" \
  unkernel-test/package linux/aster-buildroot.ext4 buildroot/overlay

# dev: cache .apk nodejs/npm/python3/git/curl/nano (dependensi lain diambil
# apk dari mirror Alpine saat boot pertama; lihat deskripsi manifest)
DEV=$(cd data/.apk-cache && ls nodejs-*.apk npm-*.apk python3-*.apk git-*.apk curl-*.apk nano-*.apk 2>/dev/null | sed 's|^|data/.apk-cache/|')
# shellcheck disable=SC2086
paket dev "asteros-dev-$VERSI.tar.gz" $DEV data/packages.json

# tinydroid: bundel 0.11.1 Apache 2.0 dari tinydroid-bundle/stage
# (biner Windows + Linux x86_64 + image bersama + LICENSE.txt/NOTICE.txt;
# asal-usul & hash di tinydroid-bundle/README.md). JANGAN ganti dengan
# biner 0.11.4+ — lisensinya PolyForm Noncommercial.
if [ -x tinydroid-bundle/stage/tinydroid/tinydroid ] && \
   [ -f tinydroid-bundle/stage/tinydroid/tinydroid.exe ] && \
   [ -f tinydroid-bundle/stage/tinydroid/LICENSE.txt ] && \
   [ -f tinydroid-bundle/stage/tinydroid/NOTICE.txt ]; then
  mkdir -p "$DIST/.stage"
  cp -a tinydroid-bundle/stage/tinydroid "$DIST/.stage/tinydroid"
  (cd "$DIST/.stage" && tar --sort=name --owner=0 --group=0 --numeric-owner \
     --mtime='2026-01-01' -cf - tinydroid | gzip -n -9 > "$DIST/asteros-tinydroid-$VERSI.tar.gz")
  rm -rf "$DIST/.stage"
else
  echo "!! bundel Tinydroid 0.11.1 tidak ditemukan di tinydroid-bundle/stage, paket dilewati" >&2
fi

# browser opsional
[ -d chromium ] && paket browser-chromium "asteros-browser-chromium-$VERSI.tar.gz" chromium
[ -d servo ] && paket browser-servo "asteros-browser-servo-$VERSI.tar.gz" servo

[ -d artcraft ] && paket artcraft-office "asteros-artcraft-office-$VERSI.tar.gz" artcraft

# media: resep paket apk (ffmpeg dll belum ada di cache; guest mengunduh
# dari mirror Alpine saat pertama dipakai — unduhan installer tetap kecil)
mkdir -p "$DIST/.stage/data"
cat > "$DIST/.stage/data/media-packages.json" <<'JSON'
{"packages":["ffmpeg","imagemagick","sqlite","jq","ripgrep","htop"],
 "catatan":"Dipasang apk dari mirror Alpine di guest saat pertama boot setelah paket ini dipilih."}
JSON
(cd "$DIST/.stage" && tar --sort=name --owner=0 --group=0 --numeric-owner \
   --mtime='2026-01-01' -cf - data/media-packages.json | gzip -n -6 > "$DIST/asteros-media-$VERSI.tar.gz")
rm -rf "$DIST/.stage"

# manifest dari berkas yang benar-benar terbangun
python3 - "$DIST" "$VERSI" "$REPO" "$ROOT/installer/packages.manifest.json" <<'PY'
import hashlib, json, os, sys
dist, versi, repo, keluar = sys.argv[1:5]
meta = {
 "inti": ("Inti AsterOS", "Shell + backend Rust + sidecar Node. Wajib.", True, True),
 "linux-minimal": ("Linux minimal", "unkernel + Alpine/Buildroot + container. Terminal & aplikasi Linux.", False, True),
 "dev": ("Developer", "Node.js, npm, Python, git, curl, nano (cache apk; dependensi lain dari mirror Alpine).", False, False),
 "tinydroid": ("Android (Tinydroid 0.11.1)", "Runtime APK Android API 30 — Tinydroid 0.11.1 berlisensi Apache 2.0 (LICENSE.txt + NOTICE.txt di dalam paket), biner Windows x86_64 + Linux x86_64 dalam satu paket. Versi Tinydroid yang lebih baru (0.11.4+) berlisensi PolyForm Noncommercial, jadi tidak dibundel.", False, False),
 "browser-chromium": ("Browser Chromium", "chrome-headless-shell untuk situs berat.", False, False),
 "browser-servo": ("Browser Servo", "Mesin Servo eksperimental.", False, False),
 "artcraft-office": ("Office ArtCraft (Word/Grid/DeckCraft)", "Pengganti LibreOffice: WordCraft/GridCraft/DeckCraft WASM lokal (alpha, MIT/Apache). Butuh WebGPU/WebGL2; bukan untuk guest Alpine musl.", False, False),
 "media": ("Media & alat", "Resep ffmpeg/ImageMagick/sqlite/jq/ripgrep/htop; guest mengunduh dari mirror Alpine.", False, False),
}
paket = []
for pid, (nama, desk, wajib, bawaan) in meta.items():
    berkas = f"asteros-{pid}-{versi}.tar.gz"
    path = os.path.join(dist, berkas)
    if not os.path.exists(path):
        print(f"!! {berkas} tidak ada, dilewati dari manifest", file=sys.stderr); continue
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for blok in iter(lambda: f.read(1 << 20), b""): h.update(blok)
    paket.append({"id": pid, "nama": nama, "deskripsi": desk, "wajib": wajib,
                  "bawaan": bawaan, "berkas": berkas,
                  "ukuran": os.path.getsize(path), "sha256": h.hexdigest(),
                  "url": f"https://github.com/{repo}/releases/download/{versi}/{berkas}"})
json.dump({"versi": versi, "repo": repo, "paket": paket},
          open(keluar, "w"), indent=2, ensure_ascii=False)
print(f"manifest: {keluar} ({len(paket)} paket)")
for p in paket: print(f"  {p['id']:<18} {p['ukuran']:>12} B  {p['sha256'][:12]}...")
PY
ls -lh "$DIST"
