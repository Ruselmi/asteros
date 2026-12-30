#!/usr/bin/env python3
"""Uji paritas endpoint backend Rust vs Node AsterOS.
Jalankan kedua server dulu (data salinan terpisah), lalu:
  python3 parity-test.py http://127.0.0.1:18792 http://127.0.0.1:18790
Argumen: base Node, base Rust. Endpoint eksternal/berat ditandai SKIP-EXT
(bisa dinyalakan dengan --ext). Endpoint unkernel diuji terpisah --vm
(boot VM, lama) karena keduanya berbagi jalur sidecar/Node yang sama.
"""
import json, sys, urllib.request, urllib.error

NODE, RUST = sys.argv[1], sys.argv[2]
EXT = "--ext" in sys.argv
VM = "--vm" in sys.argv
VOLATILE = {"waktu", "pid", "rssMB", "heapMB", "loadavg", "uptimeDetik",
            "ramBebasMB", "bebasMiB", "terpakaiMiB", "persenBebas", "id",
            "bootMs", "durationMs", "backendEngine", "heapUsed", "diunduh",
            "ditambah", "terakhirDicoba", "keputusanTerakhir", "alasanRekomendasi",
            "rekomendasiMiB", "host", "guest", "vmHidup", "vmLinuxHidup"}

