#!/bin/sh
# Bangun asteros-payload.zip dari bagian payload di folder $1 (default payload-parts).
# Verifikasi SHA-256 tiap bagian terhadap payload-manifest.json sebelum dibundel.
# Zip mode store: isinya tar.gz/tar.zst yang sudah terkompresi, jangan kompres ulang.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
PARTS=${1:-payload-parts}
OUT=${2:-asteros-payload.zip}
python3 - "$ROOT" "$PARTS" "$OUT" <<'PY'
import hashlib, json, pathlib, sys, zipfile
root, parts, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3])
man = json.loads((root/"packaging/allinone/payload-manifest.json").read_text())
with zipfile.ZipFile(out, "w", zipfile.ZIP_STORED, allowZip64=True) as z:
    for b in man["bagian"]:
        f = parts / b["nama"]
        if not f.exists():
            sys.exit(f"bagian payload hilang: {f}")
        h = hashlib.sha256()
        with f.open("rb") as fh:
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
        if h.hexdigest() != b["sha256"] or f.stat().st_size != b["ukuran"]:
            sys.exit(f"checksum/ukuran tidak cocok: {b['nama']} {h.hexdigest()} {f.stat().st_size}")
        print(f"OK {b['nama']} {f.stat().st_size} sha256 cocok")
        z.write(f, f"payload/{b['nama']}")
    z.write(root/"packaging/allinone/payload-manifest.json", "payload/payload-manifest.json")
    for lic in sorted((root/"packaging/allinone/licenses").glob("*.txt")):
        z.write(lic, f"payload/licenses/{lic.name}")
print(f"payload zip: {out} {out.stat().st_size} byte")
PY
sha256sum "$OUT" || shasum -a 256 "$OUT"
