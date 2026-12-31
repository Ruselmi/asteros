#!/usr/bin/env python3
"""Bangun update-manifest.json delta AsterOS + simulasi byte unduhan.

Format: {"versi": "0.1.4", "komponen": [{nama, versi, url, ukuran,
sha256, tujuan}, ...]}.

Komponen shell/backend berubah tiap rilis: asetnya diunggah ke release
v<versi> dan sha256/ukuran dihitung dari berkas asli hasil build CI.
Komponen payload (linux-minimal, tinydroid, alpine-android, artcraft)
tidak berubah: url+sha256+ukuran diambil apa adanya dari
payload-manifest.json dan menunjuk aset prerelease payload-v0.1.2 yang
sama, jadi update delta dari versi sebelumnya hanya mengunduh
shell+backend platform pengguna, bukan payload ~305 MB lagi.

Berkas packaging/allinone/update-manifest.json di repo adalah templat:
entri payload asli, entri shell/backend sha256/ukuran masih kosong
karena baru diketahui setelah build CI. Manifest yang dipakai updater
adalah aset update-manifest.json di release, yang dihasilkan skrip ini
di CI dari berkas asli.

Contoh CI:
  build-update-manifest.py --shell asteros-shell.zip \
    --backend-windows asteros-backend-windows-x86_64.exe \
    --backend-linux asteros-backend-linux-x86_64 \
    --backend-android asteros-backend-android-arm64 \
    --out update-manifest.json --simulasi-dari 0.1.3
"""
import argparse
import hashlib
import json
import pathlib
import sys
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
PAYLOAD_TAG = "payload-v0.1.2"  # aset payload sama, dipakai ulang

# berkas payload -> (nama komponen, versi komponen, tujuan)
PAYLOAD = {
    "asteros-linux-minimal.tar.gz": ("linux-minimal", "0.1.2"),
    "asteros-tinydroid-0.11.1.tar.gz": ("tinydroid", "0.11.1"),
    "asteros-alpine-android-slim.tar.zst": ("alpine-android", "0.1.2"),
    "asteros-artcraft-office.tar.gz": ("artcraft", "0.1.2"),
}


