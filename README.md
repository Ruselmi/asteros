# AsterOS

WebOS ringan: shell web satu file + backend Rust (RAM idle ±3 MB) + Linux
minimal (unkernel/Alpine, boot <1 detik) + Android via Tinydroid (API 30) +
office ArtCraft (WordCraft/GridCraft/DeckCraft WASM, pengganti LibreOffice).

## Unduh

### Windows — pilih SATU dari dua file ini

| File | Untuk siapa |
|---|---|
| **`AsterOS-Portable.exe`** | Satu file, klik langsung jalan, tanpa pasang. Backend + shell sudah tertanam di dalamnya dan jalan otomatis. Data tersimpan di folder `AsterOS-data` di samping EXE — cocok di USB/folder mana pun. |
| **`AsterOS-Setup.exe`** | Installer biasa (non-portable). Memasang AsterOS ke `%LOCALAPPDATA%\Programs\AsterOS` (tanpa admin), membuat shortcut Start Menu + Desktop, dan ada uninstaller di Pengaturan Windows. Data di `%LOCALAPPDATA%\AsterOS`, tidak dihapus saat uninstall. |

Keduanya aplikasi AsterOS yang sama — bedanya hanya cara pasang. Tidak ada
lagi `asteros-installer.exe` / `asteros-backend.exe` / `asteros-host.exe`
terpisah untuk Windows. Paket opsional (Linux minimal, Tinydroid, office
ArtCraft, Chromium/Servo, dev) tetap diunduh dari GitHub Releases saat
dipilih, jadi EXE awal tetap kecil.

Sejak host 0.1.1 backend dijalankan dengan verifikasi kesehatan
(`/api/health`, identitas `asteros-backend`): bila port 8787 diduduki
aplikasi lain, AsterOS memakai port bebas berikutnya (8788–8796)
secara otomatis; backend yang mati di tengah jalan di-restart
otomatis; catatan kegagalan ada di `backend.log` di folder data
(`AsterOS-data\backend.log` untuk portable,
`%LOCALAPPDATA%\AsterOS\backend.log` untuk versi terpasang). Bila
backend tetap gagal, AsterOS menampilkan halaman error dengan tombol
**Coba lagi** dan lokasi log — bukan halaman kosong.

### Android & Linux

- `asteros-host-debug.apk` — host Android (debug-signed, untuk uji).
  Sejak 0.1.1 APK membawa backend Rust asli (arm64) + shell tertanam:
  backend jalan otomatis di HP, tidak perlu server di laptop. Bila
  suatu build gagal membawa binary backend, APK menampilkan banner
  "backend tidak tersedia" dan fitur backend tidak jalan (workflow
  memberi peringatan). Log backend ada di folder data aplikasi
  (`backend.log`).
- `asteros-backend-linux-x86_64`, `asteros-installer-linux-x86_64` — Linux.

### Paket terkompresi (opsional, centang yang dibutuhkan saja)

| Paket | Isi |
|---|---|
| `asteros-inti` | Shell + backend Rust + sidecar Node (wajib untuk jalur installer stub Linux) |
| `asteros-linux-minimal` | unkernel + Alpine/Buildroot + container |
| `asteros-dev` | Node.js, npm, Python, git, curl, nano (cache apk) |
| `asteros-tinydroid` | Runtime APK Android API 30 (PolyForm Noncommercial) |
| `asteros-artcraft-office` | Word/Grid/DeckCraft WASM (alpha, MIT/Apache) |
| `asteros-browser-chromium` / `-servo` | Mesin browser cadangan |
| `asteros-media` | Resep ffmpeg/ImageMagick/sqlite/jq/ripgrep/htop |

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
