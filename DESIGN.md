# AsterOS — Desain Visi WebOS

Keputusan Rayhan, 2026-12-30: unkernel + Alpine untuk Linux, Tinydroid untuk
Android, desktop di Windows dan Android, GUI + mapping keyboard, tampilan
desktop ala DeX, UI web-based, core Alpine di-subset agar aplikasi jalan di
browser. Visi: WebOS.

## Prinsip

Satu shell web yang sama jalan di tiga tempat: browser, aplikasi Windows
(Tauri), aplikasi Android (WebView/Tauri mobile). Di bawah shell ada dua
subsistem tamu, bukan tuan rumah:

- **Linux**: unkernel (kernel Linux dikompilasi ke WASM) + rootfs Alpine
  aarch64 yang di-subset (busybox, apk, musl, library GUI seperlunya).
- **Android**: Tinydroid (compatibility layer APK, basis API 30, fork kita
  menuju API 37) sebagai service.
- **Web/WASM**: aplikasi web asli (RushTune) sebagai warga kelas satu.

Microkernel AsterOS (Rust→WASM) adalah tuan rumah: scheduler proses WASM,
IPC, capability, compositor jendela, filesystem bersama, input. Linux dan
Android adalah service di atasnya, bukan kernel OS ini.

## Lapisan

1. **Shell WebOS** (HTML/CSS/JS): desktop ala DeX — taskbar, launcher,
   jendela bebas resize/snap, system tray, notifikasi, file manager.
   Mode HP: fullscreen satu aplikasi + gesture. Mode desktop: jendela.
2. **Microkernel WASM** (Rust): proses = modul WASM di Web Worker,
   isolasi memori dari browser, IPC message passing, capability token
   untuk filesystem/jaringan/audio/input.
3. **Service**: filesystem (OPFS/IndexedDB, persisten), network
   (WebSocket/fetch + proxy Wisp untuk TCP mentah), audio (WebAudio),
   compositor (Canvas/WebGPU), input (keyboard/mouse/sentuh/gamepad).
4. **Subsistem Linux**: unkernel + Alpine subset. Terminal lengkap,
   `apk add` aplikasi aarch64, GUI Wayland diteruskan ke compositor shell
   sebagai jendela. Subset Alpine = buang paket tak perlu, sisakan core
   + library GUI (wayland, mesa llvmpipe/virgl, font) agar unduhan kecil.
5. **Subsistem Android**: Tinydroid versi apa adanya (API 30) —
   keputusan Rayhan 2026-12-30, upgrade API 31/33/37 diparkir; fork
   lokal tetap disimpan untuk nanti. Drag APK masuk, ikon muncul di
   launcher, jalan sebagai jendela. Mapping keyboard/mouse/sentuh ke
   input Android (WASD, klik = sentuh, scroll, gamepad) ala emulator
   gaming — profil mapping per aplikasi. Versi browser Tinydroid:
   WASM tanpa JIT, tanpa jaringan, tanpa WebView, tiap aplikasi satu
   instance; versi Windows/Linux native lebih lengkap.
6. **Aplikasi web**: RushTune dan aplikasi WASM buatan sendiri.

## Target platform

- **Browser**: buka URL, langsung desktop. Butuh browser modern
  (JSPI, SharedArrayBuffer → header COOP/COEP).
- **Windows**: Tauri membungkus shell yang sama; unkernel/Tinydroid jalan
  di WebView2 atau sebagai proses native pendamping untuk performa.
- **Android**: aplikasi pembungkus; shell DeX-like di layar HP/tablet/TV,
  subsistem Linux jalan, APK tamu jalan di dalam (bukan menggantikan
  aplikasi native HP).

## GUI dan input

- Aplikasi Linux GUI: Wayland compositor di dalam unkernel meneruskan
  surface ke shell; tiap aplikasi satu jendela WebOS.
- Aplikasi Android: framebuffer Tinydroid ke jendela shell; resize =
  ubah resolusi virtual.
- Mapping keyboard: profil per aplikasi (tombol → sentuh/joystick),
  overlay tombol sentuh di layar, dukungan gamepad.
- Clipboard, drag-drop file, dan folder bersama antara shell, Linux,
  dan Android lewat filesystem service yang sama.

## Tiga mode UI dan PiP

Keputusan Rayhan, 2026-12-30: UI punya tiga mode, dan aplikasi apa pun
bisa jalan di PiP, tetap hidup walau jendelanya ditutup, dan dibuka lagi
instan.