def buat_shell_zip(out):
    """asteros-shell.zip: shell + sidecar JS, diekstrak ke runtime/.
    Timestamp tetap supaya sha256 stabil untuk isi yang sama."""
    isi = [("shell/index.html", "shell/index.html"),
           ("backend/server.mjs", "backend/server.mjs"),
           ("backend/monitor-live.mjs", "backend/monitor-live.mjs")]
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for sumber, tujuan in isi:
            info = zipfile.ZipInfo(tujuan, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o644 << 16
            z.writestr(info, (ROOT / sumber).read_bytes())
    print(f"shell zip: {out} {pathlib.Path(out).stat().st_size} byte")


def sha256_ukuran(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest(), pathlib.Path(path).stat().st_size


def komponen_berkas(nama, versi, path, repo, tujuan):
    sha, ukuran = sha256_ukuran(path)
    berkas = pathlib.Path(path).name
    return {
        "nama": nama,
        "versi": versi,
        "url": f"https://github.com/{repo}/releases/download/v{versi}/{berkas}",
        "ukuran": ukuran,
        "sha256": sha,
        "tujuan": tujuan,
    }


def bangun(versi, repo, shell, backend_windows, backend_linux, backend_android):
    komponen = [
        # Isi zip: shell/index.html + backend/server.mjs +
        # backend/monitor-live.mjs; diekstrak ke folder runtime.
        komponen_berkas("shell", versi, shell, repo, "runtime"),
        komponen_berkas("backend-windows", versi, backend_windows, repo,
                        "backend/asteros-backend.exe"),
        komponen_berkas("backend-linux", versi, backend_linux, repo,
                        "backend/asteros-backend"),
        komponen_berkas("backend-android", versi, backend_android, repo,
                        "jniLibs/arm64-v8a/libasteros-backend.so"),
    ]
    payload = json.loads(
        (ROOT / "packaging/allinone/payload-manifest.json").read_text())
    for bagian in payload["bagian"]:
        if bagian["nama"] not in PAYLOAD:
            sys.exit(f"bagian payload tidak dikenal: {bagian['nama']}")
        nama, versi_komponen = PAYLOAD[bagian["nama"]]
        komponen.append({
            "nama": nama,
            "versi": versi_komponen,
            "url": (f"https://github.com/{repo}/releases/download/"
                    f"{PAYLOAD_TAG}/{bagian['nama']}"),
            "ukuran": bagian["ukuran"],
            "sha256": bagian["sha256"],
            "tujuan": f"payload/{bagian['nama']}",
        })
    return {"versi": versi, "komponen": komponen}


def byte_delta(lama, baru, platform=None):
    """Byte yang harus diunduh: komponen baru yang sha256-nya beda.

    platform membatasi backend ke satu platform (pengguna hanya
    mengunduh backend platformnya); None = semua komponen.
    """
    sha_lama = {k["nama"]: k["sha256"] for k in lama["komponen"]}
    total = 0
    berubah = []
    for k in baru["komponen"]:
        if (platform and k["nama"].startswith("backend-")
                and k["nama"] != f"backend-{platform}"):
            continue
        if sha_lama.get(k["nama"]) != k["sha256"]:
            total += k["ukuran"]
            berubah.append(k["nama"])
    return total, berubah


def simulasi(baru, versi_lama):
    """Manifest lama simulasi jujur: payload sha sama persis (memang
    aset yang sama), shell/backend dianggap berubah (sha lama tidak
    tercatat karena manifest delta baru mulai v0.1.4; versi beda =>
    hampir pasti beda). Angka dicetak untuk log CI."""
    lama = {"versi": versi_lama, "komponen": []}
    for k in baru["komponen"]:
        salinan = dict(k)
        if k["nama"] == "shell" or k["nama"].startswith("backend-"):
            salinan["versi"] = versi_lama
            salinan["sha256"] = "0" * 64  # penanda "berubah", bukan sha asli lama
        lama["komponen"].append(salinan)
    total_semua = sum(k["ukuran"] for k in baru["komponen"])
    payload = sum(k["ukuran"] for k in baru["komponen"]
                  if k["nama"] in {n for n, _ in PAYLOAD.values()})
    print(f"Simulasi delta {versi_lama} -> {baru['versi']} "
          f"(payload sha sama, shell/backend berubah):")
    print(f"  total semua komponen : {total_semua} byte")
    print(f"  payload tidak berubah: {payload} byte (0 byte diunduh)")
    for platform in ("windows", "linux", "android"):
        byte, berubah = byte_delta(lama, baru, platform)
        print(f"  unduh delta {platform:<8}: {byte} byte "
              f"({', '.join(berubah)})")
        if byte >= payload:
            sys.exit(f"delta {platform} tidak lebih kecil dari payload!")
    byte, berubah = byte_delta(lama, baru)
    print(f"  unduh delta semua    : {byte} byte ({', '.join(berubah)})")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--versi", default="0.1.4")
    ap.add_argument("--repo", default="Ruselmi/asteros")
    ap.add_argument("--shell", help="asteros-shell.zip siap pakai")
    ap.add_argument("--buat-shell-zip", metavar="PATH",
                    help="bangun asteros-shell.zip dari repo ke PATH lalu pakai")
    ap.add_argument("--backend-windows", required=True)
    ap.add_argument("--backend-linux", required=True)
    ap.add_argument("--backend-android", required=True)
    ap.add_argument("--out", default="update-manifest.json")
    ap.add_argument("--simulasi-dari", metavar="VERSI",
                    help="cetak simulasi byte delta dari versi ini")
    args = ap.parse_args()

    if args.buat_shell_zip:
        buat_shell_zip(args.buat_shell_zip)
        args.shell = args.buat_shell_zip
    if not args.shell:
        ap.error("isi --shell atau --buat-shell-zip")
    manifest = bangun(args.versi, args.repo, args.shell,
                      args.backend_windows, args.backend_linux,
                      args.backend_android)
    pathlib.Path(args.out).write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n")
    for k in manifest["komponen"]:
        print(f"OK {k['nama']:<16} {k['ukuran']:>10} byte  {k['sha256'][:16]}…  {k['url']}")
    print(f"update-manifest: {args.out} versi {manifest['versi']}")
    if args.simulasi_dari:
        simulasi(manifest, args.simulasi_dari)


if __name__ == "__main__":
    main()