def call(base, method, path, body=None, raw=None):
    data = raw if raw is not None else (
        json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(base + path, data=data, method=method,
        headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, r.headers.get_content_type(), r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers.get_content_type(), e.read()

def norm(v):
    if isinstance(v, dict):
        return {k: norm(x) for k, x in sorted(v.items()) if k not in VOLATILE}
    if isinstance(v, list):
        return [norm(x) for x in v]
    return v

def keys(v, prefix=""):
    if isinstance(v, dict):
        out = set()
        for k, x in v.items():
            out.add(prefix + k)
            out |= keys(x, prefix + k + ".")
        return out
    if isinstance(v, list) and v:
        return keys(v[0], prefix)
    return set()

CASES = [
    ("GET", "/", None, "html"),
    ("GET", "/api/status", None, "keys"),
    ("GET", "/api/containers", None, "eq"),
    ("GET", "/api/storage", None, "eq"),
    ("GET", "/api/game/library", None, "keys"),
    ("GET", "/api/game/perf", None, "keys"),
    ("GET", "/api/ram/adaptive", None, "keys"),
    ("GET", "/api/webapps", None, "eq"),
    ("GET", "/api/browser/status", None, "keys"),
    ("GET", "/api/android", None, "keys"),
    ("GET", "/api/android/tinydroid/status", None, "keys"),
    ("GET", "/api/flatpak/queue", None, "eq"),
    ("GET", "/api/flatpak/status", None, "keys"),
    ("GET", "/api/notifications", None, "keys"),
    ("GET", "/api/files?path=", None, "keys"),
    ("GET", "/api/files?path=Dokumen", None, "keys"),
    ("GET", "/api/files/info?path=Dokumen", None, "keys"),
    ("GET", "/api/files/read?path=Dokumen/catatan.txt", None, "keys"),
    ("GET", "/api/files?path=../etc", None, "code"),
    ("GET", "/api/state/settings", None, "eq"),
    ("GET", "/api/state/tidakada", None, "code"),
    ("GET", "/api/tidakada", None, "code"),
    ("POST", "/api/files/write", {"path": "Dokumen/uji-paritas.txt", "content": "halo rust"}, "eq"),
    ("GET", "/api/files/read?path=Dokumen/uji-paritas.txt", None, "eq"),
    ("POST", "/api/files/mkdir", {"path": "Dokumen/folder-uji"}, "eq"),
    ("POST", "/api/files/copy", {"from": "Dokumen/uji-paritas.txt", "toDir": "Dokumen/folder-uji"}, "eq"),
    ("POST", "/api/files/rename", {"path": "Dokumen/folder-uji/uji-paritas.txt", "name": "ganti.txt"}, "eq"),
    ("POST", "/api/files/move", {"from": "Dokumen/folder-uji/ganti.txt", "toDir": "Dokumen"}, "eq"),
    ("GET", "/api/files/download?path=Dokumen/ganti.txt", None, "bytes"),
    ("DELETE", "/api/files?path=Dokumen/ganti.txt", None, "eq"),
    ("DELETE", "/api/files?path=Dokumen/folder-uji", None, "eq"),
    ("POST", "/api/state/calc", {"uji": 123}, "eq"),
    ("GET", "/api/state/calc", None, "eq"),
    ("POST", "/api/notifications", {"judul": "Uji paritas", "isi": "x", "app": "system"}, "keys"),
    ("POST", "/api/notifications/read", {}, "keys"),
    ("DELETE", "/api/notifications", None, "eq"),
    ("POST", "/api/game/optimize", {"on": True, "target": "web", "nama": "2048"}, "keys"),
    ("POST", "/api/game/optimize", {"on": False}, "keys"),
    ("POST", "/api/android/tinydroid/stop", {}, "keys"),
    ("DELETE", "/api/android/queue?name=tidakada.apk", None, "keys"),
    ("DELETE", "/api/flatpak/queue?id=org.tidak.Ada", None, "eq"),
    ("DELETE", "/api/webapps?id=tidakada", None, "code"),
    ("GET", "/api/proxy?url=http://127.0.0.1:8787/", None, "code"),
    ("GET", "/api/browser/servo?url=http://localhost/", None, "code"),
]
EXT_CASES = [
    ("GET", "/api/android/fdroid/info?packageId=org.schabi.newpipe", None, "keys"),
    ("GET", "/api/flatpak/search?q=gimp", None, "keys"),
    ("GET", "/api/flatpak/info?id=org.gimp.GIMP", None, "keys"),
    ("GET", "/api/proxy?url=https://example.com/", None, "bytes-contains"),
    ("POST", "/api/webapps", {"url": "https://example.com/"}, "keys"),
]
VM_CASES = [
    ("POST", "/api/exec", {"container": "alpine", "command": "echo halo-unkernel; uname -m"}, "keys"),
    ("GET", "/api/packages/installed", None, "keys"),
    ("GET", "/api/monitor", None, "keys"),
    ("GET", "/api/ram/adaptive", None, "keys"),
]

fails = []
def run(cases, label):
    for method, path, body, mode in cases:
        n = call(NODE, method, path, body)
        r = call(RUST, method, path, body)
        ok, why = True, ""
        if n[0] != r[0]:
            ok, why = False, f"kode node={n[0]} rust={r[0]}"
        elif mode == "code":
            pass
        elif mode == "html":
            ok = n[2] == r[2]; why = "html beda" if not ok else ""
        elif mode == "bytes":
            ok = n[2] == r[2]; why = f"bytes node={n[2][:60]} rust={r[2][:60]}"
        elif mode == "bytes-contains":
            ok = b"Example" in n[2] and b"Example" in r[2]
            why = "konten example tidak ada"
        else:
            try:
                nj, rj = json.loads(n[2]), json.loads(r[2])
            except Exception as e:
                ok, why = False, f"bukan JSON: {e} node={n[2][:120]} rust={r[2][:120]}"
            else:
                if mode == "eq" and norm(nj) != norm(rj):
                    ok, why = False, f"isi beda\n  node={json.dumps(norm(nj))[:300]}\n  rust={json.dumps(norm(rj))[:300]}"
                elif mode == "keys" and keys(nj) != keys(rj):
                    ok = False
                    why = f"keys hilang di rust={sorted(keys(nj)-keys(rj))} ekstra={sorted(keys(rj)-keys(nj))}"
        print(("OK  " if ok else "FAIL"), label, method, path, why)
        if not ok:
            fails.append((method, path, why))

run(CASES, "inti")
if EXT: run(EXT_CASES, "ext")
if VM: run(VM_CASES, "vm")
print(f"\n{len(fails)} gagal")
sys.exit(1 if fails else 0)
