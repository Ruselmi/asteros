# alpine-android — Android (Droiduin) di Alpine x86_64 untuk AsterOS

Paket opsional terpisah: menjalankan APK Android asli di dalam rootfs
Alpine Linux x86_64 headless, frame-nya ditangkap untuk diteruskan ke
jendela AsterOS, input klik/keyboard dikirim balik. Terintegrasi ke
shell+backend Rust AsterOS (panel Droiduin di jendela Android, endpoint
`/api/android/droiduin/*`); belum masuk installer/rilis.

## Kenapa bentuknya begini

- **Droiduin 0.4.8** (Apache-2.0, `LICENSE-DROIDUIN` + `NOTICE-DROIDUIN`)
  melaporkan API 35/Android 15 asli, menerjemahkan DEX ke bytecode Java
  saat install, jalan di OpenJDK. Syaratnya: Linux **x86_64 + glibc ≥ 2.39
  + Wayland**. Guest AsterOS aarch64+musl tanpa display tidak bisa
  menjalankannya langsung — paket ini untuk host x86_64 (laptop/CI/server),
  bukan untuk HP ARM.
- **gcompat saja tidak cukup** (diuji, `evidence/gcompat-saja.txt`):
  Droiduin gagal relokasi (simbol glibc `close_range`, `mallinfo2`,
  `fcntl64`, `__res_init` tidak ada; library fontconfig/freetype/EGL musl
  tidak tersedia) dan JVM gagal memuat `libjimage.so`. Jadi rootfs memakai
  **lapisan glibc asli 2.41** (library Debian trixie di
  `/lib/x86_64-linux-gnu`, loader di `/lib64/ld-linux-x86-64.so.2`),
  berdampingan dengan musl Alpine tanpa bentrok soname. gcompat tetap
  terpasang untuk binary glibc lain, tapi Droiduin/JVM tidak memakainya.
- **OpenJDK**: .deb Droiduin sudah membawa JRE OpenJDK 25.0.5.1 (Temurin)
  di `/usr/lib/droiduin/jre`. OpenJDK musl dari apk (233 MB terpasang)
  hanya duplikasi, jadi opsional: `sh scripts/build-rootfs.sh --musl-jdk`.
- **Compositor**: cage 0.3.1 + wlroots 0.20.2 **dibangun dari source**
  hanya headless + renderer pixman (tanpa GLES/Vulkan/GBM/Xwayland).
  Paket apk cage menarik mesa+LLVM terukur 273 MiB; build sendiri
  cage 62K + libwlroots 1,2M (release, stripped). Konsekuensi jujur: tidak ada akselerasi
  GPU di paket ini; Droiduin memakai renderer `raster` (CPU).
- **Frame**: grim (`zwlr_screencopy_v1`) → JPEG q70 atomik
  `/run/asteros/frame.jpg` tiap 0,08 dtk, disajikan backend ke jendela
  AsterOS (poll 90 ms). Terukur 11,0–11,3 fps di VM CPU ini, frame
  ±22 KB pada 540×960 (52/55 frame unik per 5 dtk). PNG berkala tetap
  ditulis untuk bukti. Stream screencopy/PipeWire langsung belum.
- **Input**: FIFO `/run/asteros/input`, satu perintah per baris:
  `tap X Y`, `move X Y` (absolut, `asteros-input` 14K via
  `zwlr_virtual_pointer_v1`; wlrctl hanya relatif jadi tidak dipakai
  untuk tap), `key Return`, `type teks` (wtype, virtual-keyboard).
  Swipe/drag dan multi-touch belum ada.

## Ukuran terukur

Lihat `evidence/ukuran.txt` + `evidence/perampingan-analisis.txt`.
Build 2026-12-30: rootfs bersih 393,3 MB terpasang, tar.zst 145,1 MB
(baseline metode sama 142,2 MB). Sesudah `scripts/slim-rootfs.sh`
(strip binary Droiduin, buang font CJK+kuno, hyphen non-Inggris, gconv
eksotik, glibc di luar closure, hwdata/xkb-geometry; Hub GUI dan
libjvm dipertahankan): **332,8 MB terpasang, tar.zst 119,6 MB**
(`asteros-alpine-android-rootfs-slim.tar.zst`, sha256
2e5d5137…4647), F-Droid asli terbukti jalan di rootfs ramping
(evidence/shot-fdroid-rootfs-ramping.jpg, 11,0 fps). Target <80 MB
BELUM tercapai tanpa membuang Hub (−12,0 MB zstd), wallpaper
framework-res (−6,7), locale JRE via jlink (−4,7, butuh Temurin JDK 25
saat build), dan/atau java.desktop (risiko NoClassDefFound) — rincian
skenario di perampingan-analisis.txt. JRE bawaan sudah kurasi 14 modul,
bukan Temurin penuh. Konsekuensi font: teks CJK/skrip kuno jadi tofu.