1. **Mode HP**: fullscreen satu aplikasi, gesture, bottom nav.
2. **Mode Desktop (DeX)**: jendela bebas, taskbar, snap, tray.
3. **Mode PiP**: aplikasi apa pun — Linux GUI, APK Android, web/WASM,
   dokumen — menyusut jadi jendela melayang kecil di atas aplikasi lain,
   bisa digeser, di-resize, dan di-pin. Contoh: video/dokumen tetap
   terlihat sambil kerja di aplikasi lain.

Menutup jendela tidak mematikan aplikasi: proses pindah ke background
service (tetap jalan: unduhan, musik, server, chat), ikonnya tinggal di
tray/taskbar dengan indikator hidup. Buka lagi = instan, karena prosesnya
tidak pernah mati. Aplikasi yang lama tidak dipakai di-snapshot
(state dibekukan ke disk) lalu prosesnya dilepas; dibuka lagi dari
snapshot, terasa instan tanpa boot ulang aplikasi.

## Virtual RAM (zram) dan boot super ringan

- **zram aktif di subsistem Linux**: halaman memori Alpine yang jarang
  dipakai dikompresi di RAM (target rasio 2–3x), sehingga banyak
  aplikasi background muat di RAM kecil HP/browser. Di level shell,
  aplikasi WASM yang idle dibekukan dan memorinya dikompresi serupa.
- **Linux satu file**: unkernel + rootfs Alpine subset dikemas satu
  berkas image kecil (target puluhan MB), dimuat streaming — shell dan
  terminal tampil duluan, paket GUI menyusul saat dibutuhkan (lazy).
- **Boot cepat**: tidak ada init system berat; microkernel menyalakan
  service seperlunya, Alpine boot ke shell langsung, snapshot desktop
  terakhir dipulihkan agar terasa resume, bukan boot.

## Tahapan

1. Shell desktop + terminal unkernel/Alpine menyala di browser.
2. Filesystem persisten + file manager + `apk add` bekerja.
3. GUI Linux satu aplikasi (mis. terminal GUI / editor) sebagai jendela.
4. Tinydroid satu APK (RushTune) sebagai jendela + mapping dasar.
5. Bungkus Tauri Windows, lalu Android.
6. Mode DeX penuh: multi-jendela, snap, taskbar, tray, notifikasi gabungan.

## Batasan jujur

- Performa program Linux/Android di browser = emulasi/JIT, bukan native;
  game 3D berat tidak realistis, aplikasi produktivitas dan game ringan ya.
- Jaringan TCP mentah di browser butuh proxy (Wisp); di aplikasi
  Windows/Android bisa langsung.
- Tinydroid basis API 30; APK target baru jalan sebatas shim fork kita.
  Lisensi PolyForm Noncommercial — nonkomersial kecuali lisensi berbayar.
- unkernel kernel GPL: distribusi wajib menyertakan source kernel.
- Belum ada kode AsterOS; klaim Tinydroid dari proyek upstream, belum
  diaudit sendiri.

## Bukti jalan pertama (2026-12-30)

Alpine ringkas benar-benar dijalankan di VM Rumi lewat unkernel
0.3.0-261211-8c60aa6 (npm, Node 24): image Alpine 4,0 MB, kernel WASM
13 MB, boot 400–598 ms, Alpine 3.24.4, kernel Linux 7.3.8+ aarch64,
18 paket terpasang, RAM guest terpakai 7 MB. Dengan memoryMiB 256 dan
1 CPU boot 400 ms. `/dev/zram0` ada (algoritma lz4) dan berhasil
diaktifkan: swap zram 128 MB aktif di `/proc/swaps`. Skrip uji di
`~/workspace/asteros/unkernel-test/run-alpine.mjs` dan `run-zram.mjs`.
Belum diuji: GUI, jaringan apk add, browser, snapshot.

## Google Play di AsterOS (2026-12-30)
Play Store/Play Services resmi tidak bisa dibawa (sertifikasi Google + Play Integrity).
Jalur: Aurora Store (katalog Play tanpa akun), F-Droid, sideload APK drag-drop,
microG sebagai pengganti Play Services (push/lokasi/login banyak app; Integrity/bank tidak lolos).
Di host Android, AsterOS bisa meneruskan install ke Play Store HP asli.
Mode kompatibilitas opsional: backend emulator resmi (kelas DroidBox) untuk Play asli, berat, bukan default.
Keputusan Rayhan 2026-12-30: Aurora Store, microG, dan F-Droid adalah aplikasi bawaan AsterOS (preinstall di image, ikon di launcher sejak boot pertama, microG aktif default).

