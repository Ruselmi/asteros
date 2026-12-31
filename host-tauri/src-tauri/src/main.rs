// AsterOS host Tauri 2 — satu window, dua lapis webview native:
//   "shell"   : shell AsterOS dari backend lokal (http://127.0.0.1:<port>,
//               port dipilih 8787..=8796), memenuhi window (auto_resize).
//   "browser" : halaman web top-level (BUKAN iframe) yang menempel di area
//               jendela Browser AsterOS. Karena top-level, X-Frame-Options /
//               CSP frame-ancestors (YouTube, Google, X, ...) tidak berlaku.
// Protokol dari shell: window.__ASTER_HOST__.invoke(cmd, payload),
// cmd aster_native_* dengan payload {id,url,x,y,width,height,visible}
// dalam CSS px (= logical px Tauri, shell memenuhi window).
// Windows=WebView2, Linux=WebKitGTK, macOS=WKWebView — mesin OS, tanpa
// membawa engine sendiri.
//
// Keandalan backend (bug "backend tidak terhubung" di instalasi):
// - Sehat = HTTP GET /api/health menjawab app=="asteros-backend"
//   (backend lama tanpa /api/health: GET /api/status dengan
//   nama=="AsterOS" && backend=="terhubung"). Bukan sekadar TCP connect:
//   aplikasi lain yang menduduki 8787 tidak lagi membuat host melewatkan
//   start backend — host memilih port bebas berikutnya 8788..=8796 dan
//   shell dimuat dari port terpilih itu.
// - stdout/stderr backend + catatan host ditulis ke <home>/backend.log.
// - Start ditunggu sehat s.d. 30 detik dengan retry spawn; window tampil
//   duluan dengan halaman loading lokal, shell dimuat setelah sehat.
//   Bila tetap gagal: halaman error lokal Bahasa Indonesia + tombol
//   "Coba lagi" (invoke aster_restart_backend) + lokasi log. Halaman
//   error adalah halaman lokal tertanam (dist/index.html), BUKAN data
//   URL: origin data URL opaque sehingga ACL Tauri menolak IPC-nya dan
//   tombol coba lagi tidak akan berfungsi.
// - Watchdog: backend mati/hung di tengah jalan -> restart otomatis
//   dengan backoff; port berubah / sedang di halaman error -> shell
//   dinavigasikan ke URL backend yang baru sehat.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Deserialize;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl};

// Satu file EXE untuk Windows: backend Rust + shell + sidecar Node tertanam
// di host ini. Saat jalan, host mengekstraknya ke folder data lalu
// menjalankan backend otomatis — pengguna tidak perlu menjalankan
// backend.exe / installer.exe terpisah. Paket opsional (Linux, Tinydroid,
// ArtCraft, Chromium, Servo) tetap diunduh dari GitHub Releases saat dipilih.
const BACKEND_EMBEDDED: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/backend-embedded.bin"));
const SHELL_HTML: &str = include_str!("../../../shell/index.html");
const SERVER_MJS: &str = include_str!("../../../backend/server.mjs");
const MONITOR_MJS: &str = include_str!("../../../backend/monitor-live.mjs");
const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
const PORT_AWAL: u16 = 8787;
const PORT_AKHIR: u16 = 8796;

struct BackendState {
    child: Option<Child>,
    port: u16,
    /// Backend sehat milik proses lain (mis. AsterOS dibuka dua kali):
    /// dipakai bersama, watchdog tetap mengawasi dan mengambil alih
    /// bila backend itu mati.
    external: bool,
    home: Option<PathBuf>,
    shell_on_error: bool,
    stopping: bool,
    last_error: String,
}

static BACKEND: Mutex<BackendState> = Mutex::new(BackendState {
    child: None,
    port: PORT_AWAL,
    external: false,
    home: None,
    shell_on_error: false,
    stopping: false,
    last_error: String::new(),
});
/// Serialisasi ensure/restart/watchdog supaya tidak saling spawn.
static LIFECYCLE: Mutex<()> = Mutex::new(());
static APP: OnceLock<AppHandle> = OnceLock::new();

fn app_home() -> PathBuf {
    if let Ok(h) = std::env::var("ASTER_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    // Terpasang via AsterOS-Setup.exe (ada penanda): data di AppData,
    // folder program bersih. Portable (tanpa penanda): data di samping EXE.
    if exe_dir.join("asteros-installed.txt").exists() {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("AsterOS");
        }
    }
    let portable = exe_dir.join("AsterOS-data");
    if std::fs::create_dir_all(&portable).is_ok() {
        // Pastikan benar-benar bisa ditulis (mis. EXE di Program Files).
        let probe = portable.join(".tulis-uji");
        if std::fs::write(&probe, b"ok").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return portable;
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("AsterOS");
    }
    portable
}

