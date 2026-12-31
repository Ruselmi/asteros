# AsterOS v0.1.4 — draf catatan rilis

> Draf dari agen packaging; koordinator melengkapi bagian
> shell/backend dan angka delta asli dari log CI sebelum rilis dibuat.

## Unduh — SATU installer all-in-one per format

Satu installer berisi semua: shell + backend Rust tertanam + payload
terkompresi `asteros-payload.zip` (±305 MB: Linux minimal, Tinydroid
0.11.1 Apache-2.0, alpine-android ramping Droiduin 0.4.8 Apache-2.0
API 35, office ArtCraft) yang diekstrak saat install/first-run.

| Format | File |
|---|---|
| Windows | **`AsterOS-Setup.exe`** — pasang per-pengguna tanpa admin, payload diekstrak saat install |
| Android | **`AsterOS.apk`** — backend arm64 + payload diekstrak first-run (debug-signed, untuk uji) |
| Linux Debian/Ubuntu | **`asteros_0.1.4_amd64.deb`** |
| Linux universal | **`AsterOS-x86_64.AppImage`** |

## Update delta dari v0.1.3

Payload tidak berubah dari aset `payload-v0.1.2` (linux-minimal,
Tinydroid 0.11.1, alpine-android, ArtCraft — total 304.892.801 byte,
sha256 sama persis), jadi update tidak mengunduh payload lagi.
Release v0.1.4 menyediakan komponen delta + `update-manifest.json`
(format `{versi, komponen:[{nama, versi, url, ukuran, sha256,
tujuan}]}`; sha256/ukuran dihitung CI dari berkas hasil build):

- `asteros-shell.zip` — shell + sidecar JS, diekstrak ke `runtime/`
- `asteros-backend-windows-x86_64.exe`
- `asteros-backend-linux-x86_64`
- `asteros-backend-android-arm64`
- komponen payload menunjuk URL aset `payload-v0.1.2` yang sama

Byte unduhan delta per platform = shell + backend platform itu saja;
angka pastinya dicetak simulasi delta di log CI job `delta`
(manifest lama vs baru, hanya komponen yang sha256-nya berubah).

## Bukti CI yang ditambah di v0.1.4

- Smoke Windows: port sidecar Node 18787 diduduki sebelum AsterOS
  start (simulasi sisa proses lama), terminal Alpine `exec ls` wajib
  tetap menjawab.
- Smoke Windows: Tinydroid wajib terdeteksi dari payload terbundel
  tanpa unduh (`GET /api/android/tinydroid/status`,
  `terdeteksi=true`, tidak ada job `mengunduh`).
- Job `delta`: `update-manifest.json` diverifikasi terhadap berkas
  asli (shell/backend) dan sha payload `payload-v0.1.2`, lalu simulasi
  byte delta 0.1.3 → 0.1.4 dicetak di log.

<!-- TODO koordinator: perbaikan shell/backend v0.1.4 dari agen lain,
     hasil smoke CI asli, dan angka delta terukur dari log CI. -->

## Batas jujur

- Aurora Store login anonymous di alpine-android gagal SSL
  (CapCut belum tercapai), game 3D crash tanpa OpenGL ES (renderer
  CPU), browser di dalam Android butuh komponen WebView Droiduin
  terpisah.
- Di APK terminal Linux belum punya runtime Node Android resmi, jadi
  menampilkan error jujur.
- Paket Chromium/Servo/dev tetap unduhan opsional terpisah.
- APK debug-signed untuk uji, bukan rilis Play Store.
