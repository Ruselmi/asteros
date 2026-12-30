# WebView native anti-iframe AsterOS

## Kenapa

YouTube, Google, X, Facebook, Instagram menolak dimuat di `<iframe>`
(header `X-Frame-Options` / CSP `frame-ancestors`). Itu bukan batas mesin
WebKit/WebView — itu aturan khusus iframe. Solusinya: halaman dibuka sebagai
**webview native top-level** milik aplikasi host, menempel persis di area
jendela Browser AsterOS. Karena top-level, header anti-iframe tidak berlaku,
JS + suara penuh dari perangkat, dan tidak ada engine browser yang dibawa
AsterOS (mesinnya WebView2/WebKitGTK/WKWebView/Android WebView milik OS).

Di browser biasa (tanpa host) mode Native tidak muncul; fallback tetap
Host (iframe) → Proxy → Servo/Chromium, dan situs penolak iframe otomatis
jatuh ke Proxy seperti sebelumnya.

## Protokol shell ↔ host

Shell mendeteksi host, urutan:

1. `window.__ASTER_HOST__ = {kind, version:1, invoke(cmd,payload)->Promise}`
   (disuntikkan host Tauri; juga jalur umum host lain).
2. Tauri: `window.__TAURI__.core.invoke` / `__TAURI_INTERNALS__.invoke`.
3. Android: `window.AsterHostBridge.postMessage(json)`.
4. WebKitGTK/WKWebView: `window.webkit.messageHandlers.asterHost.postMessage(obj)`.
5. Diagnostik: `#native-mock` / `#native-mock-test` di URL = host mock uji
   (kotak berlabel + log panggilan), bukan webview asli.

Perintah (`cmd`) dan payload (koordinat CSS px relatif viewport shell):

| cmd | payload |
|---|---|
| `aster_native_open` | `{id,url,x,y,width,height,visible}` |
| `aster_native_bounds` | `{id,x,y,width,height,visible}` |
| `aster_native_navigate` | `{id,url}` |
| `aster_native_visible` | `{id,visible}` |
| `aster_native_back` / `aster_native_forward` / `aster_native_reload` | `{id}` |
| `aster_native_close` | `{id}` |

Host boleh mengabari shell: `window.__asterNativeEvent({type:"url",id,url})`
(bilah alamat mengikuti navigasi di dalam halaman).

Shell mengirim `aster_native_bounds` hanya saat geometri/visibilitas berubah
(loop rAF + interval 250 ms cadangan). Webview native adalah lapisan OS di
atas DOM, jadi shell menyembunyikannya otomatis saat: jendela Browser
minimize/tutup, workspace lain, jendela lain yang lebih atas menutupi area
Browser, launcher/Mission Control/Game Mode terbuka, atau tab host hidden.
Konsekuensi jujur: menu/popup DOM tidak bisa melayang di atas area webview
native; area itu disembunyikan dulu oleh aturan di atas bila tertutup.

Satu webview native dipakai bergantian antar tab Browser (navigasi ulang saat
ganti tab), jadi status halaman per tab tidak dipertahankan di mode Native.

## Windows / Linux / macOS — host Tauri 2 (`host-tauri/`)

Satu window Tauri, dua lapis: webview `shell` (AsterOS dari backend lokal,
`auto_resize` memenuhi window) + webview `browser` top-level di atasnya.
Multi-webview Tauri masih di balik fitur Cargo `unstable` (sudah diaktifkan di
`src-tauri/Cargo.toml`). Mesin: Windows WebView2, Linux WebKitGTK, macOS
WKWebView. Hanya webview `shell` dari `http://127.0.0.1:8787` yang diberi
permission command native (`src-tauri/capabilities/default.json`); halaman
web di webview `browser` tidak dapat permission apa pun.

Prasyarat: Rust + dependensi Tauri per OS (Windows: WebView2 Runtime +
MSVC Build Tools; Linux: `libwebkit2gtk-4.1-dev libgtk-3-dev
libayatana-appindicator3-dev librsvg2-dev`; lihat dokumentasi Tauri 2).

```powershell
# 1) jalankan backend AsterOS dulu (Node atau Rust), shell di 127.0.0.1:8787
node backend\server.mjs
# 2) build + jalan host
cd host-tauri\src-tauri
cargo run --release
# installer (opsional, butuh tauri-cli): cargo install tauri-cli --version "^2"
# cargo tauri build
```

URL shell bisa diganti: `ASTER_SHELL_URL=http://127.0.0.1:8787/ cargo run`.

## Android — host WebView (`android-host/`)

Kotlin satu Activity, tanpa dependensi: shell di WebView penuh layar,
halaman di WebView anak top-level (cookie pihak ketiga + media autoplay
diaktifkan untuk YouTube). Buka folder `android-host/` di Android Studio,
atau:

```powershell
cd android-host
gradle wrapper   # sekali saja, bila wrapper belum ada
.\gradlew.bat assembleDebug
adb install app\build\outputs\apk\debug\app-debug.apk
# backend di laptop diteruskan ke HP:
adb reverse tcp:8787 tcp:8787
# atau tanpa kabel, arahkan ke IP LAN laptop:
adb shell am start -n com.asteros.host/.MainActivity --es aster_url http://192.168.1.10:8787/
```

Default URL shell `http://127.0.0.1:8787/`. Di HP tanpa backend lokal,
shell tetap tampil dari backend laptop lewat LAN; fitur backend mengikuti
alamat itu.

## Status verifikasi

Terverifikasi di VM (2026-12-30): `node --check` shell lolos; headless
Chromium `#native-mock-test` membuktikan urutan `aster_native_open`
(Wikipedia) → `aster_native_navigate` (youtube.com) → `aster_native_bounds`
mengikuti pindah/resize jendela → minimize `visible:false` → restore
`visible:true`, 0 error konsol; tanpa host shell lama utuh (mode Native
tidak muncul). Tanda tangan API Tauri dicocokkan dengan source crate
tauri 2.13.1 yang terunduh (`Window::add_child`, `get_webview`,
`on_navigation`, `eval`, dst).
Belum ter-build di VM: `cargo check` Tauri berhenti di dependensi sistem
VM yang tidak ada (`gdk-3.0`/GTK+WebKitGTK dev), sebelum kode host
ter-compile; Android belum di-build (tidak ada platform android-35 +
Gradle di VM). Keduanya harus dibuktikan di laptop Rayhan (Windows:
`cargo run --release`, lalu buka YouTube mode Native; Android: APK debug di
OPPO A18, buka YouTube mode Native, putar video, minimize/restore, ganti
workspace, seret + resize jendela Browser).