fn log_path(home: &PathBuf) -> PathBuf {
    home.join("backend.log")
}

/// Catat ke <home>/backend.log (dan stderr host). Log dipangkas sekali
/// saat host mulai bila >1 MB supaya tidak tumbuh tanpa batas.
fn host_log(home: &PathBuf, msg: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{secs}] host: {msg}\n");
    eprint!("{line}");
    let _ = std::fs::create_dir_all(home);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(home))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn pangkas_log(home: &PathBuf) {
    let p = log_path(home);
    if let Ok(meta) = std::fs::metadata(&p) {
        if meta.len() > 1_000_000 {
            if let Ok(bytes) = std::fs::read(&p) {
                let mulai = bytes.len().saturating_sub(200_000);
                let _ = std::fs::write(&p, &bytes[mulai..]);
            }
        }
    }
}

/// Tulis berkas hanya bila isinya berubah. Lewat berkas sementara +
/// rename supaya tidak ada berkas setengah tertulis bila host mati.
fn write_if_changed(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).map(|b| b == bytes).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            // Rename menimpa berkas yang sedang jalan gagal di Windows;
            // coba tulis langsung, kegagalannya diteruskan ke pemanggil
            // (untuk exe backend: pemanggil mencoba nama versi baru).
            std::fs::write(path, bytes).map_err(|_| e)
        }
    }
}

/// Ekstrak runtime tertanam. Exe backend yang terkunci proses lama
/// (masih jalan dari versi sebelumnya) tidak bisa ditimpa di Windows:
/// tulis ke nama berversi baru dan pakai nama itu.
fn extract_runtime(home: &PathBuf) -> Result<PathBuf, String> {
    let runtime = home.join("runtime");
    for (rel, bytes) in [
        ("shell/index.html", SHELL_HTML.as_bytes()),
        ("backend/server.mjs", SERVER_MJS.as_bytes()),
        ("backend/monitor-live.mjs", MONITOR_MJS.as_bytes()),
    ] {
        if let Err(e) = write_if_changed(&runtime.join(rel), bytes) {
            host_log(home, &format!("gagal ekstrak {rel}: {e}"));
            return Err(format!("gagal mengekstrak {rel}: {e}"));
        }
    }
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let mut candidates = vec![format!("asteros-backend{ext}")];
    candidates.push(format!("asteros-backend-{HOST_VERSION}{ext}"));
    for i in 1..=3 {
        candidates.push(format!("asteros-backend-{HOST_VERSION}-{i}{ext}"));
    }
    let mut last_err = String::new();
    for name in candidates {
        let exe = runtime.join(&name);
        match write_if_changed(&exe, BACKEND_EMBEDDED) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &exe,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
                return Ok(exe);
            }
            Err(e) => {
                host_log(
                    home,
                    &format!("gagal ekstrak {name} ({e}), coba nama lain"),
                );
                last_err = format!("{name}: {e}");
            }
        }
    }
    Err(format!(
        "gagal mengekstrak backend ke {} ({last_err})",
        runtime.display()
    ))
}

fn http_get(port: u16, path: &str) -> Option<(u16, String)> {
    use std::net::TcpStream;
    let addr = format!("127.0.0.1:{port}").parse().ok()?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(400)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(700)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(400)));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 262_144 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let code: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((code, body.to_string()))
}

