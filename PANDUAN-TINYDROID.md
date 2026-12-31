# Panduan Tinydroid di AsterOS — bukti APK pertama jalan (laptop Rayhan)

Tinydroid = lapisan kompatibilitas Android 11 (API 30), bukan emulator:
satu proses, ±6–50 MB RAM, tanpa virtualisasi BIOS. Bundel AsterOS memakai Tinydroid 0.11.1 berlisensi Apache 2.0
(0.11.4+ PolyForm Noncommercial, tidak dibundel; tidak ada 0.11.2/0.11.3).
Satu device per komputer adalah cek anti-abuse bawaan — jangan diakali.

Di VM RHM Bot, Tinydroid **menolak start** karena `/dev/full` container
bukan milik host. Itu sebabnya bukti APK jalan harus dari laptopmu
(Windows, RTX 3050) — di sana tidak ada container, cek itu lolos normal.

## Jalur 1 — bukti tercepat (tanpa AsterOS, ±5 menit)

1. Unduh ZIP Windows v0.11.1 dari https://github.com/zhinea/tinydroid/releases/tag/v0.11.1
   (Windows 10 1803+ 64-bit). Program tidak ditandatangani; Windows/
   Defender mungkin memperingatkan — itu dikenal, cek hash di halaman rilis.
2. Ekstrak, jalankan `tinydroid-v<versi>.exe`.
3. Seret APK ke jendelanya. APK pertama yang disarankan: NewPipe
   (`org.schabi.newpipe`, sudah ada di antrean AsterOS) atau Markor dari
   F-Droid — keduanya open-source dan termasuk yang teruji jalan.
4. Aplikasi terbuka = bukti pertama. Catat: nama APK, versi Tinydroid,
   screenshot, dan RAM di Task Manager.

## Jalur 2 — lewat AsterOS (jembatan yang sudah dibangun)

Backend AsterOS sekarang memanggil Tinydroid sungguhan sebagai proses anak:

```
tinydroid --serve 18080 --net --adb 5555 --sim id --locale id-ID \
          --share <folder data AsterOS> --app <APK dari antrean>
```

Endpoint: `GET /api/android/tinydroid/status`,
`POST /api/android/tinydroid/install` (unduh paket bundel
asteros-tinydroid-v0.1.2.tar.gz, progress di `GET /api/downloads`),
`POST /api/android/tinydroid/start|stop`, `POST /api/android/run {nama}`.
Di shell: jendela **Android · Tinydroid** menampilkan status asli
(terdeteksi/versi/berjalan/alasan penolakan) dan tombol
**Pasang & jalankan** per APK; layar Android dibuka di
`http://127.0.0.1:18080/`.

Di laptop Windows:

1. Pasang Node.js LTS, salin folder `asteros/` ke laptop.
2. Ekstrak Tinydroid Windows, lalu beri tahu backend path binernya
   (PowerShell):

   ```powershell
   $env:ASTER_TINYDROID = "C:\tinydroid\tinydroid-v0.11.1.exe"
   cd asteros
   node backend\server.mjs
   ```

   Alternatif tanpa env: taruh biner di `asteros\tinydroid\tinydroid.exe`.
3. Buka `http://127.0.0.1:8787/`, buka jendela Android — status harus
   "Terdeteksi". Unduh APK dari jendela F-Droid (atau seret APK), lalu
   klik **Pasang & jalankan**. Layar Android muncul lewat tombol
   **Buka layar Android** (port 18080).

Catatan jujur: mode `--serve` di Windows belum kami uji (yang teruji di
VM: deteksi + penolakan jujur). Bila exe Windows tidak menerima
`--serve`, pakai Jalur 1 untuk bukti, dan laporkan pesan errornya —
jembatannya tinggal disesuaikan.

## Jaringan loopback (aster-net)

- `--net`: aplikasi Android memakai jaringan komputer host.
- Dari dalam APK, komputer host terjangkau sebagai **`10.0.2.2`**
  (sama seperti emulator resmi). Jadi APK bisa memanggil backend
  AsterOS di `http://10.0.2.2:8787/api/status`.
- `adb connect localhost:5555` lalu `adb install app.apk` / `adb logcat`
  juga jalan (flag `--adb 5555` sudah dipasang backend).
- Folder `data/` AsterOS dibagikan ke aplikasi sebagai
  `/sdcard/Computer` (flag `--share`), jadi berkas shell ↔ APK nyambung.
- Batas jujur: container Alpine/OpenWrt/Tiny Core hidup di dalam
  unkernel (WASM) di browser/backend, bukan proses host — APK **tidak**
  bisa langsung menembak IP container. Jalur resminya lewat backend
  (`10.0.2.2:8787` → `/api/exec`, `/api/files`), bukan socket langsung.

## Batasan Tinydroid yang perlu diketahui

- API 30 saja: APK yang menuntut API > 30 atau Play Integrity tidak jalan.
- Tidak ada Google Play/Play Services bawaan; microG belum terpasang
  (harus dipasang sebagai APK, dan Play Integrity tetap tidak lolos).
- Kamera, Bluetooth, library 32-bit: belum ada. WebView butuh
  Chrome/Chromium di komputer. Game 3D berat butuh GPU (`--gl gpu`).
- `--no-stats` tidak ada di 0.11.1 (biner menolaknya; flag itu baru di versi
  lebih baru), jadi backend tidak memasangnya.

## Checklist hasil bukti pertama (kirim ke RHM Bot)
- [ ] Jalur yang dipakai (1 langsung / 2 lewat AsterOS) + versi Tinydroid
- [ ] Nama + versi APK yang jalan, screenshot layarnya
- [ ] RAM Tinydroid di Task Manager saat APK terbuka
- [ ] Bila gagal: pesan error persisnya (jangan diakali cek anti-abuse)
- [ ] Uji jaringan: dari APK/browser di dalam Tinydroid buka
      http://10.0.2.2:8787/api/status — harus menjawab JSON AsterOS
