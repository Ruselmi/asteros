# AsterOS

WebOS ringan: shell web satu file + backend Rust (RAM idle ±3 MB) + Linux
minimal (unkernel/Alpine, boot <1 detik) + Android via Tinydroid (API 30) +
office ArtCraft (WordCraft/GridCraft/DeckCraft WASM, pengganti LibreOffice).

## Unduh — v0.1.4 SATU installer all-in-one per format

Satu installer berisi semua: shell + backend Rust tertanam + payload
terkompresi `asteros-payload.zip` (±305 MB: Linux minimal, Tinydroid
0.11.1 Apache-2.0, alpine-android ramping Droiduin 0.4.8 Apache-2.0
API 35, office ArtCraft) yang diekstrak saat install/first-run.
Tidak perlu unduh paket terpisah lagi.

| Format | File |
|---|---|
| Windows | **`AsterOS-Setup.exe`** — pasang per-pengguna tanpa admin, payload diekstrak saat install |
| Android | **`AsterOS.apk`** — backend arm64 + payload diekstrak first-run (debug-signed, untuk uji) |
| Linux Debian/Ubuntu | **`asteros_0.1.4_amd64.deb`** |
| Linux universal | **`AsterOS-x86_64.AppImage`** |

Perbaikan v0.1.3 (bug terminal di laptop asli): Node.js resmi kini
terbundel di EXE/.deb/AppImage dan backend mengekstrak Linux minimal
dari payload sendiri — terminal Alpine asli jalan tanpa install Node
manual, dibuktikan smoke test CI Windows/Linux (exec ls, PATH tanpa
Node). Di APK terminal Linux belum punya runtime Node Android resmi,
jadi menampilkan error jujur.

v0.1.4 — update delta: payload (Linux minimal, Tinydroid,
alpine-android, ArtCraft, total 304.892.801 byte) tidak berubah dari
aset `payload-v0.1.2`, jadi update dari v0.1.3 cukup mengunduh
komponen kecil yang berubah — `asteros-shell.zip` + backend platform
pengguna — berdasarkan `update-manifest.json` di release v0.1.4
(sha256/ukuran tiap komponen dihitung CI dari berkas asli; simulasi
byte delta dicetak di log CI). Installer all-in-one di atas tetap
berisi semua untuk pasang baru. Smoke CI Windows v0.1.4 juga
menduduki port sidecar Node 18787 sebelum start (simulasi sisa
proses lama) dan terminal exec ls wajib tetap jalan, serta Tinydroid
wajib terdeteksi dari payload terbundel tanpa unduh
(`GET /api/android/tinydroid/status`).

Batas jujur: Aurora Store login anonymous di alpine-android
gagal SSL (CapCut belum tercapai), game 3D crash tanpa OpenGL ES
(renderer CPU), browser di dalam Android butuh komponen WebView
Droiduin terpisah. Paket Chromium/Servo/dev tetap unduhan opsional.

## Jalan

```sh
cd backend-rust && cargo build --release && ./target/release/asteros-backend
# buka http://127.0.0.1:8787/
```

Lihat `installer/INSTALLER.md`, `PANDUAN-TINYDROID.md`,
`PANDUAN-WEBVIEW-NATIVE.md`, `DESIGN.md`.

## Catatan jujur

- Tinydroid: yang dibundel versi 0.11.1 berlisensi Apache 2.0
  (`LICENSE.txt` + `NOTICE.txt` ada di dalam paket), API 30 apa adanya.
  Tinydroid 0.11.4+ berganti lisensi ke PolyForm Noncommercial, jadi
  perbaikan versi itu tidak ikut; daftarnya ada di
  `tinydroid-bundle/README.md`.
- ArtCraft: alpha, butuh WebGPU/WebGL2 di browser host.
- APK host: debug-signed untuk uji, bukan rilis Play Store.
- Semua angka Monitor diukur asli; yang tidak ada sumbernya ditampilkan
  "tidak tersedia".