/// Backend AsterOS yang benar-benar sehat di port ini? Verifikasi
/// identitas, bukan sekadar port terbuka.
fn backend_healthy(port: u16) -> bool {
    if let Some((200, body)) = http_get(port, "/api/health") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
            if v["app"] == "asteros-backend" {
                return true;
            }
        }
    }
    // Backend lama belum punya /api/health: /api/status identitasnya
    // nama=="AsterOS" dan backend=="terhubung".
    if let Some((200, body)) = http_get(port, "/api/status") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
            return v["nama"] == "AsterOS" && v["backend"] == "terhubung";
        }
    }
    false
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn spawn_backend(
    home: &PathBuf,
    exe: &PathBuf,
    port: u16,
) -> Result<Child, String> {
    let runtime = home.join("runtime");
    let _ = std::fs::create_dir_all(home.join("data"));
    // stdout/stderr backend ke backend.log, bukan dibuang: kegagalan
    // bind/panic backend harus terlihat.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(home))
        .map_err(|e| format!("gagal membuka {}: {e}", log_path(home).display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("gagal membuka log backend: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.env("ASTER_ROOT", &runtime)
        .env("ASTER_DATA", home.join("data"))
        .env("ASTER_HOME", home)
        .env(
            "ASTER_PLATFORM",
            if cfg!(windows) {
                "windows"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux"
            },
        )
        .env("PORT", port.to_string())
        // Sidecar Node mengikuti offset port supaya instans kedua /
        // port fallback tidak bentrok di 18787.
        .env(
            "ASTER_NODE_PORT",
            (18787 + (port - PORT_AWAL)).to_string(),
        )
        .current_dir(&runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // Node terbundel installer (node/node.exe di samping AsterOS.exe)
    // + folder payload: terminal asli tidak butuh Node manual.
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        let node_name = if cfg!(windows) { "node.exe" } else { "node" };
        for cand in [
            exe_dir.join("node").join(node_name),
            exe_dir.join(node_name),
        ] {
            if cand.is_file() {
                cmd.env("ASTER_NODE", &cand);
                break;
            }
        }
        let payload = exe_dir.join("payload");
        if payload.is_dir() {
            cmd.env("ASTER_PAYLOAD_DIR", &payload);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    host_log(
        home,
        &format!("menjalankan backend {} di port {port}", exe.display()),
    );
    cmd.spawn()
        .map_err(|e| format!("gagal menjalankan backend {}: {e}", exe.display()))
}

fn kill_child_locked() {
    let mut st = BACKEND.lock().unwrap();
    if let Some(mut child) = st.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    st.external = false;
}

/// Pastikan backend sehat, kembalikan port-nya. Pemanggil memegang
/// LIFECYCLE. Total tunggu s.d. 30 detik dengan retry spawn.
fn ensure_backend_locked() -> Result<u16, String> {
    let home = app_home();
    {
        let mut st = BACKEND.lock().unwrap();
        st.home = Some(home.clone());
        if st.stopping {
            return Err("host sedang berhenti".into());
        }
    }
    // Backend kita sendiri masih sehat? Selesai, jangan ganggu.
    {
        let (port, punya_child) = {
            let st = BACKEND.lock().unwrap();
            (st.port, st.child.is_some())
        };
        if punya_child && backend_healthy(port) {
            return Ok(port);
        }
    }
    // Child lama yang tidak sehat dimatikan dulu supaya pemindaian di
    // bawah tidak mengira backend sekarat itu backend eksternal sehat.
    kill_child_locked();

    if BACKEND_EMBEDDED.is_empty() {
        // Build pengembangan tanpa backend tertanam: pakai backend
        // manual yang sehat di rentang port, bila ada.
        for port in PORT_AWAL..=PORT_AKHIR {
            if backend_healthy(port) {
                let mut st = BACKEND.lock().unwrap();
                st.port = port;
                st.external = true;
                return Ok(port);
            }
        }
        let msg = "backend tidak tertanam di build ini dan tidak ada backend AsterOS sehat di 127.0.0.1:8787-8796; jalankan backend manual lalu tekan Coba lagi".to_string();
        host_log(&home, &msg);
        BACKEND.lock().unwrap().last_error = msg.clone();
        return Err(msg);
    }

    let exe = extract_runtime(&home).map_err(|e| {
        host_log(&home, &e);
        BACKEND.lock().unwrap().last_error = e.clone();
        e
    })?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut attempt: u32 = 0;
    let mut last_err = String::new();
    loop {
        attempt += 1;
        // Backend AsterOS sehat milik proses lain (AsterOS dibuka dua
        // kali): pakai bersama, jangan spawn kedua dengan data sama.
        for port in PORT_AWAL..=PORT_AKHIR {
            if backend_healthy(port) {
                host_log(
                    &home,
                    &format!("backend AsterOS sehat sudah jalan di port {port}, dipakai bersama"),
                );
                let mut st = BACKEND.lock().unwrap();
                st.port = port;
                st.external = true;
                st.last_error.clear();
                return Ok(port);
            }
        }
        // Port bebas pertama; port yang diduduki aplikasi lain dilewati.
        let mut chosen = None;
        for port in PORT_AWAL..=PORT_AKHIR {
            if port_free(port) {
                chosen = Some(port);
                break;
            }
            host_log(
                &home,
                &format!("port {port} dipakai aplikasi lain (bukan AsterOS), lewati"),
            );
        }
        let Some(port) = chosen else {
            last_err = format!(
                "semua port {PORT_AWAL}-{PORT_AKHIR} dipakai aplikasi lain"
            );
            host_log(&home, &last_err);
            break;
        };
        match spawn_backend(&home, &exe, port) {
            Ok(mut child) => {
                let wait_until = std::cmp::min(
                    deadline,
                    Instant::now() + Duration::from_secs(10),
                );
                let mut sehat = false;
                loop {
                    if backend_healthy(port) {
                        sehat = true;
                        break;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            last_err = format!(
                                "backend keluar sebelum sehat (status {status}) di port {port}; lihat backend.log"
                            );
                            host_log(&home, &last_err);
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            last_err = format!("gagal memantau backend: {e}");
                            host_log(&home, &last_err);
                            break;
                        }
                    }
                    if Instant::now() >= wait_until {
                        last_err = format!(
                            "backend tidak sehat dalam 10 detik di port {port}; lihat backend.log"
                        );
                        host_log(&home, &last_err);
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                if sehat {
                    if BACKEND.lock().unwrap().stopping {
                        // Host keluar saat backend baru sehat: jangan
                        // tinggalkan backend yatim.
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("host sedang berhenti".into());
                    }
                    host_log(&home, &format!("backend sehat di port {port}"));
                    let mut st = BACKEND.lock().unwrap();
                    st.child = Some(child);
                    st.port = port;
                    st.external = false;
                    st.last_error.clear();
                    return Ok(port);
                }
            }
            Err(e) => {
                host_log(&home, &e);
                last_err = e;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        let backoff = Duration::from_millis(
            (500u64 * attempt as u64).min(3000),
        );
        std::thread::sleep(backoff);
    }
    if last_err.is_empty() {
        last_err = "backend tidak sehat dalam 30 detik".into();
    }
    host_log(&home, &format!("backend gagal jalan: {last_err}"));
    BACKEND.lock().unwrap().last_error = last_err.clone();
    Err(last_err)
}

fn ensure_backend() -> Result<u16, String> {
    let _guard = LIFECYCLE.lock().unwrap();
    ensure_backend_locked()
}

fn shell_url_for(port: u16) -> url::Url {
    format!("http://127.0.0.1:{port}/")
        .parse()
        .expect("URL shell valid")
}

/// Navigasikan webview shell ke backend sehat / tampilkan error di
/// halaman lokal. Dipakai boot thread, watchdog, dan tombol Coba lagi.
fn tampilkan_hasil(result: &Result<u16, String>) {
    let Some(app) = APP.get() else { return };
    let Some(shell) = app.get_webview("shell") else {
        return;
    };
    match result {
        Ok(port) => {
            BACKEND.lock().unwrap().shell_on_error = false;
            let _ = shell.navigate(shell_url_for(*port));
        }
        Err(msg) => {
            BACKEND.lock().unwrap().shell_on_error = true;
            let home = app_home();
            let payload = serde_json::json!({
                "pesan": msg,
                "log": log_path(&home).display().to_string(),
            });
            let _ = shell.eval(&format!(
                "window.__asterBootError && window.__asterBootError({payload})"
            ));
        }
    }
}

/// Watchdog: backend mati/hung -> restart otomatis (backoff maks 30
/// detik). Backend eksternal yang mati diambil alih. Bila shell sedang
/// di halaman error dan backend pulih, shell dimuat ulang.
fn watchdog_loop() {
    let mut failures: u32 = 0;
    let mut unhealthy: u32 = 0;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let (port, stopping, shell_on_error, child_exited, punya_child) = {
            let mut st = BACKEND.lock().unwrap();
            if st.stopping {
                return;
            }
            let exited = match st.child.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(Some(_))),
                None => false,
            };
            if exited {
                st.child = None;
            }
            (
                st.port,
                st.stopping,
                st.shell_on_error,
                exited,
                st.child.is_some(),
            )
        };
        if stopping {
            return;
        }
        if child_exited {
            let home = app_home();
            host_log(&home, "backend mati, watchdog me-restart");
            failures += 1;
            let backoff = Duration::from_secs((1u64 << failures.min(5)).min(30));
            std::thread::sleep(backoff);
            let result = ensure_backend();
            match &result {
                Ok(new_port) => {
                    failures = 0;
                    unhealthy = 0;
                    if shell_on_error || *new_port != port {
                        tampilkan_hasil(&result);
                    }
                }
                Err(_) => {
                    if shell_on_error {
                        tampilkan_hasil(&result);
                    }
                }
            }
            continue;
        }
        if backend_healthy(port) {
            failures = 0;
            unhealthy = 0;
            if shell_on_error {
                tampilkan_hasil(&Ok(port));
            }
            continue;
        }
        unhealthy += 1;
        // Child hidup tapi tidak menjawab ±16 detik = hung, restart.
        // Tanpa child (eksternal mati / gagal awal) coba lagi setelah
        // ±6 detik; ensure sendiri menunggu s.d. 30 detik.
        let perlu_restart = if punya_child {
            unhealthy >= 8
        } else {
            unhealthy >= 3
        };
        if perlu_restart {
            let home = app_home();
            host_log(
                &home,
                &format!("backend tidak sehat di port {port}, watchdog mencoba menjalankan lagi"),
            );
            failures += 1;
            let result = ensure_backend();
            match &result {
                Ok(new_port) => {
                    failures = 0;
                    unhealthy = 0;
                    if shell_on_error || *new_port != port {
                        tampilkan_hasil(&result);
                    }
                }
                Err(_) => {
                    unhealthy = 0;
                    if shell_on_error {
                        tampilkan_hasil(&result);
                    }
                    let backoff =
                        Duration::from_secs((1u64 << failures.min(5)).min(30));
                    std::thread::sleep(backoff);
                }
            }
        }
    }
}

fn stop_embedded_backend() {
    {
        let mut st = BACKEND.lock().unwrap();
        st.stopping = true;
    }
    kill_child_locked();
}

// Disuntikkan ke webview shell sebelum halaman jalan. invoke diambil malas
// (lazy) karena __TAURI_INTERNALS__ mungkin belum ada saat script ini jalan.
const HOST_INIT: &str = r#"
window.__ASTER_HOST__ = {
  kind: "tauri",
  version: 1,
  invoke: function (cmd, payload) {
    var inv = (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke)
      || (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke);
    if (!inv) return Promise.reject(new Error("IPC Tauri tidak tersedia"));
    return inv(cmd, { payload: payload });
  }
};
"#;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Payload {
    id: Option<String>,
    url: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    visible: Option<bool>,
}

fn label(p: &Payload) -> String {
    // Label webview hanya dari shell kita; sanitasi tetap dilakukan.
    let raw = p.id.clone().unwrap_or_else(|| "browser".into());
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.is_empty() || clean == "shell" || clean == "main" {
        "browser".into()
    } else {
        clean
    }
}

fn parse_url(s: &str) -> Result<url::Url, String> {
    let u: url::Url = s.parse().map_err(|e| format!("URL tidak valid: {e}"))?;
    match u.scheme() {
        "http" | "https" => Ok(u),
        other => Err(format!("Skema {other} ditolak, hanya http/https")),
    }
}

fn apply_bounds(app: &AppHandle, p: &Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(p))
        .ok_or("webview native belum dibuka")?;
    if let (Some(x), Some(y)) = (p.x, p.y) {
        wv.set_position(LogicalPosition::new(x, y))
            .map_err(|e| e.to_string())?;
    }
    if let (Some(w), Some(h)) = (p.width, p.height) {
        wv.set_size(LogicalSize::new(w.max(40.0), h.max(40.0)))
            .map_err(|e| e.to_string())?;
    }
    match p.visible {
        Some(true) => wv.show().map_err(|e| e.to_string())?,
        Some(false) => wv.hide().map_err(|e| e.to_string())?,
        None => {}
    }
    Ok(())
}

// Semua command async: membuat webview dari command sinkron bisa deadlock
// di Windows (WebView2), sesuai peringatan dokumentasi Tauri.
#[tauri::command]
async fn aster_native_open(app: AppHandle, payload: Payload) -> Result<(), String> {
    let lbl = label(&payload);
    let url = parse_url(payload.url.as_deref().unwrap_or("about:blank"))?;
    if app.get_webview(&lbl).is_some() {
        let wv = app.get_webview(&lbl).unwrap();
        wv.navigate(url).map_err(|e| e.to_string())?;
        return apply_bounds(&app, &payload);
    }
    let window = app
        .get_window("main")
        .ok_or("window utama tidak ditemukan")?;
    let app2 = app.clone();
    let lbl2 = lbl.clone();
    let builder = tauri::webview::WebviewBuilder::new(&lbl, WebviewUrl::External(url))
        .on_navigation(move |u| {
            // Kabari shell supaya bilah alamat mengikuti navigasi di dalam halaman.
            if let Some(shell) = app2.get_webview("shell") {
                let ev = serde_json::json!({"type":"url","id":lbl2,"url":u.to_string()});
                let _ = shell.eval(&format!(
                    "window.__asterNativeEvent && window.__asterNativeEvent({ev})"
                ));
            }
            true
        });
    window
        .add_child(
            builder,
            LogicalPosition::new(payload.x.unwrap_or(0.0), payload.y.unwrap_or(0.0)),
            LogicalSize::new(
                payload.width.unwrap_or(800.0).max(40.0),
                payload.height.unwrap_or(600.0).max(40.0),
            ),
        )
        .map_err(|e| e.to_string())?;
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_bounds(app: AppHandle, payload: Payload) -> Result<(), String> {
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_visible(app: AppHandle, payload: Payload) -> Result<(), String> {
    apply_bounds(&app, &payload)
}

#[tauri::command]
async fn aster_native_navigate(app: AppHandle, payload: Payload) -> Result<(), String> {
    let url = parse_url(payload.url.as_deref().unwrap_or("about:blank"))?;
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.navigate(url).map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_back(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("history.back()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_forward(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("history.forward()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_reload(app: AppHandle, payload: Payload) -> Result<(), String> {
    let wv = app
        .get_webview(&label(&payload))
        .ok_or("webview native belum dibuka")?;
    wv.eval("location.reload()").map_err(|e| e.to_string())
}

#[tauri::command]
async fn aster_native_close(app: AppHandle, payload: Payload) -> Result<(), String> {
    if let Some(wv) = app.get_webview(&label(&payload)) {
        wv.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}


/// Tombol "Coba lagi" di halaman error lokal (dan shell bila perlu):
/// jalankan ulang backend, lalu muat shell dari port yang sehat.
#[tauri::command]
async fn aster_restart_backend(
    payload: Option<serde_json::Value>,
) -> Result<u16, String> {
    let _ = payload;
    let result = tauri::async_runtime::spawn_blocking(ensure_backend)
        .await
        .map_err(|e| e.to_string())?;
    tampilkan_hasil(&result);
    result
}

fn host_init_script() -> String {
    let home = app_home();
    let boot = serde_json::json!({
        "versi": HOST_VERSION,
        "log": log_path(&home).display().to_string(),
    });
    format!("{HOST_INIT}\nwindow.__ASTER_BOOT__ = {boot};\n")
}

fn main() {
    let dev_url = std::env::var("ASTER_SHELL_URL")
        .ok()
        .filter(|s| !s.is_empty());
    let home = app_home();
    let _ = std::fs::create_dir_all(&home);
    pangkas_log(&home);
    host_log(
        &home,
        &format!(
            "AsterOS host {HOST_VERSION} mulai{}",
            if dev_url.is_some() {
                " (mode ASTER_SHELL_URL, backend manual)"
            } else {
                ""
            }
        ),
    );
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            aster_native_open,
            aster_native_bounds,
            aster_native_navigate,
            aster_native_visible,
            aster_native_back,
            aster_native_forward,
            aster_native_reload,
            aster_native_close,
            aster_restart_backend
        ])
        .setup(move |app| {
            let _ = APP.set(app.handle().clone());
            let window = tauri::window::WindowBuilder::new(app, "main")
                .title("AsterOS")
                .inner_size(1280.0, 800.0)
                .build()?;
            let size = window.inner_size()?;
            let scale = window.scale_factor()?;
            // Window tampil duluan: mode dev langsung ke URL dev, mode
            // normal ke halaman loading lokal; shell dimuat setelah
            // backend terbukti sehat (bukan dimuat apa pun hasilnya).
            let awal = match &dev_url {
                Some(u) => WebviewUrl::External(
                    u.parse().expect("ASTER_SHELL_URL tidak valid"),
                ),
                None => WebviewUrl::App("index.html".into()),
            };
            window.add_child(
                tauri::webview::WebviewBuilder::new("shell", awal)
                    .initialization_script(host_init_script())
                    .auto_resize(),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(
                    size.width as f64 / scale,
                    size.height as f64 / scale,
                ),
            )?;
            if dev_url.is_none() {
                std::thread::spawn(|| {
                    let result = ensure_backend();
                    tampilkan_hasil(&result);
                    watchdog_loop();
                });
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("gagal membangun AsterOS host")
        .run(|_app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                stop_embedded_backend();
            }
        });
}