## Buildroot + Alpine (2026-12-30)
Usulan: Buildroot kosongan = host/container runtime super ringan (busybox+musl+aster-pkg/opkg, zram, init).
Alpine subset = userland fungsi penuh (apk, GUI, aplikasi umum) sebagai rootfs/container di atasnya.
Docker engine penuh tidak dibawa (daemon+containerd+runc berat, butuh cgroups/iptables);
format image OCI/rootfs tarball dipakai lewat aster-pkg. Di host Windows/Android native,
Docker/Podman host bisa jadi backend opsional.

## Browser bawaan (2026-12-30)
Keputusan Rayhan: browser bawaan AsterOS = Servo (mesin Rust, ditanam sebagai webview minimal).
Jendela Browser shell memakai webview host (iframe/WebView2/WebView sistem) agar tidak ada
browser-di-dalam-browser yang lambat; Servo jadi mesin mandiri di container Alpine untuk
halaman yang menolak iframe. Firefox/Chromium hanya bila user install sendiri.
Office bawaan: ArtCraft (WordCraft/GridCraft/DeckCraft/PdfCraft, versi WASM), LibreOffice cadangan.

## Konsolidasi Tinydroid + Linux (2026-12-30 malam)
Keputusan Rayhan: Android 17 ultra-light/crosvm (minidex-gpl) diparkir;
AsterOS memakai Android lama apa adanya lewat Tinydroid API 30 + Linux
(Buildroot host kosongan, Alpine utama, OpenWrt/Tiny Core pendamping,
satu kernel unkernel). Jembatan Tinydroid di backend: status/start/stop/
run APK sebagai proses anak (`--serve --net --adb --sim id --locale
id-ID --share data/`), UI Pasang & jalankan + status jujur. Di VM
Tinydroid menolak start karena cek anti-abuse `/dev/full` container —
tidak diakali; bukti APK pertama di laptop Rayhan (PANDUAN-TINYDROID.md).
Jaringan APK<->Linux: APK menjangkau host sebagai 10.0.2.2, backend
AsterOS di http://10.0.2.2:8787 meneruskan ke /api/exec + /api/files;
container Alpine di unkernel tidak ditembak socket langsung dari APK.
Tema shell tetap ala Android 17, subsystem Android-nya API 30.

## Integrasi semua fitur (2026-12-30 malam)
- **Terminal PTY asli**: sesi /bin/sh persisten per container lewat
  vm.spawn() unkernel; cd/variabel bertahan (terbukti). Endpoint
  /api/terminal/session|send|close, fallback /api/exec.
- **Filesystem bersama ter-mount**: data/ host di-mount 9p ke
  /mnt/aster di tiap container Linux (baca+tulis terbukti dari Alpine),
  dan ke Tinydroid sebagai /sdcard/Computer (--share).
- **Cache apk persisten**: /var/cache/apk Alpine = data/.apk-cache di
  host; pasang-ulang paket setelah VM restart memakai cache.
- **Browser Servo asli**: servoshell resmi x86_64 di asteros/servo/
  dijalankan backend headless, render halaman jadi PNG di shell
  (mode Servo; klik/ketik belum diteruskan). Mode Proxy tetap untuk
  interaksi. Dependensi host: GStreamer (apt di VM; hilang saat VM
  restart, pasang lagi libgstreamer*). Servo di dalam unkernel/Alpine
  mentok: binary glibc vs musl aarch64.
- **Aurora**: APK Aurora Store 4.8.4 asli terunduh dari F-Droid ke
  antrean; katalog Play diurus Aurora sendiri di dalam Tinydroid.
- **microG**: GmsCore+GsfProxy+FakeStore asli dari repo resmi
  microg.org terunduh ke antrean; fungsi penuh butuh signature
  spoofing di Tinydroid, Play Integrity tetap tidak lolos.
- **Flatpak**: biner asli terpasang, aplikasi belum bisa jalan
  (bubblewrap/userns ditolak unkernel, terbukti di /api/flatpak/status);
  katalog Flathub asli + antrean persisten, tanpa pura-pura jalan.
