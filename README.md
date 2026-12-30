# AsterOS

WebOS ringan: shell web satu file + backend Rust (RAM idle ±3 MB) + Linux
minimal (unkernel/Alpine, boot <1 detik) + Android via Tinydroid (API 30) +
office ArtCraft (WordCraft/GridCraft/DeckCraft WASM, pengganti LibreOffice).

## Unduh

Release **v0.1.0** berisi installer stub super ringan dan paket terkompresi
(centang yang dibutuhkan saja):

| Paket | Isi |
|---|---|
| `asteros-inti` | Shell + backend Rust + sidecar Node (wajib) |
| `asteros-linux-minimal` | unkernel + Alpine/Buildroot + container |
| `asteros-dev` | Node.js, npm, Python, git, curl, nano (cache apk) |
| `asteros-tinydroid` | Runtime APK Android API 30 (PolyForm Noncommercial) |
| `asteros-artcraft-office` | Word/Grid/DeckCraft WASM (alpha, MIT/Apache) |
| `asteros-browser-chromium` / `-servo` | Mesin browser cadangan |
| `asteros-media` | Resep ffmpeg/ImageMagick/sqlite/jq/ripgrep/htop |

Juga: `asteros-installer.exe` + `asteros-backend.exe` (Windows),
`asteros-host-debug.apk` (Android host WebView, debug-signed),
binary Linux, dan host Tauri bila build-nya lolos.

## Jalan

```sh
cd backend-rust && cargo build --release && ./target/release/asteros-backend
# buka http://127.0.0.1:8787/
```

Lihat `installer/INSTALLER.md`, `PANDUAN-TINYDROID.md`,
`PANDUAN-WEBVIEW-NATIVE.md`, `DESIGN.md`.

## Catatan jujur

- Tinydroid: lisensi PolyForm Noncommercial, API 30 apa adanya.
- ArtCraft: alpha, butuh WebGPU/WebGL2 di browser host.
- APK host: debug-signed untuk uji, bukan rilis Play Store.
- Semua angka Monitor diukur asli; yang tidak ada sumbernya ditampilkan
  "tidak tersedia".
