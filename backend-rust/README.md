# AsterOS backend Rust

Backend tuan rumah AsterOS dalam Rust: satu binary kecil, RAM idle jauh di
bawah Node, API kompatibel dengan backend Node (`../backend/server.mjs`)
yang **tetap dipertahankan sebagai fallback** dan sebagai sidecar khusus
unkernel.

## Arsitektur

- **Native Rust**: shell, status, container, storage, berkas (`data/`,
  traversal/symlink keluar ditolak), state, notifikasi, antrean APK +
  parse APK, Tinydroid (spawn/status/run), F-Droid/microG (unduh via
  `curl`), Flatpak/Flathub, browser Servo + Chromium (spawn render),
  proxy, Game Mode, web app/PWA, pencarian berkas/APK.
- **Sidecar Node lazy**: endpoint yang butuh unkernel (library JS) —
  `/api/exec`, `/api/terminal/*`, `/api/packages/*`, `/api/monitor`,
  `/api/vm/restart`, `/api/system/zram`, POST `/api/ram/adaptive` —
  diteruskan ke `backend/server.mjs` di port internal
  (`ASTER_NODE_PORT`, awal 18787) yang **baru dinyalakan saat endpoint
  itu pertama dipakai**. Selama hanya UI/berkas/browser, Node tidak jalan
  sama sekali.
- Bind dikunci `127.0.0.1` (awal port 8787, ubah lewat `PORT`).
- Dependensi crate ramping: `serde_json` + `libc` saja; HTTP server dari
  std, fetch eksternal lewat `curl` sistem (TLS + proxy env ditangani
  curl; di Windows 10+ `curl.exe` bawaan).

## Build

Linux:

```sh
cd asteros/backend-rust
cargo build --release
./target/release/asteros-backend
# buka http://127.0.0.1:8787/
```

Windows (PowerShell, butuh Rust dari rustup.rs + Node.js untuk sidecar
terminal Linux):

```powershell
cd asteros\backend-rust
cargo build --release
.\target\release\asteros-backend.exe
```

Binary mencari root AsterOS dari `ASTER_ROOT`, atau naik dari lokasi
binary/cwd sampai ketemu `shell/index.html`. Taruh binary di mana pun
asal `ASTER_ROOT` menunjuk folder `asteros/`.

## Env

| Env | Awal | Arti |
|---|---|---|
| `PORT` | 8787 | port backend Rust |
| `ASTER_NODE_PORT` | 18787 | port internal sidecar Node |
| `ASTER_ROOT` | (deteksi) | folder `asteros/` |
| `ASTER_DATA` | `<root>/data` | folder data persisten |
| `ASTER_NODE` | `node` | biner Node untuk sidecar |
| `ASTER_TINYDROID` | (deteksi) | biner Tinydroid |
| `ASTER_SERVO` / `ASTER_CHROMIUM` | (deteksi) | biner render browser |
| `ASTER_TINYDROID_PORT` | 18080 | port layar Tinydroid |

## Fallback Node

Backend Node lama tetap utuh dan bisa jalan sendiri seperti sebelumnya:

```sh
node backend/server.mjs   # http://127.0.0.1:8787/
```

## Uji paritas

```sh
# terminal 1: Node di 18792 dengan data salinan
PORT=18792 ASTER_DATA=/tmp/data-node node backend/server.mjs
# terminal 2: Rust di 18790 dengan data salinan lain
PORT=18790 ASTER_NODE_PORT=18791 ASTER_DATA=/tmp/data-rust \
  backend-rust/target/release/asteros-backend
python3 backend-rust/parity-test.py http://127.0.0.1:18792 http://127.0.0.1:18790 --ext
```

`--vm` menambah endpoint unkernel (boot VM, lama).

## Catatan jujur

- RAM host dibaca dari `/proc/meminfo` (Linux). Di Windows angka RAM
  host di `/api/game/perf` dan `/api/ram/adaptive` native bernilai 0
  sampai ada pembaca Windows; angka guest tetap asli lewat sidecar.
- Render Chromium Rust memakai `--screenshot` headless (bukan CDP):
  hasil PNG sama, klik/ketik/audio tetap belum diteruskan (sama seperti
  Node).
- ID web app memakai hash FNV (Node: SHA-256); ID hanya kunci internal
  `data/webapps.json`, web app lama tetap terbaca.
