# Installer AsterOS super ringan

Stub installer cuma **437 KB** (Rust, satu binary). Paket dipilih saat
install, diunduh dari GitHub Releases, diverifikasi SHA-256, dan unduhan
terputus bisa dilanjutkan (resume). Tanpa paket opsional, AsterOS inti
hanya ±693 KB unduhan.

## Cara pakai

UI web lokal (centang paket):

```sh
./asteros-installer --ui          # buka http://127.0.0.1:8790/
```

CLI:

```sh
./asteros-installer --list
./asteros-installer --install inti,linux-minimal,dev --dir AsterOS --run
```

Setelah terpasang, jalankan `AsterOS/jalankan-asteros.sh` (Linux) atau
`jalankan-asteros.bat` (Windows), lalu buka http://127.0.0.1:8787/.
Di Linux juga dibuat `AsterOS.desktop` sebagai shortcut.
Syarat host: `curl` dan `tar` (bawaan Windows 10+ dan semua Linux).

## Paket (ukuran asli terukur, v0.1.0)

| Paket | Ukuran unduh | Isi |
|---|---:|---|
| inti (wajib) | 692,6 KB | shell + backend Rust + sidecar Node |
| linux-minimal | 40,3 MB | unkernel + Alpine/Buildroot + container |
| dev | 37,3 MB | Node.js, npm, Python, git, curl, nano (cache apk) |
| tinydroid | 58,2 MB (v0.1.2) | runtime APK Android API 30 — Tinydroid 0.11.1 Apache 2.0, biner Windows + Linux x86_64 |
| browser-chromium | 120,0 MB | chrome-headless-shell |
| browser-servo | 49,9 MB | mesin Servo |
| media | 253 B | resep ffmpeg/ImageMagick/sqlite/jq/ripgrep/htop |

Catatan jujur:

- Paket **dev** berisi cache `.apk` paket utamanya; dependensi lain diambil
  `apk` dari mirror Alpine saat guest boot pertama.
- Paket **media** hanya resep: guest mengunduh dari mirror Alpine saat
  pertama dipakai, jadi unduhan installer tetap kecil.
- **Tinydroid** yang dibundel adalah 0.11.1 berlisensi Apache 2.0
  (`LICENSE.txt` + `NOTICE.txt` wajib ada di dalam paket, dan memang
  disertakan). Tinydroid 0.11.4+ berlisensi PolyForm Noncommercial,
  jadi tidak dibundel; asal-usul, hash, dan perbaikan yang hilang ada
  di `tinydroid-bundle/README.md`.
- Manifest `packages.manifest.json` tertanam di stub; `--manifest FILE`
  dan `--base-url URL` bisa menimpanya (mirror/uji lokal).

## Membangun paket & rilis GitHub

```sh
cd backend-rust && cargo build --release && cd ..
sh installer/scripts/build-packages.sh v0.1.0   # dist/*.tar.gz + manifest
cd installer && cargo build --release           # stub dengan manifest baru
```

URL manifest menunjuk `github.com/Ruselmi/asteros/releases/download/<versi>/`
— placeholder sampai repo dibuat. Workflow
`.github/workflows/release-packages.yml` membangun backend, paket, dan stub
lalu mengunggahnya ke Releases setiap tag `v*` di-push. Repo belum dibuat
dan belum ada yang di-push; itu keputusan Rayhan.

## Terverifikasi lokal (server file meniru GitHub Releases)

- Pasang inti+media via CLI dan inti via UI web: checksum cocok, terekstrak,
  backend + shortcut ada.
- Resume: berkas dev parsial 10 MB dilanjutkan sampai utuh, checksum cocok.
- Checksum rusak (manifest SHA-256 nol): ditolak, berkas dibuang, exit 1.
- Belum terverifikasi: unduhan dari GitHub Releases asli (repo belum ada),
  stub Windows (build di Windows/CI), menjalankan backend hasil install
  end-to-end di laptop Rayhan.