## Cara bangun & uji

```sh
sh scripts/build-rootfs.sh            # rootfs/ + asteros-alpine-android-rootfs.tar.zst
curl -fsSL -o cache/F-Droid.apk https://f-droid.org/F-Droid.apk
sudo sh scripts/test-chroot.sh cache/F-Droid.apk 540x960 150
# screenshot: evidence/shot-1.png (sebelum tap), evidence/shot-2.png (sesudah tap)
```

Atau sebagai container (lihat `Containerfile`), atau di laptop Linux
x86_64 dengan Wayland: ekstrak rootfs lalu jalankan
`/opt/asteros-android/session.sh <file.apk> 540x960` di dalam
chroot/container-nya. Syarat runtime: `/proc` dan `/dev/shm` ter-mount
(tanpa `/proc`, `$ORIGIN` JRE gagal dan `libjli.so` tidak ketemu;
tanpa `/dev/shm`, swapchain cage gagal alokasi buffer).

GitHub Actions: `.github/workflows/alpine-android.yml` membangun rootfs,
menjalankan APK F-Droid headless, memeriksa screenshot 540×960, dan
mengunggah bukti sebagai artifact. Belum di-push; aktifkan hanya atas
keputusan Rayhan (sesuaikan `working-directory` dengan letak folder ini
di repo).

## Bukti di VM ini (2026-12-30, x86_64, tanpa GPU/display)

- Rootfs terbangun dari script (Alpine 3.25.0, apk 37,9 MiB).
- `droiduin --version` → 0.4.8; `java -version` → OpenJDK 25.0.5.1,
  keduanya di dalam chroot Alpine.
- APK asli **F-Droid 2.0.3** ter-install (terjemahan DEX) dan tergambar
  penuh 540×960: `evidence/shot-1.png` (layar Discover, "Fetching app
  repositories..."). Ini bukti visual, bukan klaim dari log.
- Input tap absolut terbukti: tap tab "My apps" berpindah layar
  (`evidence/shot-2.png`), tap tab "Search" juga (`evidence/shot-search.png`).
- Keyboard wtype **belum terbukti**: perintah `type telegram` di layar
  Search tidak memasukkan teks (field mungkin belum fokus / Droiduin
  mengharapkan text-input IME). Jalur key/type ada, hasil belum.
- Cage headless + grim terbukti sebelum APK (output HEADLESS-1 1280×720,
  lalu 540×960 via wlr-randr).

## Batas jujur

- **x86_64 saja.** HP/guest ARM tidak bisa; APK native ARM-only ditolak
  Droiduin (bridge ARM eksperimental tidak termasuk paket ini).
- **Tanpa GPU**: pixman + raster CPU. Game/animasi berat akan lambat;
  Vulkan/OpenGL ES aplikasi tidak terakselerasi.
- **Sandbox mati di uji ini**: `DROIDUIN_NO_USERNS=1` karena chroot/
  container bawaan tidak memberi user-namespace yang dibutuhkan;
  log Droiduin sendiri memperingatkan "runs unconfined". Untuk sandbox
  penuh perlu host/container yang mengizinkan userns (+ AppArmor di
  Ubuntu). Jangan jalankan APK tak tepercaya dalam keadaan ini.
- **Audio/video**: `DROIDUIN_AUDIO=null` bawaan sesi; PipeWire musl ada
  di rootfs tapi belum diuji bunyi. FFmpeg tidak termasuk (log:
  "ffmpeg: not available"), jadi codec video/audio aplikasi terbatas.
- **WebView/microG** komponen unduhan Droiduin tidak termasuk.
- **Jaringan**: F-Droid masih "Fetching app repositories" saat screenshot;
  assetlinks check saat install gagal parse HTTP di VM ini (proxy).
  Belum dibuktikan repo selesai dimuat.
- Frame 2 fps PNG bukan streaming; latensi input+frame belum diukur.
- Rootfs menjalankan sesi sebagai root (cage memperingatkan); user
  non-root + seatd untuk backend DRM laptop belum diuji.
- Droiduin proyek muda 1 orang (audit: `~/workspace/shiraz-droiduin/AUDIT.md`);
  kompatibilitas aplikasi lain belum diuji di paket ini selain F-Droid.

## Isi folder

- `scripts/build-rootfs.sh` — bangun rootfs (pin versi + sha256).
- `scripts/session.sh` — sesi headless di dalam rootfs (cage+Droiduin+frame+input).
- `scripts/input-dispatch.sh`, `scripts/asteros-input.c` — input balik.
- `scripts/test-chroot.sh` — uji nyata + screenshot + tap.
- `Containerfile`, `.github/workflows/alpine-android.yml` — jalur container/CI.
- `evidence/` — ukuran, log sesi, screenshot, bukti gcompat, lock .deb glibc.
- `cache/`, `rootfs/`, `*.tar.zst` — hasil build (tidak untuk di-commit).
