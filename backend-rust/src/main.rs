// AsterOS backend — Rust tuan rumah, satu binary hemat RAM.
// API kompatibel dengan backend Node (backend/server.mjs) yang tetap
// dipertahankan sebagai fallback. Endpoint yang butuh unkernel (library
// JS: exec/PTY/paket/monitor/RAM guest) diteruskan ke proses Node anak
// (sidecar server.mjs di port internal) yang baru dinyalakan saat pertama
// kali dibutuhkan; semua endpoint lain native Rust.
// Bind dikunci 127.0.0.1: exec/file tidak boleh terekspos LAN.
mod monitor;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FILE_MAX: u64 = 1024 * 1024;
const BODY_MAX: usize = (FILE_MAX as usize) + 65536;
const UPLOAD_MAX: usize = 64 * 1024 * 1024;
const APK_MAX: usize = 256 * 1024 * 1024;
const CONTAINERS: [&str; 5] = ["alpine", "openwrt", "tinycore", "app-contoh", "host"];
const STATE_NAMES: [&str; 6] = ["calc", "clock", "calendar", "browser", "paint", "settings"];
const RAM_STEPS: [i64; 6] = [128, 256, 384, 512, 768, 1024];

struct TdState {
    child: Option<Child>,
    log: Arc<Mutex<Vec<String>>>,
    last: Value,
}
struct App {
    root: PathBuf,
    data: PathBuf,
    sidecar_port: u16,
    sidecar: Mutex<Option<Child>>,
    td: Mutex<TdState>,
    ram_cache: Mutex<(i64, String)>, // alokasiMiB, mode (cermin state sidecar)
    containers_cache: Mutex<Option<(Instant, Value)>>,
    jobs: Mutex<Vec<DlJob>>,
    registry_lock: Mutex<()>,
    mulai: Instant,
}
type Resp = (u16, String, Vec<u8>, Vec<(String, String)>);
struct ApiErr(u16, String);
type R<T> = Result<T, ApiErr>;
fn err<T>(code: u16, msg: impl Into<String>) -> R<T> { Err(ApiErr(code, msg.into())) }

fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
fn iso_now() -> String { iso_of(now_secs()) }
fn iso_of(secs: u64) -> String {
    // Konversi unix -> ISO8601 UTC tanpa crate chrono.
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z", y, m, d, h, mi, s)
}
fn mtime_iso(p: &Path) -> Value {
    match std::fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => json!(iso_of(d.as_secs())),
            Err(_) => Value::Null,
        },
        Err(_) => Value::Null,
    }
}
fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                if let (Some(a), Some(c)) = (hex(b[i + 1]), hex(b[i + 2])) {
                    out.push((a * 16 + c) as u8); i += 3;
                } else { out.push(b[i]); i += 1; }
            }
            b'+' => { out.push(b' '); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
fn parse_query(q: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() { continue; }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        m.insert(pct_decode(k), pct_decode(v));
    }
    m
}
fn json_resp(code: u16, v: Value) -> Resp {
    (code, "application/json; charset=utf-8".into(),
     serde_json::to_string_pretty(&v).unwrap_or_default().into_bytes(), vec![])
}
fn read_json_file(p: &Path, fallback: Value) -> Value {
    std::fs::read_to_string(p).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(fallback)
}
fn write_json_file(p: &Path, v: &Value) {
    if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
    let _ = std::fs::write(p, serde_json::to_string_pretty(v).unwrap_or_default());
}
fn ensure_data(app: &App) {
    for d in ["", "Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video", "updates"] {
        let _ = std::fs::create_dir_all(app.data.join(d));
    }
}
fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            // file_type tidak mengikuti symlink (hindari loop symlink container)
            let ft = e.file_type().ok();
            if ft.map(|t| t.is_dir()).unwrap_or(false) { total += dir_size(&e.path()); }
            else if ft.map(|t| t.is_file()).unwrap_or(false) {
                if let Ok(m) = e.metadata() { total += m.len(); }
            }
        }
    }
    total
}
fn count_files(p: &Path) -> u64 {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                n += count_files(&e.path());
            } else if e.file_type().map(|t| t.is_file()).unwrap_or(false) { n += 1; }
        }
    }
    n
}
fn host_ram() -> (i64, i64) {
    // (totalMiB, bebasMiB) dari /proc/meminfo; di luar Linux 0 (jujur).
    let mut total = 0i64; let mut avail = 0i64;
    if let Ok(t) = std::fs::read_to_string("/proc/meminfo") {
        for line in t.lines() {
            let mut it = line.split_whitespace();
            match it.next() {
                Some("MemTotal:") => total = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) / 1024,
                Some("MemAvailable:") => avail = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) / 1024,
                _ => {}
            }
        }
    }
    (total, avail)
}
fn rss_mb() -> i64 {
    if let Ok(t) = std::fs::read_to_string("/proc/self/status") {
        for line in t.lines() {
            if line.starts_with("VmRSS:") {
                return line.split_whitespace().nth(1)
                    .and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) / 1024;
            }
        }
    }
    0
}
#[cfg(unix)]
fn errno_val() -> i32 {
    #[cfg(target_os = "android")]
    unsafe { *libc::__errno() }
    #[cfg(not(target_os = "android"))]
    unsafe { *libc::__errno_location() }
}
fn get_priority() -> Value {
    #[cfg(unix)]
    unsafe {
        let p = libc::getpriority(libc::PRIO_PROCESS, 0);
        if p == -1 && errno_val() != 0 { return Value::Null; }
        return json!(p);
    }
    #[allow(unreachable_code)] Value::Null
}
fn set_priority(nice: i32) -> Result<(), String> {
    #[cfg(unix)]
    unsafe {
        if libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0 { return Ok(()); }
        return Err(format!("errno {}", errno_val()));
    }
    #[allow(unreachable_code)] Err("tidak didukung di platform ini".into())
}

/* ---------- filesystem persisten bersama (traversal ditolak) ---------- */
fn safe_path(app: &App, rel: &str) -> R<(PathBuf, String)> {
    if rel.contains('\0') { return err(400, "path tidak valid"); }
    let rel = rel.replace('\\', "/");
    let mut clean: Vec<String> = vec![];
    for part in rel.split('/') {
        if part.is_empty() || part == "." { continue; }
        if part == ".." { return err(400, "path traversal ditolak"); }
        clean.push(part.to_string());
    }
    let mut abs = app.data.clone();
    for c in &clean { abs.push(c); }
    Ok((abs, clean.join("/")))
}
fn safe_existing(app: &App, rel: &str) -> R<(PathBuf, String)> {
    let (abs, clean) = safe_path(app, rel)?;
    let real = std::fs::canonicalize(&abs)
        .map_err(|_| ApiErr(404, "berkas tidak ditemukan".into()))?;
    let real_data = std::fs::canonicalize(&app.data).unwrap_or_else(|_| app.data.clone());
    if real != real_data && !real.starts_with(&real_data) {
        return err(400, "symlink keluar folder data ditolak");
    }
    Ok((real, clean))
}
fn list_files(app: &App, rel: &str) -> R<Value> {
    let (abs, clean) = safe_existing(app, rel)?;
    let mut entries: Vec<_> = std::fs::read_dir(&abs)
        .map_err(|e| ApiErr(500, e.to_string()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut items = vec![];
    for e in entries {
        let nama = e.file_name().to_string_lossy().into_owned();
        let path = if clean.is_empty() { nama.clone() } else { format!("{}/{}", clean, nama) };
        let md = e.metadata().ok();
        items.push(json!({
            "nama": nama, "path": path,
            "folder": e.path().is_dir(),
            "ukuran": md.as_ref().map(|m| m.len()).unwrap_or(0),
            "diubah": mtime_iso(&e.path()),
        }));
    }
    Ok(json!({"path": clean, "items": items}))
}
fn file_info(app: &App, rel: &str) -> R<Value> {
    let (abs, clean) = safe_existing(app, rel)?;
    let md = std::fs::metadata(&abs).map_err(|e| ApiErr(500, e.to_string()))?;
    let folder = md.is_dir();
    let (ukuran, berkas) = if folder { (dir_size(&abs), count_files(&abs)) } else { (md.len(), 0) };
    let nama = clean.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or("data");
    let ext = if folder { String::new() } else {
        Path::new(&clean).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
            .unwrap_or_default()
    };
    Ok(json!({"nama": nama, "path": clean, "folder": folder, "ekstensi": ext,
        "ukuran": ukuran, "berkas": berkas,
        "diubah": mtime_iso(&abs), "dibuat": mtime_iso(&abs)}))
}
fn valid_name(name: &str) -> R<String> {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".." || n.contains(['\\', '/', '\0']) {
        return err(400, "nama tidak valid");
    }
    Ok(n.to_string())
}
fn unique_dest(dir: &Path, nama: &str) -> String {
    let p = Path::new(nama);
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let base = if ext.is_empty() { nama.to_string() } else { nama[..nama.len() - ext.len()].to_string() };
    let mut cand = nama.to_string();
    let mut i = 1;
    while dir.join(&cand).exists() { cand = format!("{} ({}){}", base, i, ext); i += 1; }
    cand
}
fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)?.flatten() {
            copy_recursive(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else { std::fs::copy(src, dst).map(|_| ()) }
}
fn walk_files(app: &App, rel: &str, out: &mut Vec<Value>, depth: u32) {
    if depth > 4 || out.len() > 500 { return; }
    if let Ok(v) = list_files(app, rel) {
        if let Some(items) = v["items"].as_array() {
            for i in items {
                out.push(i.clone());
                if i["folder"].as_bool() == Some(true) {
                    walk_files(app, i["path"].as_str().unwrap_or(""), out, depth + 1);
                }
            }
        }
    }
}

/* ---------- notifikasi / antrean / paket tersimpan ---------- */
fn read_notifs(app: &App) -> Vec<Value> {
    read_json_file(&app.data.join("notifications.json"), json!({"notifikasi": []}))
        ["notifikasi"].as_array().cloned().unwrap_or_default()
}
fn write_notifs(app: &App, list: &[Value]) {
    ensure_data(app);
    write_json_file(&app.data.join("notifications.json"),
        &json!({"notifikasi": list.iter().take(100).collect::<Vec<_>>()}));
}
fn add_notif(app: &App, judul: &str, isi: &str, app_name: &str) -> Vec<Value> {
    let mut list = read_notifs(app);
    let judul: String = judul.chars().take(120).collect();
    // dedupe kejadian sama dalam 60 detik (waktu ISO dibandingkan kasar per menit)
    let menit = &iso_now()[..16];
    if list.iter().any(|n| n["judul"].as_str() == Some(&judul)
        && n["waktu"].as_str().map(|w| &w[..16.min(w.len())]) == Some(menit)) {
        return list;
    }
    list.insert(0, json!({
        "id": format!("{:x}{:x}", now_secs(), std::process::id()),
        "judul": judul, "isi": isi.chars().take(300).collect::<String>(),
        "app": app_name, "waktu": iso_now(), "dibaca": false }));
    write_notifs(app, &list);
    list
}
fn saved_packages(app: &App) -> Vec<String> {
    read_json_file(&app.data.join("packages.json"), json!({"packages": []}))
        ["packages"].as_array().map(|a| a.iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .filter(|s| valid_pkg(s).is_ok()).collect()).unwrap_or_default()
}
fn valid_pkg(name: &str) -> R<String> {
    let n = name.trim().to_lowercase();
    let ok = !n.is_empty() && n.len() <= 64 && !n.contains("..")
        && n.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "+_.-".contains(c));
    if !ok { return err(400, "nama paket tidak valid"); }
    Ok(n)
}
fn read_queue(app: &App) -> Vec<Value> {
    read_json_file(&app.data.join("android-queue.json"), json!({"antrean": []}))
        ["antrean"].as_array().cloned().unwrap_or_default()
}
fn write_queue(app: &App, q: &[Value]) {
    ensure_data(app);
    write_json_file(&app.data.join("android-queue.json"), &json!({"antrean": q}));
}
fn queue_add(app: &App, entry: Value) -> Vec<Value> {
    let mut q = read_queue(app);
    if let Some(i) = q.iter().position(|x| x["nama"] == entry["nama"]) {
        if let (Some(old), Some(new)) = (q[i].as_object_mut(), entry.as_object()) {
            for (k, v) in new { old.insert(k.clone(), v.clone()); }
        }
    } else { q.push(entry); }
    write_queue(app, &q);
    q
}
fn parse_apk(buf: &[u8]) -> Value {
    let mut info = json!({"zipValid": false, "entri": 0, "manifest": false,
        "dex": [], "abi": [], "arsc": false, "tandaTangan": []});
    if buf.len() < 22 { return info; }
    let u16le = |o: usize| u16::from_le_bytes([buf[o], buf[o + 1]]) as usize;
    let u32le = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]) as usize;
    let mut eocd: Option<usize> = None;
    let start = buf.len().saturating_sub(65558);
    for i in (start..=buf.len() - 22).rev() {
        if u32le(i) == 0x06054b50 { eocd = Some(i); break; }
    }
    let eocd = match eocd { Some(v) => v, None => return info };
    let count = u16le(eocd + 10);
    let mut off = u32le(eocd + 16);
    info["zipValid"] = json!(true);
    info["entri"] = json!(count);
    let (mut dex, mut abi, mut sig) = (vec![], vec![], vec![]);
    for _ in 0..count {
        if off + 46 > buf.len() || u32le(off) != 0x02014b50 { break; }
        let (nl, el, cl) = (u16le(off + 28), u16le(off + 30), u16le(off + 32));
        if off + 46 + nl > buf.len() { break; }
        let name = String::from_utf8_lossy(&buf[off + 46..off + 46 + nl]).into_owned();
        if name == "AndroidManifest.xml" { info["manifest"] = json!(true); }
        if name.starts_with("classes") && name.ends_with(".dex")
            && name[7..name.len() - 4].chars().all(|c| c.is_ascii_digit()) { dex.push(name.clone()); }
        if let Some(rest) = name.strip_prefix("lib/") {
            if let Some(a) = rest.split('/').next() {
                if !abi.contains(&a.to_string()) { abi.push(a.to_string()); }
            }
        }
        if name == "resources.arsc" { info["arsc"] = json!(true); }
        let up = name.to_uppercase();
        if up.starts_with("META-INF/")
            && [".RSA", ".DSA", ".EC", ".SF"].iter().any(|e| up.ends_with(e)) { sig.push(name.clone()); }
        off += 46 + nl + el + cl;
    }
    info["dex"] = json!(dex); info["abi"] = json!(abi); info["tandaTangan"] = json!(sig);
    info
}

/* ---------- container / status ---------- */
fn containers(app: &App) -> Value {
    if let Some((t, c)) = app.containers_cache.lock().unwrap().clone() {
        if t.elapsed() < Duration::from_secs(60) { return c; } // ukuran dihitung ulang
    }
    let opt = app.root.join("buildroot/overlay/opt");
    let mut names: Vec<String> = std::fs::read_dir(&opt).map(|rd| rd.flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    let roles: HashMap<&str, (&str, &str)> = [
        ("alpine", ("OS Linux utama", "apk")),
        ("app-contoh", ("container aplikasi contoh", "apk")),
        ("openwrt", ("jaringan minimal", "opkg")),
        ("tinycore", ("sistem ringan minimal", "tce")),
    ].into_iter().collect();
    let list: Vec<Value> = names.iter().map(|name| {
        let dir = opt.join(name);
        let osr = std::fs::read_to_string(dir.join("etc/os-release")).unwrap_or_default();
        let get = |k: &str| osr.lines().find_map(|l| l.strip_prefix(k))
            .map(|v| v.trim().trim_matches('"').to_string()).unwrap_or_default();
        let (peran, paket) = roles.get(name.as_str()).copied().unwrap_or(("container", ""));
        let versi = { let v = get("VERSION_ID="); if v.is_empty() { get("VERSION=") } else { v } };
        let os_nama = { let n = get("NAME="); if n.is_empty() { name.clone() } else { n } };
        json!({"nama": name, "path": format!("/opt/{}", name),
            "os": os_nama,
            "versi": versi,
            "ukuranMB": (dir_size(&dir) as f64 / 104857.6).round() / 10.0,
            "peran": peran, "manajerPaket": paket,
            "host": if name == "app-contoh" { Value::Null } else { json!(name) },
            "alamat": if name == "app-contoh" { Value::Null } else { json!("127.0.0.1") }})
    }).collect();
    let v = json!(list);
    *app.containers_cache.lock().unwrap() = Some((Instant::now(), v.clone()));
    v
}
fn jaringan_lokal(app: &App) -> Value {
    let f = app.root.join("buildroot/overlay/etc/aster-net");
    if let Ok(t) = std::fs::read_to_string(&f) {
        let list: Vec<Value> = t.lines().filter(|l| !l.trim().is_empty()).map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            json!({"nama": p.first().copied().unwrap_or(""),
                   "alamat": p.get(1).copied().unwrap_or(""),
                   "peran": p.get(2).copied().unwrap_or("")})
        }).collect();
        if !list.is_empty() { return json!(list); }
    }
    json!([
        {"nama":"alpine","alamat":"127.0.0.1","peran":"utama"},
        {"nama":"openwrt","alamat":"127.0.0.1","peran":"jaringan"},
        {"nama":"tinycore","alamat":"127.0.0.1","peran":"ringan"},
        {"nama":"android","alamat":"127.0.0.1","peran":"apk"}])
}
fn sidecar_running(app: &App) -> bool {
    let mut g = app.sidecar.lock().unwrap();
    match g.as_mut() {
        Some(c) => match c.try_wait() { Ok(None) => true, _ => { *g = None; false } },
        None => false,
    }
}
fn status(app: &App) -> Value {
    let (alokasi, mode) = app.ram_cache.lock().unwrap().clone();
    let vm_hidup = sidecar_running(app);
    json!({
        "nama": "AsterOS", "versi": "0.1", "build": "asteros-0.1-webos",
        "backend": "terhubung",
        "kernel": {"nama":"unkernel","versi":"0.3.0","linux":"7.3.8+","arsitektur":"aarch64","format":"WASM"},
        "host": {"nama":"Buildroot","peran":"host/container runtime kosongan","init":"kw-init","loopback":"aktif sejak boot"},
        "linuxUtama": {"nama":"Alpine Linux","versi":"3.24.4","manajerPaket":"apk","container":"alpine"},
        "android": merge(json!({"nama":"Tinydroid","api":30}), tinydroid_status(app)),
        "zram": {"aktif": if vm_hidup { Value::Null } else { json!(false) },
            "targetMB": zram_target(app, alokasi), "ukuranMB": zram_target(app, alokasi),
            "algoritma": os_settings(app)["linux"]["zramAlgo"],"perangkat":"/dev/zram0",
            "catatan":"target 50% alokasi RAM guest; aktif/ukuran asli hanya dari /api/ram/adaptive setelah VM boot"},
        "ram": {"alokasiMiB": alokasi, "mode": mode, "langkahMiB": RAM_STEPS, "endpoint": "/api/ram/adaptive"},
        "bootMs": Value::Null, "ramGuestMB": Value::Null,
        "catatanMetrik": "bootMs/RAM guest asli di /api/monitor?guest=1, bukan angka historis",
        "terminal": {"asli":true,"pty":true,"vmHidup":vm_hidup,"container":CONTAINERS,
            "timeoutDetik":20,"catatan":"Sesi PTY persisten per container: cd/variabel bertahan. VM unkernel jalan di sidecar Node yang dinyalakan saat dibutuhkan."},
        "filesystem": {"persisten":true,"folder":"data/","maksBerkasKB":FILE_MAX/1024,
            "mountGuest":"/mnt/aster (di tiap container Linux), /sdcard/Computer (Tinydroid)",
            "cacheApk":"data/.apk-cache persisten"},
        "containers": containers(app),
        "jaringanLokal": jaringan_lokal(app),
        "jaringanCatatan": "Container Linux saling sapa lewat loopback aster-net (alpine/openwrt/tinycore -> 127.0.0.1). APK di Tinydroid menjangkau host sebagai 10.0.2.2, jadi jalur APK<->Alpine adalah http://10.0.2.2:8787/api/* (backend meneruskan ke /api/exec dan /api/files); socket langsung ke container unkernel tidak tersedia."
    })
}
fn merge(mut a: Value, b: Value) -> Value {
    if let (Some(x), Some(y)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in y { x.insert(k.clone(), v.clone()); }
    }
    a
}


/* ---------- Pengaturan OS persisten (data/os-settings.json, sama dgn Node) ---------- */
fn os_default() -> Value {
    json!({"linux": {"ramMiB":256,"ramMode":"manual","zramMiB":0,"zramAlgo":"lz4",
            "swappiness":60,"cpus":1,"containerAktif":"alpine",
            "jaringan":{"eth0":true,"dns":"10.0.2.3"}},
        "android": {"resolusi":"1280x720","dpi":240,"ramSaranMiB":1024,
            "locale":"id-ID","sim":"id","share":"","adbPort":5555,"servePort":18080}})
}
fn sanitize_os(raw: &Value) -> Value {
    let mut d = os_default();
    let clamp = |v: &Value, lo: i64, hi: i64| -> Option<i64> {
        v.as_i64().or_else(|| v.as_f64().map(|x| x.round() as i64))
            .map(|x| x.clamp(lo, hi)) };
    if let Some(l) = raw["linux"].as_object() {
        let dl = d["linux"].as_object_mut().unwrap();
        if let Some(x) = l.get("ramMiB").and_then(|v| v.as_i64()) {
            if RAM_STEPS.contains(&x) { dl["ramMiB"] = json!(x); } }
        if let Some(x) = l.get("ramMode").and_then(|v| v.as_str()) {
            if ["auto","manual"].contains(&x) { dl["ramMode"] = json!(x); } }
        if let Some(x) = l.get("zramMiB").and_then(|v| clamp(v, 0, 1024)) { dl["zramMiB"] = json!(x); }
        if let Some(x) = l.get("zramAlgo").and_then(|v| v.as_str()) {
            if ["lz4","zstd","lzo","lzo-rle"].contains(&x) { dl["zramAlgo"] = json!(x); } }
        if let Some(x) = l.get("swappiness").and_then(|v| clamp(v, 0, 200)) { dl["swappiness"] = json!(x); }
        if let Some(x) = l.get("cpus").and_then(|v| clamp(v, 1, 4)) { dl["cpus"] = json!(x); }
        if let Some(x) = l.get("containerAktif").and_then(|v| v.as_str()) {
            if CONTAINERS.contains(&x) { dl["containerAktif"] = json!(x); } }
        if let Some(j) = l.get("jaringan").and_then(|v| v.as_object()) {
            let dj = dl["jaringan"].as_object_mut().unwrap();
            if let Some(x) = j.get("eth0").and_then(|v| v.as_bool()) { dj["eth0"] = json!(x); }
            if let Some(x) = j.get("dns").and_then(|v| v.as_str()) {
                let parts: Vec<&str> = x.split('.').collect();
                if parts.len() == 4 && parts.iter().all(|q| q.parse::<u8>().is_ok()) {
                    dj["dns"] = json!(x); } }
        }
    }
    if let Some(a) = raw["android"].as_object() {
        let da = d["android"].as_object_mut().unwrap();
        if let Some(x) = a.get("resolusi").and_then(|v| v.as_str()) {
            let ok = x.split_once('x').map(|(w, h)|
                w.len() >= 3 && h.len() >= 3
                && w.chars().all(|c| c.is_ascii_digit())
                && h.chars().all(|c| c.is_ascii_digit())).unwrap_or(false);
            if ok { da["resolusi"] = json!(x); } }
        if let Some(x) = a.get("dpi").and_then(|v| clamp(v, 120, 640)) { da["dpi"] = json!(x); }
        if let Some(x) = a.get("ramSaranMiB").and_then(|v| clamp(v, 256, 8192)) { da["ramSaranMiB"] = json!(x); }
        if let Some(x) = a.get("locale").and_then(|v| v.as_str()) {
            if x.len() == 5 && x.as_bytes()[2] == b'-' { da["locale"] = json!(x); } }
        if let Some(x) = a.get("sim").and_then(|v| v.as_str()) {
            if x.len() == 2 && x.chars().all(|c| c.is_ascii_lowercase()) { da["sim"] = json!(x); } }
        if let Some(x) = a.get("share").and_then(|v| v.as_str()) {
            da["share"] = json!(x.chars().take(200).collect::<String>()); }
        for k in ["adbPort", "servePort"] {
            if let Some(x) = a.get(k).and_then(|v| clamp(v, 1024, 65535)) { da[k] = json!(x); } }
    }
    d
}
fn os_settings(app: &App) -> Value {
    sanitize_os(&read_json_file(&app.data.join("os-settings.json"), json!({})))
}
fn save_os_settings(app: &App, v: &Value) {
    ensure_data(app);
    write_json_file(&app.data.join("os-settings.json"), &sanitize_os(v));
}
fn zram_target(app: &App, alokasi: i64) -> i64 {
    let z = os_settings(app)["linux"]["zramMiB"].as_i64().unwrap_or(0);
    if z > 0 { z } else { alokasi / 2 }
}
fn os_settings_status_native(app: &App) -> Value {
    let set = os_settings(app);
    let (alokasi, mode) = app.ram_cache.lock().unwrap().clone();
    let (total, bebas) = host_ram();
    let antrean: Vec<Value> = read_queue(app).iter().map(|a| json!({
        "nama": a["nama"], "packageId": a["packageId"], "versi": a["versi"],
        "ukuran": a["ukuran"], "sumber": a["sumber"], "status": a["status"],
        "terakhirDicoba": a["terakhirDicoba"] })).collect();
    json!({"waktu": iso_now(), "berkas": "data/os-settings.json",
        "linux": {"pengaturan": set["linux"], "vmHidup": sidecar_running(app),
            "alokasiMiB": alokasi, "ramMode": mode, "langkahRamMiB": RAM_STEPS,
            "zramTargetMiB": zram_target(app, alokasi),
            "host": {"totalMiB": total, "bebasMiB": bebas,
                     "terpakaiMiB": total - bebas,
                     "persenBebas": if total > 0 {
                         (1000.0 * bebas as f64 / total as f64).round() / 10.0 } else { 0.0 }},
            "guest": {"boot": false, "totalMiB": Value::Null,
                "catatan": "VM belum boot; status native tidak mem-boot VM"},
            "aktual": Value::Null,
            "containers": containers(app), "jaringanLokal": jaringan_lokal(app),
            "paketTersimpan": saved_packages(app),
            "catatan": "VM/sidecar belum jalan: pengaturan tersimpan diterapkan saat boot; nilai aktual guest muncul setelah VM hidup"},
        "android": {"pengaturan": set["android"], "tinydroid": tinydroid_status(app),
            "antrean": antrean,
            "jaringan": {"hostDariApk":"10.0.2.2","backendDariApk":"http://10.0.2.2:8787",
                "adb": format!("127.0.0.1:{}", set["android"]["adbPort"].as_i64().unwrap_or(5555)),
                "folderBersama":"/sdcard/Computer"},
            "catatan": "locale/sim/share/adbPort/servePort diterapkan sebagai flag saat Tinydroid start berikutnya; resolusi/DPI/RAM hanya saran tersimpan"}})
}

/* ---------- Tinydroid (spawn dari Rust) ---------- */
fn tinydroid_port(app: &App) -> u16 {
    std::env::var("ASTER_TINYDROID_PORT").ok().and_then(|v| v.parse().ok())
        .unwrap_or_else(|| os_settings(app)["android"]["servePort"].as_u64().unwrap_or(18080) as u16)
}
fn find_tinydroid(app: &App) -> Option<PathBuf> {
    let mut cands = vec![];
    if let Ok(p) = std::env::var("ASTER_TINYDROID") { cands.push(PathBuf::from(p)); }
    if let Some(ws) = app.root.parent() {
        cands.push(ws.join("tinydroid/tinydroid-linux-x86_64/tinydroid"));
    }
    cands.push(app.root.join("tinydroid/tinydroid"));
    cands.push(app.root.join("tinydroid/tinydroid.exe"));
    cands.into_iter().find(|c| c.exists())
}
fn tinydroid_version(bin: &Path) -> String {
    if let Some(grand) = bin.parent().and_then(|p| p.parent()) {
        if let Ok(rd) = std::fs::read_dir(grand) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(i) = n.find("tinydroid-v") {
                    let v: String = n[i + 11..].chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                    if !v.is_empty() { return v; }
                }
            }
        }
    }
    String::new()
}
fn tinydroid_status(app: &App) -> Value {
    let bin = find_tinydroid(app);
    let mut td = app.td.lock().unwrap();
    let berjalan = match td.child.as_mut() {
        Some(c) => matches!(c.try_wait(), Ok(None)),
        None => false,
    };
    if !berjalan { td.child = None; }
    let pid = if berjalan { td.child.as_ref().map(|c| c.id()) } else { None };
    let port = tinydroid_port(app);
    let log: Vec<String> = td.log.lock().unwrap().iter().rev().take(12)
        .cloned().collect::<Vec<_>>().into_iter().rev().collect();
    let catatan = if bin.is_none() {
        "Biner Tinydroid tidak ditemukan. Taruh di workspace/tinydroid/ atau set ASTER_TINYDROID ke path binernya."
    } else if berjalan {
        "Tinydroid berjalan; layar Android di urlLayar, adb di 127.0.0.1:5555."
    } else if td.last["ok"] == json!(false) {
        "Tinydroid terdeteksi tapi start terakhir ditolak/gagal — lihat alasan asli di percobaanTerakhir."
    } else {
        "Tinydroid terdeteksi, belum dijalankan. Tombol Pasang & jalankan memanggilnya sungguhan."
    };
    json!({"terintegrasi": true, "terdeteksi": bin.is_some(), "api": 30,
        "versi": bin.as_ref().map(|b| tinydroid_version(b)).unwrap_or_default(),
        "biner": bin.as_ref().map(|b| b.to_string_lossy().into_owned()),
        "berjalan": berjalan, "pid": pid, "port": port,
        "urlLayar": if berjalan { json!(format!("http://127.0.0.1:{}/", port)) } else { Value::Null },
        "percobaanTerakhir": td.last, "log": log, "catatan": catatan,
        "pengaturan": os_settings(app)["android"],
        "diterapkanSaatStart": ["--serve (servePort)","--adb (adbPort)","--sim","--locale","--share","--net"],
        "hanyaSaran": {"resolusi": os_settings(app)["android"]["resolusi"],
            "dpi": os_settings(app)["android"]["dpi"],
            "ramSaranMiB": os_settings(app)["android"]["ramSaranMiB"],
            "catatan": "flag resolusi/DPI/RAM Tinydroid tidak terdokumentasi yang kami ketahui — tersimpan sebagai saran, TIDAK diklaim diterapkan"}})
}
fn http_get_ok(port: u16) -> bool {
    let addr = format!("127.0.0.1:{}", port);
    if let Ok(mut s) = TcpStream::connect_timeout(
        &addr.parse().unwrap(), Duration::from_millis(800)) {
        let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
        let _ = s.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n");
        let mut buf = [0u8; 64];
        if let Ok(n) = s.read(&mut buf) {
            let t = String::from_utf8_lossy(&buf[..n]);
            return t.contains(" 200") || t.contains(" 3") || t.contains(" 404");
        }
    }
    false
}
fn start_tinydroid(app: &App, apk: Option<&Path>) -> Value {
    {
        let td = app.td.lock().unwrap();
        if td.child.is_some() {
            drop(td);
            let st = tinydroid_status(app);
            if st["berjalan"] == json!(true) {
                return merge(json!({"ok": true, "sudahBerjalan": true}), st);
            }
        }
    }
    let bin = match find_tinydroid(app) {
        Some(b) => b,
        None => {
            let alasan = "biner Tinydroid tidak ditemukan (set ASTER_TINYDROID)";
            app.td.lock().unwrap().last = json!({"ok": false, "waktu": iso_now(),
                "apk": apk.map(|p| p.to_string_lossy().into_owned()), "alasan": alasan});
            return merge(json!({"ok": false, "error": alasan}), tinydroid_status(app));
        }
    };
    let port = tinydroid_port(app);
    let set = os_settings(app);
    let a = &set["android"];
    let share_rel = a["share"].as_str().unwrap_or("").trim_start_matches('/');
    let share_dir = if share_rel.is_empty() { app.data.clone() }
        else { app.data.join(share_rel) };
    let mut args: Vec<String> = vec!["--serve".into(), port.to_string(), "--net".into(),
        "--adb".into(), a["adbPort"].as_i64().unwrap_or(5555).to_string(),
        "--sim".into(), a["sim"].as_str().unwrap_or("id").into(),
        "--locale".into(), a["locale"].as_str().unwrap_or("id-ID").into(),
        "--share".into(), share_dir.to_string_lossy().into_owned()];
    if let Some(p) = apk { args.push("--app".into()); args.push(p.to_string_lossy().into_owned()); }
    let log = Arc::new(Mutex::new(vec![format!("$ tinydroid {}", args.join(" "))]));
    let mut cmd = Command::new(&bin);
    cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(d) = bin.parent() { cmd.current_dir(d); }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let alasan = format!("spawn Tinydroid gagal: {}", e);
            app.td.lock().unwrap().last = json!({"ok": false, "waktu": iso_now(),
                "apk": apk.map(|p| p.to_string_lossy().into_owned()), "alasan": alasan});
            return merge(json!({"ok": false, "error": alasan}), tinydroid_status(app));
        }
    };
    for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
                   child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)] {
        if let Some(s) = stream {
            let log2 = log.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    let l = line.trim();
                    if !l.is_empty() {
                        let mut g = log2.lock().unwrap();
                        g.push(l.chars().take(300).collect());
                        let n = g.len();
                        if n > 60 { g.drain(..n - 60); }
                    }
                }
            });
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ok = false;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) { break; }
        if http_get_ok(port) { ok = true; break; }
        if Instant::now() > deadline { break; }
        std::thread::sleep(Duration::from_millis(400));
    }
    if ok {
        let mut td = app.td.lock().unwrap();
        td.child = Some(child); td.log = log;
        td.last = json!({"ok": true, "waktu": iso_now(),
            "apk": apk.map(|p| p.to_string_lossy().into_owned()),
            "alasan": format!("layar Tinydroid menjawab di port {}", port)});
        drop(td);
        return merge(json!({"ok": true}), tinydroid_status(app));
    }
    let exited = matches!(child.try_wait(), Ok(Some(_)));
    let alasan = {
        let g = log.lock().unwrap();
        let rest: Vec<&String> = g.iter().skip(1).collect();
        if !rest.is_empty() {
            rest.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" | ")
        } else if exited { "proses keluar tanpa pesan".into() }
        else { "layar tidak menjawab dalam 10 detik".into() }
    };
    let _ = child.kill();
    {
        let mut td = app.td.lock().unwrap();
        td.child = None; td.log = log;
        td.last = json!({"ok": false, "waktu": iso_now(),
            "apk": apk.map(|p| p.to_string_lossy().into_owned()), "alasan": alasan});
    }
    merge(json!({"ok": false, "error": alasan}), tinydroid_status(app))
}

/* ---------- fetch eksternal lewat curl (TLS+proxy env ditangani curl) ---------- */
struct CurlOut { code: u16, ctype: String, final_url: String, body: Vec<u8> }
fn curl_fetch(url: &str, method: &str, json_body: Option<&str>, max_bytes: usize,
              follow: bool, timeout_s: u64) -> R<CurlOut> {
    let tmp = std::env::temp_dir().join(format!("aster-curl-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--max-time", &timeout_s.to_string(),
              "--max-filesize", &max_bytes.to_string(),
              "-o", &tmp.to_string_lossy(),
              "-w", "%{http_code}\n%{content_type}\n%{url_effective}",
              "-A", "AsterOS-Browser/0.1"]);
    if follow { cmd.arg("-L"); } else { cmd.args(["--max-redirs", "0"]); }
    if method == "POST" {
        cmd.args(["-X", "POST", "-H", "content-type: application/json"]);
        if let Some(b) = json_body { cmd.args(["-d", b]); }
    }
    cmd.arg(url);
    let out = cmd.output().map_err(|e| ApiErr(502, format!("curl gagal jalan: {}", e)))?;
    let meta = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut it = meta.lines();
    let code: u16 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let ctype = it.next().unwrap_or("").to_string();
    let final_url = it.next().unwrap_or(url).to_string();
    let body = std::fs::read(&tmp).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);
    if code == 0 {
        return err(502, format!("fetch gagal: {}",
            String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>()));
    }
    if body.len() > max_bytes { return err(413, "respons terlalu besar"); }
    Ok(CurlOut { code, ctype, final_url, body })
}
fn curl_json(url: &str, method: &str, body: Option<&str>) -> R<Value> {
    let r = curl_fetch(url, method, body, 64 * 1024 * 1024, true, 30)?;
    if r.code >= 400 { return err(502, format!("HTTP {} dari {}", r.code, url)); }
    serde_json::from_slice(&r.body).map_err(|_| ApiErr(502, "respons bukan JSON".into()))
}
fn hostname_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = if host.starts_with('[') {
        host.split(']').next().unwrap_or(host)
    } else { host.split(':').next().unwrap_or(host) };
    Some(host.trim_matches(['[', ']']).to_lowercase())
}
fn url_aman(target: &str) -> Option<String> {
    if !(target.starts_with("http://") || target.starts_with("https://")) { return None; }
    let hn = hostname_of(target)?;
    if hn == "localhost" || hn.ends_with(".local") || hn.starts_with("127.")
        || hn.starts_with("10.") || hn.starts_with("192.168.")
        || hn == "::1" || hn == "0.0.0.0" { return None; }
    if let Some(rest) = hn.strip_prefix("172.") {
        if let Ok(n) = rest.split('.').next().unwrap_or("").parse::<u32>() {
            if (16..=31).contains(&n) { return None; }
        }
    }
    Some(target.to_string())
}
fn ip_privat(ip: &str) -> bool {
    let ip = ip.to_lowercase();
    let ip = ip.strip_prefix("::ffff:").unwrap_or(&ip);
    if let Ok(v4) = ip.parse::<std::net::Ipv4Addr>() {
        let o = v4.octets();
        return o[0] == 0 || o[0] == 10 || o[0] == 127
            || (o[0] == 169 && o[1] == 254)
            || (o[0] == 172 && (16..=31).contains(&o[1]))
            || (o[0] == 192 && o[1] == 168)
            || (o[0] == 100 && (64..=127).contains(&o[1]))
            || o[0] >= 240 || (o[0] == 192 && o[1] == 0)
            || (o[0] == 198 && o[1] == 51) || (o[0] == 203 && o[1] == 0);
    }
    if ip.contains(':') {
        return ip == "::1" || ip == "::" || ip.starts_with("fe8") || ip.starts_with("fe9")
            || ip.starts_with("fea") || ip.starts_with("feb")
            || ip.starts_with("fc") || ip.starts_with("fd") || ip.starts_with("ff");
    }
    true
}
fn assert_url_publik(url: &str) -> R<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return err(400, "hanya URL http/https");
    }
    let hn = hostname_of(url).unwrap_or_default();
    let hn = hn.trim_end_matches('.');
    if hn == "localhost" || hn.ends_with(".localhost") || hn.ends_with(".local")
        || hn.ends_with(".internal") || hn.ends_with(".home.arpa") {
        return err(403, format!("alamat lokal ditolak: {}", hn));
    }
    if hn.parse::<std::net::IpAddr>().is_ok() {
        if ip_privat(hn) { return err(403, format!("IP privat/reserved ditolak: {}", hn)); }
        return Ok(());
    }
    match format!("{}:80", hn).to_socket_addrs() {
        Ok(addrs) => {
            for a in addrs {
                let ip = a.ip().to_string();
                let fake = ip.starts_with("198.18.") || ip.starts_with("198.19.");
                if !fake && ip_privat(&ip) {
                    return err(403, format!("DNS {} mengarah ke IP privat {}, ditolak", hn, ip));
                }
            }
            Ok(())
        }
        Err(_) => err(502, format!("DNS tidak menemukan: {}", hn)),
    }
}
fn fetch_publik(url_awal: &str, max_bytes: usize) -> R<(String, String)> {
    // (urlAkhir, teks); redirect manual agar tiap hop dicek SSRF.
    let mut u = url_awal.to_string();
    for _ in 0..=5 {
        assert_url_publik(&u)?;
        let tmp = std::env::temp_dir().join(format!("aster-webapp-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
        let out = Command::new("curl")
            .args(["-sS", "--max-time", "10", "--max-redirs", "0",
                   "--max-filesize", &max_bytes.to_string(),
                   "-o", &tmp.to_string_lossy(),
                   "-w", "%{http_code}\n%{redirect_url}",
                   "-A", "AsterOS-WebApp/0.1", &u])
            .output().map_err(|e| ApiErr(502, format!("fetch gagal: {}", e)))?;
        let meta = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut it = meta.lines();
        let code: u16 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let redirect = it.next().unwrap_or("").to_string();
        let body = std::fs::read(&tmp).unwrap_or_default();
        let _ = std::fs::remove_file(&tmp);
        if [301, 302, 303, 307, 308].contains(&code) {
            if redirect.is_empty() { return err(502, "redirect tanpa Location"); }
            u = resolve_url(&u, &redirect);
            continue;
        }
        if code == 0 || code >= 400 {
            return err(502, format!("HTTP {} dari {}", code,
                hostname_of(&u).unwrap_or_default()));
        }
        if body.len() > max_bytes { return err(413, "respons terlalu besar"); }
        return Ok((u, String::from_utf8_lossy(&body).into_owned()));
    }
    err(502, "redirect terlalu banyak")
}
fn resolve_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") { return rel.to_string(); }
    let scheme = base.split("://").next().unwrap_or("https");
    let host = hostname_of(base).unwrap_or_default();
    // port bila ada di base
    let authority = base.split("://").nth(1).unwrap_or("")
        .split(['/', '?', '#']).next().unwrap_or(&host).to_string();
    if let Some(r) = rel.strip_prefix("//") { return format!("{}://{}", scheme, r); }
    if rel.starts_with('/') { return format!("{}://{}{}", scheme, authority, rel); }
    let path = base.split("://").nth(1).unwrap_or("")
        .split(['?', '#']).next().unwrap_or("");
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "/",
    };
    // path di sini mulai dari host; buang segmen host
    let dir = match dir.find('/') {
        Some(i) => &dir[i..],
        None => "/",
    };
    format!("{}://{}{}{}", scheme, authority, dir, rel)
}

/* ---------- Browser Servo/Chromium (spawn dari Rust) ---------- */
fn servo_bin(app: &App) -> PathBuf {
    std::env::var("ASTER_SERVO").map(PathBuf::from)
        .unwrap_or_else(|_| app.root.join("servo/servoshell"))
}
fn chromium_bin(app: &App) -> PathBuf {
    std::env::var("ASTER_CHROMIUM").map(PathBuf::from)
        .unwrap_or_else(|_| app.root.join("chromium/chrome-headless-shell-linux64/chrome-headless-shell"))
}
fn browser_status(app: &App) -> Value {
    let servo_ada = servo_bin(app).exists();
    let chr_ada = chromium_bin(app).exists();
    json!({
        "servo": {"terdeteksi": servo_ada,
            "biner": if servo_ada { json!(servo_bin(app).to_string_lossy()) } else { Value::Null },
            "catatan": if servo_ada {
                "Servo asli (servoshell headless di host) render halaman jadi gambar; klik/ketik belum diteruskan, mode proxy tetap untuk interaksi."
            } else {
                "Biner Servo tidak ditemukan di asteros/servo/servoshell (set ASTER_SERVO). Mode proxy tetap jalan." }},
        "chromium": {"terdeteksi": chr_ada,
            "biner": if chr_ada { json!("asteros/chromium/chrome-headless-shell") } else { Value::Null },
            "catatan": if chr_ada {
                "Chromium headless asli (Blink+V8) render halaman jadi gambar; JS modern penuh, klik/ketik + audio belum diteruskan."
            } else {
                "Biner Chromium tidak ditemukan (set ASTER_CHROMIUM / unduh chrome-headless-shell ke asteros/chromium/). Mode Host/Proxy/Servo tetap jalan." }},
        "host": {"aktif": true, "catatan": "Mode Host memakai WebView/WebKit mesin OS host lewat iframe; situs yang menolak iframe jatuh ke Proxy/Servo/Chromium."},
        "proxy": {"aktif": true, "catatan": "Proxy backend + webview host untuk interaksi; alamat lokal/pribadi ditolak."}
    })
}
fn servo_render(app: &App, target: &str, w: u32, h: u32) -> R<Vec<u8>> {
    let u = url_aman(target)
        .ok_or_else(|| ApiErr(400, "URL tidak valid / alamat lokal ditolak".into()))?;
    let bin = servo_bin(app);
    if !bin.exists() {
        return err(503, "Biner Servo tidak ditemukan di asteros/servo/servoshell (set ASTER_SERVO). Mode proxy tetap jalan.");
    }
    ensure_data(app);
    let out = app.data.join(format!(".servo-{}.png", now_secs() * 1000));
    let mut child = Command::new(&bin)
        .args(["--headless", &format!("--window-size={}x{}", w, h),
               "-o", &out.to_string_lossy(), &u])
        .env("XDG_RUNTIME_DIR", "/tmp")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
        .spawn().map_err(|e| ApiErr(502, format!("Servo gagal jalan: {}", e)))?;
    let mulai = Instant::now();
    let deadline = mulai + Duration::from_secs(45);
    let (mut last_size, mut stable) = (-1i64, 0);
    loop {
        std::thread::sleep(Duration::from_millis(700));
        let size = std::fs::metadata(&out).map(|m| m.len() as i64).unwrap_or(-1);
        if size > 1000 && size == last_size && mulai.elapsed() > Duration::from_secs(6) {
            stable += 1;
            if stable >= 2 { break; }
        } else { stable = 0; }
        last_size = size;
        if matches!(child.try_wait(), Ok(Some(_))) && size <= 1000 { break; }
        if Instant::now() > deadline { break; }
    }
    let buf = std::fs::read(&out).unwrap_or_default();
    let _ = child.kill();
    let _ = std::fs::remove_file(&out);
    if buf.len() <= 1000 { return err(502, "Servo gagal render: tidak ada gambar"); }
    Ok(buf)
}
// Proxy forward lokal untuk Chromium bila egress ber-auth (env https_proxy):
// kredensial upstream tidak pernah dikirim ke shell/log.
fn local_forward_proxy() -> Option<u16> {
    let raw = std::env::var("https_proxy").or_else(|_| std::env::var("HTTPS_PROXY")).ok()?;
    let rest = raw.split("://").nth(1)?;
    let (userinfo, hostport) = rest.rsplit_once('@')?;
    if userinfo.is_empty() { return None; }
    let auth = base64_encode(pct_decode(userinfo).as_bytes());
    let upstream = hostport.trim_end_matches('/').to_string();
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if let Ok(cli) = stream {
                let (up, auth) = (upstream.clone(), auth.clone());
                std::thread::spawn(move || forward_conn(cli, &up, &auth));
            }
        }
    });
    Some(port)
}
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}
fn forward_conn(mut cli: TcpStream, upstream: &str, auth: &str) {
    let mut reader = BufReader::new(match cli.try_clone() { Ok(s) => s, Err(_) => return });
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() { return; }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 { return; }
    let (method, target) = (parts[0], parts[1]);
    // baca sisa header
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => { if line == "\r\n" || line == "\n" { break; } headers.push_str(&line); }
            Err(_) => return,
        }
    }
    let mut up = match TcpStream::connect(upstream) { Ok(s) => s, Err(_) => return };
    if method == "CONNECT" {
        let req = format!("CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: Basic {}\r\nProxy-Connection: keep-alive\r\n\r\n",
            target, target, auth);
        if up.write_all(req.as_bytes()).is_err() { return; }
        let mut up_reader = BufReader::new(match up.try_clone() { Ok(s) => s, Err(_) => return });
        let mut status = String::new();
        if up_reader.read_line(&mut status).is_err() || !status.contains(" 200") {
            let _ = cli.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
            return;
        }
        loop {
            let mut line = String::new();
            match up_reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => if line == "\r\n" || line == "\n" { break; },
                Err(_) => return,
            }
        }
        let _ = cli.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
        relay(cli, up);
    } else {
        let host = hostname_of(target).unwrap_or_default();
        let req = format!("{} {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: Basic {}\r\n{}\r\n",
            method, target, host, auth,
            headers.lines().filter(|l| !l.to_lowercase().starts_with("host:"))
                .collect::<Vec<_>>().join("\r\n"));
        if up.write_all(req.as_bytes()).is_err() { return; }
        relay(cli, up);
    }
}
fn relay(a: TcpStream, b: TcpStream) {
    if let (Ok(mut a2), Ok(mut b2)) = (a.try_clone(), b.try_clone()) {
        std::thread::spawn(move || { let _ = std::io::copy(&mut a2, &mut b2); });
    }
    let (mut a, mut b) = (a, b);
    let _ = std::io::copy(&mut b, &mut a);
}
fn chromium_render(app: &App, target: &str, w: u32, h: u32) -> R<Vec<u8>> {
    let u = url_aman(target)
        .ok_or_else(|| ApiErr(400, "URL tidak valid / alamat lokal ditolak".into()))?;
    let bin = chromium_bin(app);
    if !bin.exists() {
        return err(503, "Biner Chromium tidak ditemukan (set ASTER_CHROMIUM / unduh chrome-headless-shell ke asteros/chromium/). Mode Host/Proxy/Servo tetap jalan.");
    }
    ensure_data(app);
    let out = app.data.join(format!(".chromium-{}.png", now_secs() * 1000));
    let mut args: Vec<String> = ["--no-sandbox", "--disable-gpu", "--hide-scrollbars",
        "--disable-dev-shm-usage",
        &format!("--window-size={},{}", w, h),
        "--virtual-time-budget=7000",
        &format!("--screenshot={}", out.to_string_lossy())]
        .iter().map(|s| s.to_string()).collect();
    if let Some(p) = local_forward_proxy() {
        args.push("--ignore-certificate-errors".into());
        args.push(format!("--proxy-server=http://127.0.0.1:{}", p));
    }
    args.push(u);
    let mut child = Command::new(&bin).args(&args)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map_err(|e| ApiErr(502, format!("Chromium gagal jalan: {}", e)))?;
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) { break; }
        if Instant::now() > deadline { let _ = child.kill(); break; }
        std::thread::sleep(Duration::from_millis(300));
    }
    let buf = std::fs::read(&out).unwrap_or_default();
    let _ = std::fs::remove_file(&out);
    if buf.len() <= 1000 { return err(502, "Chromium gagal screenshot"); }
    Ok(buf)
}

/* ---------- Game Mode ---------- */
fn read_flatpak_queue(app: &App) -> Vec<Value> {
    read_json_file(&app.data.join("flatpak-queue.json"), json!({"antrean": []}))
        ["antrean"].as_array().cloned().unwrap_or_default()
}
fn write_flatpak_queue(app: &App, q: &[Value]) {
    ensure_data(app);
    write_json_file(&app.data.join("flatpak-queue.json"), &json!({"antrean": q}));
}
fn game_library(app: &App) -> Value {
    let antrean = read_queue(app);
    let mut android = vec![];
    let mut seen: Vec<String> = vec![];
    for a in &antrean {
        let nama = a["nama"].as_str().unwrap_or("").to_string();
        seen.push(nama.clone());
        let f = app.data.join("APK").join(&nama);
        let (ukuran, ada) = match std::fs::metadata(&f) {
            Ok(m) => (m.len(), true),
            Err(_) => (a["ukuran"].as_u64().unwrap_or(0), false),
        };
        android.push(json!({"jenis":"android",
            "nama": a["packageId"].as_str().map(|s| s.to_string())
                .unwrap_or_else(|| nama.trim_end_matches(".apk").to_string()),
            "berkas": nama, "versi": a["versi"].as_str().unwrap_or(""),
            "ukuran": ukuran, "berkasAda": ada,
            "status": a["status"].as_str().unwrap_or("antre"),
            "sumber": a["sumber"].as_str().unwrap_or("antrean APK")}));
    }
    if let Ok(rd) = std::fs::read_dir(app.data.join("APK")) {
        for e in rd.flatten() {
            let nama = e.file_name().to_string_lossy().into_owned();
            if !nama.to_lowercase().ends_with(".apk") || seen.contains(&nama) { continue; }
            android.push(json!({"jenis":"android",
                "nama": nama.trim_end_matches(".apk"), "berkas": nama, "versi": "",
                "ukuran": e.metadata().map(|m| m.len()).unwrap_or(0),
                "berkasAda": true, "status": "berkas di data/APK, belum antre",
                "sumber": "data/APK"}));
        }
    }
    let mut linux: Vec<Value> = saved_packages(app).iter().map(|nama| json!({
        "jenis":"linux","nama":nama,"berkas":nama,
        "status":"paket Alpine tersimpan, dipasang ulang tiap boot",
        "sumber":"apk (Alpine)","perintah":format!("nice -n -5 {}", nama)})).collect();
    for x in read_flatpak_queue(app) {
        linux.push(json!({"jenis":"linux",
            "nama": x["nama"].as_str().unwrap_or(x["id"].as_str().unwrap_or("")),
            "berkas": x["id"], "status":"antrean Flatpak — runtime belum bisa jalan di unkernel",
            "sumber":"Flathub (antrean)","bisaJalan":false}));
    }
    let web = json!([
        {"jenis":"web","nama":"2048","url":"https://gabrielecirulli.github.io/2048/","sumber":"web (GitHub Pages)","status":"game web, jalan di engine host"},
        {"jenis":"web","nama":"Hextris","url":"https://hextris.io/","sumber":"web","status":"game web, jalan di engine host"},
        {"jenis":"web","nama":"Tetris resmi","url":"https://tetris.com/play-tetris","sumber":"web (mungkin menolak iframe)","status":"game web, jalan di engine host"}]);
    json!({"android": android, "linux": linux, "web": web,
        "tinydroid": tinydroid_status(app),
        "catatan": "APK jalan lewat Tinydroid API 30; di VM container Tinydroid menolak start (cek /dev/full) dan itu tidak diakali. Paket Linux CLI jalan di terminal Alpine; GUI Linux belum punya display server di guest."})
}
fn backend_info(app: &App) -> Value {
    json!({"pid": std::process::id(), "rssMB": rss_mb(),
        "heapMB": Value::Null, "prioritas": get_priority(),
        "uptimeDetik": app.mulai.elapsed().as_secs()})
}
fn monitor_live(app: &App) -> Value {
    let mut v = monitor::host_live(&app.data, backend_info(app), &iso_now());
    let (alokasi, _mode) = app.ram_cache.lock().unwrap().clone();
    let hidup = sidecar_running(app);
    v["sumberBackend"] = json!("rust");
    v["vm"] = json!({"hidup": hidup, "alokasiMiB": alokasi,
        "catatan": if hidup { "sidecar Node (unkernel) berjalan" }
            else { "sidecar/VM belum jalan; monitor live native Rust tidak mem-boot VM" }});
    v["guest"] = json!({"boot": hidup,
        "catatan": "angka guest terstruktur di /api/monitor?guest=1"});
    v["tinydroid"] = tinydroid_status(app);
    v["android"] = json!({"antrean": read_queue(app).iter().map(|a| json!({
        "nama": a["nama"], "packageId": a["packageId"], "versi": a["versi"],
        "status": a["status"], "sumber": a["sumber"],
        "terakhirDicoba": a["terakhirDicoba"] })).collect::<Vec<_>>()});
    v
}
fn game_perf(app: &App) -> Value {
    let live = monitor_live(app);
    let (total, bebas) = host_ram();
    let load: Vec<f64> = std::fs::read_to_string("/proc/loadavg").unwrap_or_default()
        .split_whitespace().take(3)
        .map(|x| (x.parse::<f64>().unwrap_or(0.0) * 100.0).round() / 100.0).collect();
    let uptime: f64 = std::fs::read_to_string("/proc/uptime").unwrap_or_default()
        .split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let platform = match std::env::consts::OS {
        "windows" => "win32", "macos" => "darwin", x => x };
    let arch = match std::env::consts::ARCH { "x86_64" => "x64", "aarch64" => "arm64", x => x };
    json!({"waktu": iso_now(),
        "host": {"platform": platform, "arch": arch,
            "cpu": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            "loadavg": load, "ramTotalMB": total, "ramBebasMB": bebas,
            "cpuPersen": live["host"]["cpuPersen"],
            "ramPersenTerpakai": live["host"]["ram"]["persenTerpakai"],
            "jaringan": {"totalRxPerDetik": live["host"]["jaringan"]["totalRxPerDetik"],
                "totalTxPerDetik": live["host"]["jaringan"]["totalTxPerDetik"]},
            "uptimeDetik": uptime.round()},
        "backend": backend_info(app),
        "vmLinuxHidup": sidecar_running(app),
        "tinydroidBerjalan": tinydroid_status(app)["berjalan"],
        "catatan": "CPU/RAM host backend, bukan guest unkernel. Governor/overclock tidak bisa diubah dari sini."})
}
fn game_optimize(app: &App, on: bool, target: Option<&str>, nama: Option<&str>) -> Value {
    let mut aksi: Vec<String> = vec![];
    let profile_file = app.data.join("game-profile.json");
    if on {
        match set_priority(-5) {
            Ok(()) => aksi.push("prioritas proses backend dinaikkan (nice -5)".into()),
            Err(e) => aksi.push(format!(
                "prioritas backend TIDAK bisa dinaikkan: {} (butuh hak OS)", e)),
        }
        let profil = json!({"aktif": true, "target": target, "nama": nama,
            "waktu": iso_now(),
            "linux": {"nice": -5,
                "perintah": if target == Some("linux") {
                    nama.map(|n| format!("nice -n -5 {}", n)) } else { None },
                "catatan": "nice diterapkan di perintah terminal guest; GUI Linux belum ada display server"},
            "tinydroid": {"resolusiSaran": "1280x720", "dpiSaran": 240,
                "catatan": "SARAN tersimpan saja: flag resolusi/DPI Tinydroid v0.11.5 tidak terdokumentasi yang kami ketahui, tidak diklaim diterapkan"},
            "jujur": "Tidak ada overclock, governor CPU, atau tweak kernel dari browser/backend."});
        ensure_data(app);
        write_json_file(&profile_file, &profil);
        aksi.push("profil performa tersimpan ke data/game-profile.json".into());
    } else {
        match set_priority(0) {
            Ok(()) => aksi.push("prioritas proses backend dikembalikan (nice 0)".into()),
            Err(e) => aksi.push(format!("prioritas backend tidak bisa dikembalikan: {}", e)),
        }
        let mut profil = read_json_file(&profile_file, json!({}));
        profil["aktif"] = json!(false);
        write_json_file(&profile_file, &profil);
        aksi.push("profil performa dinonaktifkan".into());
    }
    json!({"ok": true, "aktif": on, "target": target, "nama": nama,
        "aksi": aksi, "prioritasBackend": get_priority()})
}

/* ---------- Flatpak / Flathub ---------- */
fn valid_flatpak_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2 && parts.iter().all(|p| !p.is_empty()
        && p.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
        && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}
fn flathub_json(path: &str, method: &str, body: Option<&str>) -> R<Value> {
    curl_json(&format!("https://flathub.org/api/v2{}", path), method, body)
        .map_err(|e| ApiErr(502, format!("Flathub: {}", e.1)))
}
fn flatpak_info(id: &str) -> R<Value> {
    let app = flathub_json(&format!("/appstream/{}", id), "GET", None)?;
    let sum = flathub_json(&format!("/summary/{}", id), "GET", None)
        .unwrap_or(Value::Null);
    let rel = app["releases"].as_array().and_then(|a| a.first()).cloned()
        .unwrap_or(json!({}));
    let deskripsi = strip_tags(app["description"].as_str().unwrap_or(""));
    Ok(json!({
        "id": app["id"].as_str().unwrap_or(id),
        "nama": app["name"].as_str().unwrap_or(id),
        "ringkasan": app["summary"].as_str().unwrap_or(""),
        "pengembang": app["developer_name"].as_str().unwrap_or(""),
        "ikon": app["icon"].as_str().unwrap_or(""),
        "lisensi": app["project_license"].as_str().unwrap_or(""),
        "versi": rel["version"].as_str().unwrap_or(""),
        "runtime": sum["metadata"]["runtime"].as_str()
            .unwrap_or(app["bundle"]["runtime"].as_str().unwrap_or("")),
        "arsitektur": sum["arches"],
        "ukuranUnduh": sum["download_size"].as_u64().unwrap_or(0),
        "ukuranTerpasang": sum["installed_size"].as_u64().unwrap_or(0),
        "beranda": app["urls"]["homepage"].as_str().unwrap_or(""),
        "deskripsi": deskripsi.chars().take(600).collect::<String>(),
    }))
}
fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => { in_tag = true; out.push(' '); }
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/* ---------- Web app / PWA ---------- */
fn read_webapps(app: &App) -> Vec<Value> {
    read_json_file(&app.data.join("webapps.json"), json!({"webapps": []}))
        ["webapps"].as_array().cloned().unwrap_or_default()
}
fn write_webapps(app: &App, w: &[Value]) {
    ensure_data(app);
    write_json_file(&app.data.join("webapps.json"), &json!({"webapps": w}));
}
fn decode_entitas(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">")
        .replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'")
        .trim().to_string()
}
fn attrs_tag(tag: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let lower = tag.to_lowercase();
    for key in ["rel", "href", "sizes", "name", "content"] {
        if let Some(i) = lower.find(&format!("{}=", key)) {
            let rest = &tag[i + key.len() + 1..];
            let v = if let Some(r) = rest.strip_prefix('"') {
                r.split('"').next().unwrap_or("")
            } else if let Some(r) = rest.strip_prefix('\'') {
                r.split('\'').next().unwrap_or("")
            } else {
                rest.split([' ', '>']).next().unwrap_or("")
            };
            out.insert(key.to_string(), decode_entitas(v));
        }
    }
    out
}
fn find_tags<'a>(html: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = html.to_lowercase();
    let needle = format!("<{}", tag);
    let mut out = vec![];
    let mut pos = 0;
    while let Some(i) = lower[pos..].find(&needle) {
        let start = pos + i;
        if let Some(end) = lower[start..].find('>') {
            out.push(&html[start..start + end + 1]);
            pos = start + end + 1;
        } else { break; }
    }
    out
}
fn ukuran_ikon(sizes: &str) -> u32 {
    if sizes.to_lowercase().contains("any") { return 4096; }
    sizes.split_whitespace().filter_map(|s| {
        let lower = s.to_lowercase();
        let (a, b) = lower.split_once('x')?;
        Some(a.parse::<u32>().ok()?.max(b.parse::<u32>().ok()?))
    }).max().unwrap_or(0)
}
fn warna_valid(w: &str) -> Option<String> {
    let w = w.trim().to_lowercase();
    if w.starts_with('#') && (4..=9).contains(&w.len())
        && w[1..].chars().all(|c| c.is_ascii_hexdigit()) { Some(w) } else { None }
}
fn fnv_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    format!("{:08x}", (h >> 32) as u32 ^ h as u32)
}
fn resolve_webapp(url_input: &str) -> R<Value> {
    let url_input = url_input.trim();
    if !(url_input.starts_with("http://") || url_input.starts_with("https://")) {
        return err(400, "URL tidak valid");
    }
    let (base, html) = fetch_publik(url_input, 2 * 1024 * 1024)?;
    let lower = html.to_lowercase();
    let title = lower.find("<title").and_then(|i| {
        let rest = &html[i..];
        let gt = rest.find('>')?;
        let end = rest.to_lowercase().find("</title>")?;
        Some(decode_entitas(&rest[gt + 1..end]))
    }).unwrap_or_default();
    let mut manifest_href: Option<String> = None;
    let mut theme_meta: Option<String> = None;
    let mut ikon_link: Vec<(String, u32)> = vec![];
    for tag in find_tags(&html, "link") {
        let a = attrs_tag(tag);
        let rel = a.get("rel").cloned().unwrap_or_default().to_lowercase();
        if rel.split_whitespace().any(|r| r == "manifest") {
            if let Some(h) = a.get("href") { manifest_href = Some(h.clone()); }
        }
        if rel.split_whitespace().any(|r| r == "icon" || r == "apple-touch-icon") {
            if let Some(h) = a.get("href") {
                ikon_link.push((h.clone(), ukuran_ikon(a.get("sizes").map(|s| s.as_str()).unwrap_or(""))));
            }
        }
    }
    for tag in find_tags(&html, "meta") {
        let a = attrs_tag(tag);
        if a.get("name").map(|n| n.to_lowercase()).as_deref() == Some("theme-color") {
            theme_meta = a.get("content").cloned();
        }
    }
    let (mut nama, mut url, mut ikon) = (title, base.clone(), None::<String>);
    let mut warna = theme_meta.as_deref().and_then(warna_valid);
    let mut manifest_url: Option<String> = None;
    if let Some(href) = manifest_href {
        let murl = resolve_url(&base, &href);
        match fetch_publik(&murl, 512 * 1024)
            .and_then(|(fu, teks)| serde_json::from_str::<Value>(&teks)
                .map(|m| (fu, m)).map_err(|_| ApiErr(502, "manifest bukan JSON".into()))) {
            Ok((fu, man)) => {
                manifest_url = Some(murl);
                if let Some(n) = man["name"].as_str().or(man["short_name"].as_str()) {
                    if !n.trim().is_empty() { nama = n.trim().to_string(); }
                }
                if let Some(s) = man["start_url"].as_str() { url = resolve_url(&fu, s); }
                warna = man["theme_color"].as_str().and_then(warna_valid)
                    .or_else(|| man["background_color"].as_str().and_then(warna_valid))
                    .or(warna);
                let mut icons: Vec<(String, u32, bool)> = man["icons"].as_array()
                    .map(|a| a.iter().filter_map(|i| {
                        let src = i["src"].as_str()?;
                        Some((resolve_url(&fu, src),
                              ukuran_ikon(i["sizes"].as_str().unwrap_or("")),
                              i["purpose"].as_str().unwrap_or("").contains("maskable")))
                    }).collect()).unwrap_or_default();
                icons.sort_by(|x, y| y.1.cmp(&x.1).then(x.2.cmp(&y.2)));
                if let Some(first) = icons.first() { ikon = Some(first.0.clone()); }
            }
            Err(e) => {
                manifest_url = Some(format!("{} (gagal dibaca: {})", murl, e.1));
            }
        }
    }
    if ikon.is_none() {
        ikon_link.sort_by(|x, y| y.1.cmp(&x.1));
        ikon = Some(match ikon_link.first() {
            Some((h, _)) => resolve_url(&base, h),
            None => resolve_url(&base, "/favicon.ico"),
        });
    }
    if nama.is_empty() { nama = hostname_of(&base).unwrap_or_default(); }
    nama = nama.chars().take(80).collect();
    let slug: String = nama.to_lowercase().chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>().split('-').filter(|s| !s.is_empty())
        .collect::<Vec<_>>().join("-").chars().take(32).collect();
    let slug = if slug.is_empty() { "webapp".to_string() } else { slug };
    Ok(json!({"id": format!("{}-{}", slug, fnv_hex(&url)),
        "nama": nama, "url": url, "ikon": ikon, "warna": warna,
        "diunduh": iso_now(), "manifest": manifest_url, "sumberUrl": base}))
}

/* ---------- sidecar Node khusus unkernel (lazy) ---------- */
fn ensure_sidecar(app: &App) -> R<u16> {
    if sidecar_running(app) { return Ok(app.sidecar_port); }
    let server = app.root.join("backend/server.mjs");
    let node = std::env::var("ASTER_NODE").unwrap_or_else(|_| "node".into());
    let mut child = Command::new(&node)
        .arg(&server)
        .env("PORT", app.sidecar_port.to_string())
        .current_dir(&app.root)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().map_err(|e| ApiErr(503,
            format!("sidecar Node (unkernel) gagal jalan: {} — pasang Node.js atau set ASTER_NODE", e)))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return err(503, "sidecar Node keluar sebelum siap (port internal dipakai?)");
        }
        if http_get_ok(app.sidecar_port) { break; }
        if Instant::now() > deadline {
            let _ = child.kill();
            return err(503, "sidecar Node tidak siap dalam 15 detik");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    *app.sidecar.lock().unwrap() = Some(child);
    Ok(app.sidecar_port)
}
fn proxy_sidecar(app: &App, method: &str, path_q: &str, body: &[u8],
                 content_type: &str) -> R<Resp> {
    let port = ensure_sidecar(app)?;
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| ApiErr(502, format!("sidecar tidak terjangkau: {}", e)))?;
    // exec/paket bisa lama (apk add 180 dtk di Node)
    let _ = s.set_read_timeout(Some(Duration::from_secs(240)));
    let head = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        method, path_q, content_type, body.len());
    s.write_all(head.as_bytes()).and_then(|_| s.write_all(body))
        .map_err(|e| ApiErr(502, e.to_string()))?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| ApiErr(502, e.to_string()))?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ApiErr(502, "respons sidecar tidak valid".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let code: u16 = head.split_whitespace().nth(1)
        .and_then(|x| x.parse().ok()).unwrap_or(502);
    let ctype = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case("content-type") { Some(v.trim().to_string()) } else { None }
    }).unwrap_or_else(|| "application/json; charset=utf-8".into());
    let mut resp_body = raw[split + 4..].to_vec();
    // chunked transfer-encoding dari Node bila ada
    if head.to_lowercase().contains("transfer-encoding: chunked") {
        resp_body = dechunk(&resp_body);
    }
    // cermin state RAM dari respons sidecar
    if path_q.starts_with("/api/ram/adaptive") || path_q.starts_with("/api/os/") {
        if let Ok(v) = serde_json::from_slice::<Value>(&resp_body) {
            let alokasi = v["alokasiMiB"].as_i64()
                .or_else(|| v["status"]["alokasiMiB"].as_i64())
                .or_else(|| v["status"]["linux"]["alokasiMiB"].as_i64());
            let mode = v["mode"].as_str()
                .or_else(|| v["status"]["mode"].as_str())
                .or_else(|| v["status"]["linux"]["ramMode"].as_str())
                .map(|s| s.to_string());
            let mut g = app.ram_cache.lock().unwrap();
            if let Some(a) = alokasi { g.0 = a; }
            if let Some(m) = mode { g.1 = m; }
        }
    }
    Ok((code, ctype, resp_body, vec![]))
}
fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let line_end = match data[pos..].windows(2).position(|w| w == b"\r\n") {
            Some(i) => pos + i, None => break };
        let size = usize::from_str_radix(
            String::from_utf8_lossy(&data[pos..line_end]).trim(), 16).unwrap_or(0);
        if size == 0 { break; }
        let start = line_end + 2;
        let end = (start + size).min(data.len());
        out.extend_from_slice(&data[start..end]);
        pos = end + 2;
    }
    out
}
fn ram_status_native(app: &App) -> Value {
    // Sama seperti Node sebelum VM boot: tidak mem-boot VM hanya untuk mengukur.
    let (total, bebas) = host_ram();
    let terpakai = total - bebas;
    let persen_bebas = if total > 0 {
        (1000.0 * bebas as f64 / total as f64).round() / 10.0 } else { 0.0 };
    let (alokasi, mode) = app.ram_cache.lock().unwrap().clone();
    let (rek, alasan) = if persen_bebas < 15.0 && alokasi > RAM_STEPS[0] {
        let down = RAM_STEPS.iter().rev().find(|s| **s < alokasi).copied().unwrap_or(alokasi);
        (down, format!("host bebas {}% (<15%), guest belum boot (berdasar host saja)", persen_bebas))
    } else {
        (alokasi, format!("guest belum boot, host bebas {}%: pertahankan {} MiB", persen_bebas, alokasi))
    };
    json!({"waktu": iso_now(), "mode": mode, "alokasiMiB": alokasi,
        "langkahMiB": RAM_STEPS, "vmHidup": false,
        "host": {"totalMiB": total, "bebasMiB": bebas, "terpakaiMiB": terpakai,
                 "persenBebas": persen_bebas},
        "guest": {"boot": false, "totalMiB": Value::Null, "bebasMiB": Value::Null,
            "tersediaMiB": Value::Null, "terpakaiMiB": Value::Null,
            "persenTerpakai": Value::Null, "overlay": Value::Null, "swap": [],
            "zram": {"perangkat":"/dev/zram0","aktif":false,"ukuranMiB":Value::Null,
                     "terpakaiMiB":0,"algoritma":Value::Null},
            "catatan": "VM belum boot; status tidak mem-boot VM hanya untuk mengukur"},
        "zram": {"targetMiB": alokasi / 2, "menungguBoot": true, "penerapanTerakhir": Value::Null},
        "overlay": {"capTargetMiB": std::cmp::max(512, alokasi * 2),
            "penerapanTerakhir": Value::Null,
            "catatan": "cap tmpfs overlay upper; backing RAM+zram guest"},
        "rekomendasiMiB": rek, "alasanRekomendasi": alasan,
        "keputusanTerakhir": {"waktu": iso_now(), "sumber": "awal", "aksi": "tetap",
            "dariMiB": alokasi, "keMiB": alokasi,
            "alasan": "backend Rust: sidecar unkernel belum dinyalakan"},
        "intervalEvaluasiDetik": 60, "cooldownDetik": 300,
        "catatan": "Host dari /proc/meminfo; guest dari /proc/meminfo + /proc/swaps lewat sidecar unkernel. Mode manual = tidak restart sendiri; mode auto dievaluasi berkala. Perubahan alokasi me-restart VM (antrean serial, tidak memotong exec) dan boot malas pada perintah berikutnya."})
}

/* ---------- versi / health / download manager / registry / update OS ----------
   Unduhan TIDAK lagi sinkron di POST (dulu memblokir sampai 180 dtk):
   POST membuat job, curl subprocess menulis berkas .part (resume -C -),
   progress dibaca dari ukuran .part asli. Selesai: verifikasi sha256
   (implementasi murni di bawah, tanpa crate baru), rename, parse APK,
   antrean Tinydroid + registry aplikasi terinstall + notifikasi. */
fn versi_saat_ini() -> String {
    std::env::var("ASTER_VERSION").ok().filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/* SHA-256 murni (FIPS 180-4), streaming per blok 64 byte. */
struct Sha256 { h: [u32; 8], buf: [u8; 64], buf_len: usize, total: u64 }
const SHA_K: [u32; 64] = [
    0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
    0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
    0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
    0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
    0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
    0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
    0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
    0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2];
impl Sha256 {
    fn new() -> Self { Sha256 { buf: [0; 64], buf_len: 0, total: 0, h: [
        0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19] } }
    fn blok(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 { w[i] = u32::from_be_bytes([b[i*4], b[i*4+1], b[i*4+2], b[i*4+3]]); }
        for i in 16..64 {
            let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
            let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
            w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
        }
        let (mut a, mut b2, mut c, mut d, mut e, mut f, mut g, mut h) =
            (self.h[0],self.h[1],self.h[2],self.h[3],self.h[4],self.h[5],self.h[6],self.h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b2) ^ (a & c) ^ (b2 & c);
            let t2 = s0.wrapping_add(maj);
            h = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b2; b2 = a; a = t1.wrapping_add(t2);
        }
        for (i, v) in [a,b2,c,d,e,f,g,h].iter().enumerate() {
            self.h[i] = self.h[i].wrapping_add(*v);
        }
    }
    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let ambil = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + ambil].copy_from_slice(&data[..ambil]);
            self.buf_len += ambil; data = &data[ambil..];
            if self.buf_len == 64 { let b = self.buf; self.blok(&b); self.buf_len = 0; }
        }
        while data.len() >= 64 { self.blok(&data[..64]); data = &data[64..]; }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }
    fn selesai(mut self) -> String {
        let bit_len = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buf_len != 56 { self.update(&[0]); }
        // update() ikut menambah total; panjang bit asli sudah disimpan di atas.
        let mut len_bytes = [0u8; 8];
        len_bytes.copy_from_slice(&bit_len.to_be_bytes());
        // tulis manual agar tidak lewat update() lagi
        self.buf[56..64].copy_from_slice(&len_bytes);
        let b = self.buf; self.blok(&b);
        self.h.iter().map(|x| format!("{:08x}", x)).collect()
    }
}
fn sha256_file(p: &Path) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Some(h.selesai())
}
fn sha256_valid(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/* HEAD content-length asli (0 bila server tidak memberi / gagal). */
fn head_ukuran(url: &str) -> u64 {
    let out = Command::new("curl")
        .args(["-sI", "-L", "--max-time", "15", "-A", "AsterOS/0.1.1", url])
        .output();
    let out = match out { Ok(o) => o, Err(_) => return 0 };
    let teks = String::from_utf8_lossy(&out.stdout);
    let mut ukuran = 0u64;
    for line in teks.lines() {
        let l = line.trim().to_lowercase();
        if let Some(v) = l.strip_prefix("content-length:") {
            if let Ok(n) = v.trim().parse::<u64>() { ukuran = n; } // terakhir = final
        }
    }
    ukuran
}
fn nama_berkas_aman(nama: &str) -> String {
    let dasar = nama.rsplit(['\\', '/']).next().unwrap_or("unduhan").trim();
    let bersih: String = dasar.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-+ ".contains(c) { c } else { '_' })
        .collect();
    let bersih = bersih.trim().trim_matches('.').to_string();
    if bersih.is_empty() { "unduhan".into() } else { bersih }
}
fn stem_berkas(nama: &str) -> String {
    let dasar = nama.rsplit(['\\', '/']).next().unwrap_or(nama);
    match dasar.rfind('.') {
        Some(i) if i > 0 => dasar[..i].to_string(),
        _ => dasar.to_string(),
    }
}

#[derive(Clone)]
struct DlSpec {
    id: String, tampil: String, jenis: String, url: String, total: u64,
    sha256: Option<String>, package_id: Option<String>, versi: String,
    dest: PathBuf, part: PathBuf, berkas: String, sumber: String, ikon: String, catatan: String,
}
struct DlJob {
    spec: DlSpec, status: String, error: Option<String>,
    kecepatan: u64, last_bytes: u64, last_at: Instant,
    child: Option<Child>, dibatalkan: bool, generasi: u64,
}
fn job_terunduh(job: &DlJob) -> u64 {
    if job.status == "selesai" {
        return std::fs::metadata(&job.spec.dest).map(|m| m.len())
            .unwrap_or(job.spec.total);
    }
    std::fs::metadata(&job.spec.part).map(|m| m.len()).unwrap_or(0)
}
fn sample_job(job: &mut DlJob) {
    let bytes = job_terunduh(job);
    let dt = job.last_at.elapsed().as_secs_f64();
    if job.status == "mengunduh" && dt >= 0.25 {
        let inst = if bytes >= job.last_bytes {
            ((bytes - job.last_bytes) as f64 / dt) as u64
        } else { 0 };
        job.kecepatan = if job.kecepatan == 0 { inst }
            else { (job.kecepatan * 2 + inst) / 3 };
        job.last_bytes = bytes;
        job.last_at = Instant::now();
    }
}
fn job_json(job: &mut DlJob) -> Value {
    sample_job(job);
    let terunduh = job_terunduh(job);
    let total = job.spec.total;
    let persen = if total > 0 {
        ((terunduh.min(total) as f64 * 1000.0 / total as f64).round() / 10.0).min(100.0)
    } else if job.status == "selesai" { 100.0 } else { 0.0 };
    let eta: Value = if job.status == "selesai" { json!(0) }
        else if job.kecepatan > 0 && total > terunduh {
            json!((total - terunduh) / job.kecepatan)
        } else { Value::Null };
    json!({
        "id": job.spec.id, "nama": job.spec.tampil, "jenis": job.spec.jenis,
        "status": job.status, "terunduh": terunduh, "total": total,
        "persen": persen, "kecepatanBps": if job.status == "mengunduh" { job.kecepatan } else { 0 },
        "etaDetik": eta,
        "error": job.error.clone().map(Value::String).unwrap_or(Value::Null),
        "berkas": job.spec.berkas,
        "packageId": job.spec.package_id.clone().map(Value::String).unwrap_or(Value::Null),
        "versi": job.spec.versi, "url": job.spec.url, "sumber": job.spec.sumber,
        "catatan": job.spec.catatan,
        "sha256": job.spec.sha256.clone().map(Value::String).unwrap_or(Value::Null),
    })
}
fn set_job<F: FnOnce(&mut DlJob)>(app: &App, id: &str, gen: u64, f: F) -> bool {
    let mut jobs = app.jobs.lock().unwrap();
    if let Some(job) = jobs.iter_mut().find(|j| j.spec.id == id) {
        if job.generasi != gen { return false; }
        f(job);
        return true;
    }
    false
}
fn job_gagal(app: &App, spec: &DlSpec, gen: u64, pesan: String) {
    set_job(app, &spec.id, gen, |j| {
        j.status = "gagal".into(); j.error = Some(pesan.clone()); j.kecepatan = 0;
    });
    add_notif(app, &format!("Unduhan gagal: {}", spec.tampil), &pesan, "unduhan");
}
fn job_selesai(app: &Arc<App>, spec: &DlSpec, gen: u64) {
    // Cek generasi dulu agar cancel yang balapan tidak tertimpa selesai.
    {
        let jobs = app.jobs.lock().unwrap();
        match jobs.iter().find(|j| j.spec.id == spec.id) {
            Some(j) if j.generasi == gen && !j.dibatalkan => {}
            _ => return,
        }
    }
    let ukuran = std::fs::metadata(&spec.dest).map(|m| m.len()).unwrap_or(0);
    let nama_file = spec.dest.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_apk = nama_file.to_lowercase().ends_with(".apk");
    if is_apk && spec.jenis != "update" {
        let buf = std::fs::read(&spec.dest).unwrap_or_default();
        let info = parse_apk(&buf);
        if info["zipValid"] != json!(true) || info["manifest"] != json!(true) {
            let _ = std::fs::remove_file(&spec.dest);
            job_gagal(app, spec, gen,
                "APK terunduh tidak valid (bukan zip/AndroidManifest); berkas dihapus, unduh ulang untuk mencoba lagi".into());
            return;
        }
        let mut entry = json!({"nama": nama_file, "ukuran": ukuran,
            "sumber": spec.sumber, "versi": spec.versi,
            "status": "antre — siap dipasang ke Tinydroid", "info": info, "catatan": spec.catatan,
            "ditambah": iso_now()});
        if let Some(pid) = &spec.package_id { entry["packageId"] = json!(pid); }
        queue_add(app, entry);
        register_app(app, json!({
            "id": spec.package_id.clone().unwrap_or_else(|| stem_berkas(&nama_file)),
            "nama": spec.tampil, "jenis": "android",
            "packageId": spec.package_id.clone().map(Value::String).unwrap_or(Value::Null),
            "versi": spec.versi, "ukuran": ukuran, "ikon": spec.ikon,
            "status": "antre — siap dipasang ke Tinydroid",
            "sumber": spec.sumber, "berkas": spec.berkas, "url": spec.url, "catatan": spec.catatan,
            "ditambah": iso_now()}));
        add_notif(app, &format!("Unduhan selesai: {}", spec.tampil),
            "APK asli terunduh, masuk antrean Tinydroid dan registry aplikasi.", "unduhan");
    } else if spec.jenis == "update" {
        add_notif(app, &format!("Update AsterOS terunduh: {}", nama_file),
            "Berkas update siap dipasang dari Pengaturan > Update OS.", "update");
    } else {
        add_notif(app, &format!("Unduhan selesai: {}", spec.tampil),
            &format!("Tersimpan di data/{}", spec.berkas), "unduhan");
    }
    set_job(app, &spec.id, gen, |j| {
        j.status = "selesai".into(); j.error = None; j.kecepatan = 0;
        if j.spec.total == 0 { j.spec.total = ukuran; }
    });
}
/* Verifikasi sha256 (bila ada) lalu rename .part -> tujuan. */
fn finalisasi_part(app: &Arc<App>, spec: &DlSpec, gen: u64) -> bool {
    if let Some(sha) = &spec.sha256 {
        match sha256_file(&spec.part) {
            Some(h) if h.eq_ignore_ascii_case(sha) => {}
            Some(h) => {
                let _ = std::fs::remove_file(&spec.part);
                job_gagal(app, spec, gen, format!(
                    "sha256 tidak cocok (diharapkan {}, dapat {}); .part dihapus agar unduh ulang bersih",
                    &sha[..12.min(sha.len())], &h[..12]));
                return false;
            }
            None => { job_gagal(app, spec, gen, "gagal membaca berkas untuk verifikasi sha256".into()); return false; }
        }
    }
    if let Some(d) = spec.dest.parent() { let _ = std::fs::create_dir_all(d); }
    match std::fs::rename(&spec.part, &spec.dest) {
        Ok(()) => { job_selesai(app, spec, gen); true }
        Err(e) => { job_gagal(app, spec, gen, format!("rename .part gagal: {}", e)); false }
    }
}
fn run_download(app: Arc<App>, spec: DlSpec, gen: u64) {
    ensure_data(&app);
    if let Some(d) = spec.dest.parent() { let _ = std::fs::create_dir_all(d); }
    // Tujuan sudah lengkap (mis. microG pernah terunduh): jangan unduh ulang.
    let dest_size = std::fs::metadata(&spec.dest).map(|m| m.len()).unwrap_or(0);
    if spec.total > 0 && dest_size == spec.total {
        let sha_ok = match &spec.sha256 {
            Some(sha) => sha256_file(&spec.dest)
                .map(|h| h.eq_ignore_ascii_case(sha)).unwrap_or(false),
            None => true,
        };
        if sha_ok { job_selesai(&app, &spec, gen); return; }
    }
    let part_size = std::fs::metadata(&spec.part).map(|m| m.len()).unwrap_or(0);
    if spec.total > 0 && part_size == spec.total {
        finalisasi_part(&app, &spec, gen);
        return;
    }
    if spec.total > 0 && part_size > spec.total {
        let _ = std::fs::remove_file(&spec.part); // .part korup/lebih: mulai bersih
    }
    let child = Command::new("curl")
        .args(["-sS", "-L", "-f", "-C", "-", "--connect-timeout", "15",
               "-A", "AsterOS/0.1.1", "-o", &spec.part.to_string_lossy(), &spec.url])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => { job_gagal(&app, &spec, gen, format!("curl gagal jalan: {}", e)); return; }
    };
    let mut stderr = child.stderr.take();
    let terpasang = set_job(&app, &spec.id, gen, |j| {
        j.child = None; // child lama (bila ada) sudah dibunuh cancel
    });
    if !terpasang { let _ = child.kill(); return; }
    // Simpan child ke job agar cancel bisa membunuhnya.
    {
        let mut jobs = app.jobs.lock().unwrap();
        match jobs.iter_mut().find(|j| j.spec.id == spec.id) {
            Some(j) if j.generasi == gen => { j.child = Some(child); }
            _ => { let _ = child.kill(); return; }
        }
    }
    let exit_ok;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let mut jobs = app.jobs.lock().unwrap();
        let job = match jobs.iter_mut().find(|j| j.spec.id == spec.id) {
            Some(j) => j, None => return,
        };
        sample_job(job);
        if job.generasi != gen { return; } // cancel/resume mengambil alih
        match job.child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => { exit_ok = status.success(); job.child = None; break; }
            Some(Ok(None)) => continue,
            _ => { exit_ok = false; job.child = None; break; }
        }
    }
    let part_size = std::fs::metadata(&spec.part).map(|m| m.len()).unwrap_or(0);
    if exit_ok || (spec.total > 0 && part_size == spec.total) {
        // 416 dari resume berkas lengkap juga masuk sini lewat ukuran pas.
        finalisasi_part(&app, &spec, gen);
        return;
    }
    let mut pesan = String::new();
    if let Some(mut se) = stderr.take() { let _ = se.read_to_string(&mut pesan); }
    let pesan = pesan.trim().chars().take(300).collect::<String>();
    job_gagal(&app, &spec, gen, if pesan.is_empty() {
        "curl gagal (jaringan/server); .part dipertahankan, resume untuk melanjutkan".into()
    } else { format!("{} (.part dipertahankan, resume untuk melanjutkan)", pesan) });
}
fn buat_job(app: &Arc<App>, mut spec: DlSpec) -> Value {
    spec.id = format!("dl-{:x}-{:x}",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
        std::process::id());
    // .part dibuat sejak job lahir: cancel sangat awal pun mempertahankannya.
    if let Some(d) = spec.part.parent() { let _ = std::fs::create_dir_all(d); }
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&spec.part);
    let part_size = std::fs::metadata(&spec.part).map(|m| m.len()).unwrap_or(0);
    let mut job = DlJob { spec: spec.clone(), status: "mengunduh".into(), error: None,
        kecepatan: 0, last_bytes: part_size, last_at: Instant::now(),
        child: None, dibatalkan: false, generasi: 1 };
    let out = job_json(&mut job);
    app.jobs.lock().unwrap().push(job);
    let (app2, spec2) = (app.clone(), spec);
    std::thread::spawn(move || run_download(app2, spec2, 1));
    out
}
fn spec_dasar(app: &App, jenis: &str, nama_file: &str) -> (PathBuf, PathBuf, String) {
    let sub = match jenis {
        "fdroid" | "microg" | "aurora" | "fdroid-app" => "APK",
        "update" => "updates",
        _ => if nama_file.to_lowercase().ends_with(".apk") { "APK" } else { "Unduhan" },
    };
    let dest = app.data.join(sub).join(nama_file);
    let part = app.data.join(sub).join(format!("{}.part", nama_file));
    (dest, part, format!("{}/{}", sub, nama_file))
}
fn fdroid_meta(id: &str) -> R<(String, u64, String, u64)> {
    // (versi, versionCode, url APK, ukuran HEAD)
    let d = curl_fetch(&format!("https://f-droid.org/api/v1/packages/{}", id),
        "GET", None, 4 * 1024 * 1024, true, 20)?;
    if d.code >= 400 { return err(404, "paket tidak ditemukan di F-Droid"); }
    let d: Value = serde_json::from_slice(&d.body)
        .map_err(|_| ApiErr(502, "respons F-Droid bukan JSON".into()))?;
    let svc = d["suggestedVersionCode"].as_u64().unwrap_or(0);
    if svc == 0 { return err(404, "paket tidak ditemukan di F-Droid"); }
    let v = d["packages"].as_array().and_then(|a| a.iter()
        .find(|x| x["versionCode"].as_u64() == Some(svc)).or_else(|| a.first()))
        .cloned().unwrap_or(json!({}));
    let url = format!("https://f-droid.org/repo/{}_{}.apk", id, svc);
    let ukuran = head_ukuran(&url);
    Ok((v["versionName"].as_str().unwrap_or("").to_string(), svc, url, ukuran))
}
fn job_fdroid(app: &Arc<App>, jenis: &str, id: &str, tampil: Option<String>) -> R<Value> {
    let (versi, svc, url, ukuran) = fdroid_meta(id)?;
    let nama_file = format!("{}_{}.apk", id, svc);
    let (dest, part, berkas) = spec_dasar(app, jenis, &nama_file);
    Ok(buat_job(app, DlSpec {
        id: String::new(),
        tampil: tampil.filter(|t| !t.is_empty()).unwrap_or_else(|| id.to_string()),
        jenis: jenis.into(), url, total: ukuran, sha256: None,
        package_id: Some(id.to_string()), versi, dest, part, berkas,
        sumber: match jenis {
            "aurora" => "Aurora Store (F-Droid)".into(),
            "fdroid-app" => "F-Droid resmi (f-droid.org)".into(),
            _ => "F-Droid".into() },
        ikon: format!("https://f-droid.org/repo/{}/en-US/icon.png", id),
        catatan: "sha256 tidak disediakan API F-Droid v1 untuk paket ini (index repo penuh ~84 MB tidak diunduh hanya untuk hash); ukuran diverifikasi dari Content-Length dan APK diparse (zip/AndroidManifest) setelah unduh".into(),
    }))
}
fn jobs_microg(app: &Arc<App>) -> R<Vec<Value>> {
    let idx = curl_fetch("https://microg.org/fdroid/repo/index-v1.json",
        "GET", None, 32 * 1024 * 1024, true, 30)?;
    let idx: Value = serde_json::from_slice(&idx.body).unwrap_or(Value::Null);
    if idx["packages"].is_null() {
        return err(502, "indeks repo microG tidak terjangkau");
    }
    let tampil_map = [("com.google.android.gms", "microG GmsCore"),
        ("com.google.android.gsf", "microG GsfProxy"),
        ("com.android.vending", "microG FakeStore")];
    let mut jobs = vec![];
    for (id, tampil) in tampil_map {
        let v = match idx["packages"][id].as_array().and_then(|a| a.first()) {
            Some(v) => v.clone(), None => continue };
        let nama_file = nama_berkas_aman(v["apkName"].as_str().unwrap_or(""));
        if nama_file == "unduhan" { continue; }
        let (dest, part, berkas) = spec_dasar(app, "microg", &nama_file);
        let sha = v["hash"].as_str().filter(|h| sha256_valid(h)).map(|h| h.to_string());
        jobs.push(buat_job(app, DlSpec {
            id: String::new(), tampil: tampil.into(), jenis: "microg".into(),
            url: format!("https://microg.org/fdroid/repo/{}", nama_file),
            total: v["size"].as_u64().unwrap_or(0), sha256: sha,
            package_id: Some(id.to_string()),
            versi: v["versionName"].as_str().unwrap_or("").to_string(),
            dest, part, berkas,
            sumber: "microG (repo resmi microg.org)".into(), ikon: String::new(),
            catatan: "sha256 dari index microG diverifikasi setelah unduh".into(),
        }));
    }
    if jobs.is_empty() { return err(502, "indeks microG tidak memuat paket yang dikenal"); }
    Ok(jobs)
}
fn buat_unduhan(app: &Arc<App>, b: &Value) -> R<Value> {
    let jenis = b["jenis"].as_str().unwrap_or("");
    let nama_in = b["nama"].as_str().unwrap_or("").trim().to_string();
    match jenis {
        "microg" => {
            let jobs = jobs_microg(app)?;
            Ok(json!({"ok": true, "job": jobs[0].clone(), "jobs": jobs}))
        }
        "fdroid" | "aurora" | "fdroid-app" => {
            let id = if jenis == "fdroid-app" {
                "org.fdroid.fdroid".to_string() // F-Droid ASLI, dibuka di Tinydroid
            } else if jenis == "aurora" && b["packageId"].as_str().unwrap_or("").is_empty() {
                "com.aurora.store".to_string()
            } else { b["packageId"].as_str().unwrap_or("").to_string() };
            if !valid_package_id(&id) { return err(400, "packageId tidak valid"); }
            let tampil = if !nama_in.is_empty() && !nama_in.to_lowercase().ends_with(".apk") {
                Some(nama_in)
            } else if jenis == "fdroid-app" { Some("F-Droid".into()) } else { None };
            let job = job_fdroid(app, jenis, &id, tampil)?;
            Ok(json!({"ok": true, "job": job}))
        }
        "url" | "update" => {
            let mut url = b["url"].as_str().unwrap_or("").trim().to_string();
            let mut total = b["ukuran"].as_u64().unwrap_or(0);
            let mut sha = b["sha256"].as_str().map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty());
            let mut versi = b["versi"].as_str().unwrap_or("").to_string();
            if jenis == "update" && url.is_empty() {
                // {nama} saja: cari aset di rilis terbaru (cache dulu, lalu paksa).
                if nama_in.is_empty() { return err(400, "isi nama aset update atau url"); }
                let aset = cari_aset_update(app, &nama_in)?;
                url = aset["url"].as_str().unwrap_or("").to_string();
                total = aset["ukuran"].as_u64().unwrap_or(0);
                sha = aset["sha256"].as_str().map(|s| s.to_string());
                versi = aset["versi"].as_str().unwrap_or("").to_string();
            }
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return err(400, "url harus http/https");
            }
            if let Some(s) = &sha {
                if !sha256_valid(s) { return err(400, "sha256 harus 64 hex"); }
            }
            let dari_url = url.split(['?', '#']).next().unwrap_or("")
                .rsplit('/').next().unwrap_or("unduhan").to_string();
            let nama_file = if !nama_in.is_empty()
                && (nama_in.contains('.') || jenis == "update") {
                nama_berkas_aman(&nama_in)
            } else { nama_berkas_aman(&pct_decode(&dari_url)) };
            if total == 0 { total = head_ukuran(&url); }
            let (dest, part, berkas) = spec_dasar(app, jenis, &nama_file);
            let package_id = b["packageId"].as_str()
                .filter(|s| valid_package_id(s)).map(|s| s.to_string());
            let tampil = if !nama_in.is_empty() && !nama_in.contains('.') {
                nama_in.clone() } else { nama_file.clone() };
            let job = buat_job(app, DlSpec {
                id: String::new(), tampil, jenis: jenis.into(), url, total,
                sha256: sha.clone(), package_id, versi, dest, part, berkas,
                sumber: if jenis == "update" { "Update OS (GitHub Releases)".into() }
                    else { "unduhan URL".into() },
                ikon: String::new(),
                catatan: if sha.is_some() {
                    "sha256 diverifikasi setelah unduh".into()
                } else { "tanpa sha256: hanya ukuran Content-Length yang diverifikasi".into() },
            });
            Ok(json!({"ok": true, "job": job}))
        }
        _ => err(400, "jenis harus fdroid|fdroid-app|microg|aurora|update|url"),
    }
}

/* ---------- registry aplikasi terinstall ---------- */
fn registry_file(app: &App) -> PathBuf { app.data.join("installed-apps.json") }
fn read_registry(app: &App) -> Vec<Value> {
    read_json_file(&registry_file(app), json!({"apps": []}))["apps"]
        .as_array().cloned().unwrap_or_default()
}
fn write_registry(app: &App, apps: &[Value]) {
    ensure_data(app);
    write_json_file(&registry_file(app), &json!({"apps": apps}));
}
fn normalisasi_app(mut a: Value) -> Value {
    let get_s = |a: &Value, k: &str| a[k].as_str().unwrap_or("").to_string();
    let id = get_s(&a, "id");
    a["id"] = json!(id);
    if a["nama"].as_str().unwrap_or("").is_empty() { a["nama"] = json!(id); }
    if a["jenis"].as_str().unwrap_or("").is_empty() { a["jenis"] = json!("android"); }
    if a.get("packageId").is_none() { a["packageId"] = Value::Null; }
    if a.get("versi").is_none() { a["versi"] = json!(""); }
    if a.get("ukuran").is_none() { a["ukuran"] = json!(0); }
    if a.get("ikon").is_none() { a["ikon"] = json!(""); }
    if a.get("status").is_none() { a["status"] = json!("terpasang"); }
    if a.get("sumber").is_none() { a["sumber"] = json!(""); }
    if a.get("berkas").is_none() { a["berkas"] = json!(""); }
    if a.get("url").is_none() { a["url"] = json!(""); }
    a
}
fn register_app(app: &App, entry: Value) {
    let _g = app.registry_lock.lock().unwrap();
    let entry = normalisasi_app(entry);
    let mut apps = read_registry(app);
    if let Some(i) = apps.iter().position(|x| x["id"] == entry["id"]) {
        apps[i] = entry;
    } else { apps.push(entry); }
    write_registry(app, &apps);
}
fn installed_apps(app: &App) -> Vec<Value> {
    let _g = app.registry_lock.lock().unwrap();
    let mut registry = read_registry(app);
    let mut berubah = false;
    // Antrean APK lama -> auto-register ke registry persisten.
    for q in read_queue(app) {
        let nama_file = q["nama"].as_str().unwrap_or("").to_string();
        if nama_file.is_empty() { continue; }
        let pid = q["packageId"].as_str().map(|s| s.to_string());
        let id = pid.clone().unwrap_or_else(|| stem_berkas(&nama_file));
        let berkas = format!("APK/{}", nama_file);
        let ukuran = std::fs::metadata(app.data.join("APK").join(&nama_file))
            .map(|m| m.len()).unwrap_or_else(|_| q["ukuran"].as_u64().unwrap_or(0));
        let entry = normalisasi_app(json!({
            "id": id, "nama": pid.clone().unwrap_or_else(|| stem_berkas(&nama_file)),
            "jenis": "android",
            "packageId": pid.map(Value::String).unwrap_or(Value::Null),
            "versi": q["versi"].as_str().unwrap_or(""), "ukuran": ukuran,
            "ikon": if q["sumber"].as_str().unwrap_or("").contains("F-Droid") {
                q["packageId"].as_str().map(|p|
                    format!("https://f-droid.org/repo/{}/en-US/icon.png", p))
                    .unwrap_or_default()
            } else { String::new() },
            "status": q["status"].as_str().unwrap_or("antre — siap dipasang ke Tinydroid"),
            "sumber": q["sumber"].as_str().unwrap_or(""), "berkas": berkas,
            "url": "", "ditambah": q["ditambah"].clone()}));
        match registry.iter().position(|x| x["id"] == entry["id"]) {
            Some(i) => {
                if registry[i]["berkas"] != entry["berkas"] {
                    // versi lain dari paket sama: registry ikut yang di antrean
                    let nama_lama = registry[i]["nama"].clone();
                    registry[i] = entry;
                    if !nama_lama.as_str().unwrap_or("").is_empty() {
                        registry[i]["nama"] = nama_lama;
                    }
                    berubah = true;
                }
            }
            None => { registry.push(entry); berubah = true; }
        }
    }
    if berubah { write_registry(app, &registry); }
    let mut out: Vec<Value> = registry.into_iter().map(normalisasi_app).collect();
    let ada = |out: &Vec<Value>, id: &str| out.iter().any(|x| x["id"].as_str() == Some(id));
    // Web app persisten.
    for w in read_webapps(app) {
        let id = w["id"].as_str().unwrap_or("").to_string();
        if id.is_empty() || ada(&out, &id) { continue; }
        let url = w["url"].as_str().unwrap_or("");
        let jenis = if url.starts_with("/artcraft/") || id.ends_with("-artcraft") {
            "artcraft" } else { "web" };
        out.push(normalisasi_app(json!({
            "id": id, "nama": w["nama"].as_str().unwrap_or(""), "jenis": jenis,
            "packageId": Value::Null, "versi": "", "ukuran": 0,
            "ikon": w["ikon"].as_str().unwrap_or(""), "status": "terpasang",
            "sumber": w["sumberUrl"].as_str().unwrap_or("web"),
            "berkas": "", "url": url})));
    }
    // ArtCraft dari folder paket lokal bila ada.
    for (slug, tampil) in [("wordcraft", "WordCraft (ArtCraft)"),
        ("gridcraft", "GridCraft (ArtCraft)"), ("deckcraft", "DeckCraft (ArtCraft)")] {
        let dasar = app.root.join("artcraft").join(format!("{}-web", slug));
        let sub = std::fs::read_dir(&dasar).ok().and_then(|rd| rd.flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with(&format!("{}-web-", slug))));
        let sub = match sub { Some(s) => s, None => continue };
        let versi = sub.strip_prefix(&format!("{}-web-", slug)).unwrap_or("").to_string();
        let id = format!("{}-artcraft", slug);
        let berkas = format!("artcraft/{}-web/{}", slug, sub);
        let ukuran = dir_size(&dasar.join(&sub));
        if let Some(i) = out.iter().position(|x| x["id"].as_str() == Some(&id)) {
            if out[i]["versi"].as_str().unwrap_or("").is_empty() { out[i]["versi"] = json!(versi); }
            if out[i]["ukuran"].as_u64().unwrap_or(0) == 0 { out[i]["ukuran"] = json!(ukuran); }
            if out[i]["berkas"].as_str().unwrap_or("").is_empty() { out[i]["berkas"] = json!(berkas); }
        } else {
            out.push(normalisasi_app(json!({
                "id": id, "nama": tampil, "jenis": "artcraft",
                "packageId": Value::Null, "versi": versi, "ukuran": ukuran,
                "ikon": "", "status": "terpasang",
                "sumber": "ArtCraft (paket lokal)", "berkas": berkas,
                "url": format!("/artcraft/{}/", slug)})));
        }
    }
    // Paket Linux tersimpan (packages.json).
    for pkg in saved_packages(app) {
        let id = format!("linux:{}", pkg);
        if ada(&out, &id) { continue; }
        out.push(normalisasi_app(json!({
            "id": id, "nama": pkg, "jenis": "linux", "packageId": Value::Null,
            "versi": "", "ukuran": 0, "ikon": "",
            "status": "tersimpan — dipasang ulang tiap boot",
            "sumber": "Alpine (packages.json)", "berkas": "", "url": ""})));
    }
    out
}
fn hapus_installed(app: &App, id: &str) -> R<Value> {
    let apps = installed_apps(app);
    let target = apps.iter().find(|x| x["id"].as_str() == Some(id)).cloned()
        .ok_or_else(|| ApiErr(404, format!("aplikasi tidak ditemukan: {}", id)))?;
    let jenis = target["jenis"].as_str().unwrap_or("").to_string();
    let berkas = target["berkas"].as_str().unwrap_or("").to_string();
    let mut catatan = String::new();
    {
        let _g = app.registry_lock.lock().unwrap();
        let registry: Vec<Value> = read_registry(app).into_iter()
            .filter(|x| x["id"].as_str() != Some(id)).collect();
        write_registry(app, &registry);
        match jenis.as_str() {
            "android" => {
                let nama_file = berkas.rsplit('/').next().unwrap_or("").to_string();
                if !nama_file.is_empty() {
                    let _ = std::fs::remove_file(app.data.join("APK").join(&nama_file));
                    let q: Vec<Value> = read_queue(app).into_iter()
                        .filter(|x| x["nama"].as_str() != Some(&nama_file)).collect();
                    write_queue(app, &q);
                }
            }
            "web" | "artcraft" => {
                let webapps: Vec<Value> = read_webapps(app).into_iter()
                    .filter(|x| x["id"].as_str() != Some(id)).collect();
                write_webapps(app, &webapps);
                if jenis == "artcraft" {
                    catatan = "entri webapp/registry dihapus; folder paket ArtCraft lokal tetap ada sehingga aplikasi bawaan ini muncul lagi di daftar".into();
                }
            }
            "linux" => {
                let pkg = id.strip_prefix("linux:").unwrap_or(id);
                let pkgs: Vec<String> = saved_packages(app).into_iter()
                    .filter(|x| x != pkg).collect();
                ensure_data(app);
                write_json_file(&app.data.join("packages.json"),
                    &json!({"packages": pkgs}));
                catatan = "paket dikeluarkan dari packages.json; guest yang sedang jalan baru berubah setelah boot ulang".into();
            }
            _ => {}
        }
    }
    let mut out = json!({"ok": true, "dihapus": id, "apps": installed_apps(app)});
    if !catatan.is_empty() { out["catatan"] = json!(catatan); }
    Ok(out)
}

/* ---------- update OS (GitHub Releases) ---------- */
fn semver_bagian(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches('v').split(['-', '+']).next().unwrap_or("")
        .split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect()
}
fn ada_update_dari(terbaru: &str) -> bool {
    let (a, b) = (semver_bagian(terbaru), semver_bagian(&versi_saat_ini()));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y { return x > y; }
    }
    false
}
struct CurlHeaders { code: u16, headers: String, body: Vec<u8> }
fn curl_headers_fetch(url: &str, etag: Option<&str>) -> Result<CurlHeaders, String> {
    let cap = format!("{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    let tmp_h = std::env::temp_dir().join(format!("aster-upd-h-{}", cap));
    let tmp_b = std::env::temp_dir().join(format!("aster-upd-b-{}", cap));
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-L", "--max-time", "20", "--max-filesize", "8388608",
              "-D", &tmp_h.to_string_lossy(), "-o", &tmp_b.to_string_lossy(),
              "-w", "%{http_code}", "-A", "AsterOS/0.1.1",
              "-H", "Accept: application/vnd.github+json"]);
    if let Some(e) = etag { cmd.args(["-H", &format!("If-None-Match: {}", e)]); }
    cmd.arg(url);
    let out = cmd.output().map_err(|e| format!("curl gagal jalan: {}", e))?;
    let code: u16 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    let headers = std::fs::read_to_string(&tmp_h).unwrap_or_default();
    let body = std::fs::read(&tmp_b).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp_h);
    let _ = std::fs::remove_file(&tmp_b);
    if code == 0 {
        return Err(format!("fetch gagal: {}",
            String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>()));
    }
    Ok(CurlHeaders { code, headers, body })
}
fn etag_dari_headers(headers: &str) -> Option<String> {
    let mut etag = None;
    for line in headers.lines() {
        let l = line.trim();
        if l.to_lowercase().starts_with("etag:") {
            etag = Some(l[5..].trim().to_string());
        }
    }
    etag
}
fn atom_url_dari_api(api: &str) -> Option<String> {
    // https://api.github.com/repos/<owner>/<repo>/releases/latest
    let rest = api.strip_prefix("https://api.github.com/repos/")?;
    let mut it = rest.split('/');
    let (owner, repo) = (it.next()?, it.next()?);
    if owner.is_empty() || repo.is_empty() { return None; }
    Some(format!("https://github.com/{}/{}/releases.atom", owner, repo))
}
fn ambil_antara(teks: &str, awal: &str, akhir: &str) -> String {
    match teks.find(awal) {
        Some(i) => {
            let rest = &teks[i + awal.len()..];
            match rest.find(akhir) {
                Some(j) => rest[..j].to_string(),
                None => String::new(),
            }
        }
        None => String::new(),
    }
}
fn parse_atom(body: &str) -> Option<Value> {
    let entry = ambil_antara(body, "<entry>", "</entry>");
    if entry.is_empty() { return None; }
    let link = ambil_antara(&entry, "href=\"", "\"");
    let tag = link.rsplit("/tag/").next().unwrap_or("").trim().to_string();
    let judul = decode_entitas(&strip_tags(&ambil_antara(&entry, "<title>", "</title>")));
    let versi = if !tag.is_empty() { tag.trim_start_matches('v').to_string() }
        else { judul.trim_start_matches('v').to_string() };
    if versi.is_empty() { return None; }
    let isi = ambil_antara(&entry, "<content", "</content>");
    let isi = isi.splitn(2, '>').nth(1).unwrap_or("");
    let catatan: String = decode_entitas(&strip_tags(isi)).chars().take(4000).collect();
    Some(json!({"versiTerbaru": versi, "catatan": catatan, "aset": [],
        "sumber": "atom", "dicekPada": iso_now()}))
}
fn hasil_update_json(hasil: &Value, dari_cache: bool, error: Option<String>) -> Value {
    let terbaru = hasil["versiTerbaru"].as_str().unwrap_or("");
    json!({
        "versiSaatIni": versi_saat_ini(),
        "versiTerbaru": if terbaru.is_empty() { Value::Null } else { json!(terbaru) },
        "adaUpdate": !terbaru.is_empty() && ada_update_dari(terbaru),
        "catatan": hasil["catatan"].as_str().unwrap_or(""),
        "aset": hasil["aset"].clone(),
        "dicekPada": hasil["dicekPada"].clone(),
        "sumber": hasil["sumber"].clone(),
        "dariCache": dari_cache,
        "error": error.map(Value::String).unwrap_or(Value::Null),
    })
}
fn update_check(app: &App, force: bool) -> Value {
    ensure_data(app);
    let api = std::env::var("ASTER_UPDATE_API").ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://api.github.com/repos/Ruselmi/asteros/releases/latest".into());
    let cache_file = app.data.join("update-cache.json");
    let cache = read_json_file(&cache_file, json!({}));
    let cache_hasil = if cache["apiUrl"].as_str() == Some(&api)
        && cache["hasil"]["versiTerbaru"].is_string() {
        Some(cache["hasil"].clone()) } else { None };
    let cache_umur = now_secs().saturating_sub(cache["dicekPadaUnix"].as_u64().unwrap_or(0));
    if !force {
        if let Some(hasil) = &cache_hasil {
            if cache_umur < 6 * 3600 {
                return hasil_update_json(hasil, true, None);
            }
        }
    }
    let etag = if cache["apiUrl"].as_str() == Some(&api) {
        cache["etag"].as_str().map(|s| s.to_string()) } else { None };
    let error_api: String;
    match curl_headers_fetch(&api, etag.as_deref()) {
        Ok(r) if r.code == 304 => {
            if let Some(hasil) = &cache_hasil {
                let mut hasil = hasil.clone();
                hasil["dicekPada"] = json!(iso_now());
                write_json_file(&cache_file, &json!({"etag": etag, "apiUrl": api,
                    "dicekPadaUnix": now_secs(), "hasil": hasil}));
                return hasil_update_json(&hasil, true, None);
            }
            error_api = "GitHub menjawab 304 tetapi cache lokal kosong".into();
        }
        Ok(r) if r.code < 400 => {
            match serde_json::from_slice::<Value>(&r.body) {
                Ok(d) => {
                    let tag = d["tag_name"].as_str().unwrap_or("");
                    if !tag.is_empty() {
                        let aset: Vec<Value> = d["assets"].as_array()
                            .cloned().unwrap_or_default().iter().map(|a| {
                                let sha = a["digest"].as_str()
                                    .and_then(|s| s.strip_prefix("sha256:"))
                                    .filter(|s| sha256_valid(s))
                                    .map(|s| json!(s.to_lowercase()))
                                    .unwrap_or(Value::Null);
                                json!({"nama": a["name"].as_str().unwrap_or(""),
                                    "ukuran": a["size"].as_u64().unwrap_or(0),
                                    "url": a["browser_download_url"].as_str().unwrap_or(""),
                                    "sha256": sha})
                            }).collect();
                        let hasil = json!({
                            "versiTerbaru": tag.trim_start_matches('v'),
                            "catatan": d["body"].as_str().unwrap_or("")
                                .chars().take(4000).collect::<String>(),
                            "aset": aset, "sumber": "github-api",
                            "dicekPada": iso_now()});
                        write_json_file(&cache_file, &json!({
                            "etag": etag_dari_headers(&r.headers), "apiUrl": api,
                            "dicekPadaUnix": now_secs(), "hasil": hasil}));
                        return hasil_update_json(&hasil, false, None);
                    }
                    error_api = "respons API update tanpa tag_name".into();
                }
                Err(_) => error_api = "respons API update bukan JSON".into(),
            }
        }
        Ok(r) => error_api = format!("API update HTTP {}", r.code),
        Err(e) => error_api = e,
    }
    // Fallback atom feed (mis. API 403 rate-limit), hanya untuk GitHub asli.
    if let Some(atom) = atom_url_dari_api(&api) {
        if let Ok(r) = curl_headers_fetch(&atom, None) {
            if r.code < 400 {
                if let Some(hasil) = parse_atom(&String::from_utf8_lossy(&r.body)) {
                    write_json_file(&cache_file, &json!({"etag": Value::Null,
                        "apiUrl": api, "dicekPadaUnix": now_secs(), "hasil": hasil}));
                    return hasil_update_json(&hasil, false,
                        Some(format!("{}; memakai atom feed (aset tidak tersedia di atom)", error_api)));
                }
            }
        }
    }
    if let Some(hasil) = &cache_hasil {
        return hasil_update_json(hasil, true,
            Some(format!("cek update gagal ({}); menampilkan cache terakhir", error_api)));
    }
    json!({"versiSaatIni": versi_saat_ini(), "versiTerbaru": Value::Null,
        "adaUpdate": false, "catatan": "", "aset": [],
        "dicekPada": iso_now(), "sumber": Value::Null, "dariCache": false,
        "error": error_api})
}
fn cari_aset_update(app: &App, nama: &str) -> R<Value> {
    for force in [false, true] {
        let hasil = update_check(app, force);
        if let Some(a) = hasil["aset"].as_array().and_then(|arr| arr.iter()
            .find(|a| a["nama"].as_str() == Some(nama))) {
            let mut a = a.clone();
            a["versi"] = hasil["versiTerbaru"].clone();
            return Ok(a);
        }
        if hasil["error"].is_string() && !force { continue; }
    }
    err(404, format!("aset update tidak ditemukan di rilis terbaru: {}", nama))
}
fn update_install(app: &App, job_id: &str) -> R<Value> {
    let (status, dest, berkas, tampil) = {
        let jobs = app.jobs.lock().unwrap();
        let job = jobs.iter().find(|j| j.spec.id == job_id)
            .ok_or_else(|| ApiErr(404, "job update tidak ditemukan (backend restart?)".into()))?;
        (job.status.clone(), job.spec.dest.clone(),
         job.spec.berkas.clone(), job.spec.tampil.clone())
    };
    if status != "selesai" || !dest.exists() {
        return err(409, format!("berkas update belum selesai diunduh (status {})", status));
    }
    let nama = dest.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| tampil.clone());
    let rendah = nama.to_lowercase();
    if rendah.ends_with(".apk") {
        return Ok(json!({"ok": true, "aksi": "apk", "berkas": berkas,
            "catatan": "Buka berkas ini dengan installer Android untuk memasang update AsterOS; backend tidak memasang APK host secara diam-diam."}));
    }
    if rendah.ends_with(".exe") && rendah.contains("setup") {
        #[cfg(windows)]
        {
            match Command::new(&dest).spawn() {
                Ok(_) => return Ok(json!({"ok": true, "aksi": "setup", "berkas": berkas,
                    "catatan": "Installer Windows dijalankan; ikuti jendela installer untuk menyelesaikan update."})),
                Err(e) => return Ok(json!({"ok": false, "aksi": "setup", "berkas": berkas,
                    "catatan": format!("Installer gagal dijalankan: {}; jalankan manual berkas ini.", e)})),
            }
        }
        #[cfg(not(windows))]
        return Ok(json!({"ok": false, "aksi": "manual", "berkas": berkas,
            "catatan": "Ini installer Windows (Setup.exe) dan backend ini tidak berjalan di Windows, jadi tidak dijalankan di sini. Jalankan berkas ini di Windows untuk update."}));
    }
    if rendah.ends_with(".exe") && rendah.contains("portable") {
        // Portable tidak bisa menimpa dirinya saat jalan: skrip .bat menunggu
        // proses selesai, mengganti berkas, lalu menjalankan ulang.
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("asteros-backend"));
        let bat = dest.with_file_name("pasang-update-portable.bat");
        let isi = format!("@echo off\r\nrem Update portable AsterOS: tunggu backend berhenti, ganti, jalankan ulang.\r\ntimeout /t 3 /nobreak >nul\r\ncopy /Y \"{}\" \"{}\"\r\nstart \"\" \"{}\"\r\ndel \"%~f0\"\r\n",
            dest.to_string_lossy(), exe.to_string_lossy(), exe.to_string_lossy());
        let _ = std::fs::write(&bat, isi);
        #[cfg(windows)]
        {
            match Command::new("cmd").args(["/C", &bat.to_string_lossy()]).spawn() {
                Ok(_) => return Ok(json!({"ok": true, "aksi": "portable-bat", "berkas": berkas,
                    "catatan": "Skrip pasang-update-portable.bat dijalankan: menunggu backend berhenti, mengganti berkas portable, lalu menjalankan ulang. Tutup AsterOS agar penggantian berjalan."})),
                Err(e) => return Ok(json!({"ok": false, "aksi": "portable-bat", "berkas": berkas,
                    "catatan": format!("Skrip .bat ditulis tetapi gagal dijalankan: {}", e)})),
            }
        }
        #[cfg(not(windows))]
        return Ok(json!({"ok": false, "aksi": "manual", "berkas": berkas,
            "catatan": "Skrip pasang-update-portable.bat sudah ditulis di folder updates, tetapi backend ini tidak berjalan di Windows sehingga .bat tidak dijalankan di sini. Di Windows skrip itu menunggu, mengganti berkas portable, lalu menjalankan ulang."}));
    }
    Ok(json!({"ok": true, "aksi": "manual", "berkas": berkas,
        "catatan": "Format berkas update ini tidak dipasang otomatis oleh backend; pasang manual dari berkas yang sudah terunduh."}))
}

/* ---------- router ---------- */
struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    raw_path_q: String,
    body: Vec<u8>,
    content_type: String,
}
impl Req {
    fn json(&self) -> R<Value> {
        if self.body.len() > BODY_MAX { return err(413, "body terlalu besar"); }
        if self.body.is_empty() { return Ok(json!({})); }
        serde_json::from_slice(&self.body)
            .map_err(|_| ApiErr(400, "JSON tidak valid".into()))
    }
    fn q(&self, k: &str) -> String { self.query.get(k).cloned().unwrap_or_default() }
}
fn mime_of(nama: &str) -> &'static str {
    let ext = nama.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png", "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif", "webp" => "image/webp", "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg", "wav" => "audio/wav", "ogg" => "audio/ogg",
        "webm" => "audio/webm", "mp4" => "video/mp4",
        "apk" => "application/vnd.android.package-archive",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        _ => "application/octet-stream",
    }
}
fn route(app: &Arc<App>, req: &Req) -> R<Resp> {
    let (m, p) = (req.method.as_str(), req.path.as_str());
    // Endpoint unkernel -> sidecar Node (lazy).
    let sidecar = matches!((m, p),
        ("POST", "/api/exec") | ("POST", "/api/terminal/session")
        | ("POST", "/api/terminal/send") | ("POST", "/api/terminal/close")
        | ("POST", "/api/packages/install") | ("POST", "/api/packages/remove")
        | ("POST", "/api/vm/restart") | ("POST", "/api/system/zram")
        | ("POST", "/api/ram/adaptive") | ("POST", "/api/os/linux")
        | ("GET", "/api/packages/installed") | ("GET", "/api/packages/search")
        | ("GET", "/api/packages/info"));
    if sidecar {
        return proxy_sidecar(app, m, &req.raw_path_q, &req.body, &req.content_type);
    }
    // ArtCraft office (WASM resmi storytold, paket artcraft-office):
    // /artcraft/<wordcraft|gridcraft|deckcraft>/... dari artcraft/<app>-web/<app>-web-<versi>/
    if (m == "GET" || m == "HEAD") && p.starts_with("/artcraft/") {
        let bagian: Vec<&str> = p.split('/').filter(|x| !x.is_empty()).collect();
        let nama = bagian.get(1).copied().unwrap_or("");
        if !["wordcraft", "gridcraft", "deckcraft"].contains(&nama) {
            return Err(ApiErr(404, "aplikasi ArtCraft tidak dikenal".into()));
        }
        let dasar = app.root.join("artcraft").join(format!("{nama}-web"));
        let sub = std::fs::read_dir(&dasar).ok().and_then(|rd| {
            rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with(&format!("{nama}-web-")))
        });
        let Some(sub) = sub else {
            return Err(ApiErr(404, "paket artcraft-office belum terpasang".into()));
        };
        let rel = if bagian.len() > 2 { bagian[2..].join("/") } else { "index.html".into() };
        if rel.split('/').any(|x| x == "..") {
            return Err(ApiErr(400, "path tidak valid".into()));
        }
        let abs = dasar.join(&sub).join(&rel);
        let mime = match abs.extension().and_then(|e| e.to_str()).unwrap_or("") {
            "html" => "text/html; charset=utf-8", "js" => "text/javascript",
            "wasm" => "application/wasm", "css" => "text/css",
            "json" => "application/json", "ico" => "image/x-icon",
            "png" => "image/png", "svg" => "image/svg+xml",
            _ => "application/octet-stream",
        };
        let buf = std::fs::read(&abs)
            .map_err(|_| ApiErr(404, "berkas ArtCraft tidak ada".into()))?;
        return Ok((200, mime.into(), buf, vec![]));
    }
    match (m, p) {
        ("GET" | "HEAD", "/" | "/index.html") => {
            let buf = std::fs::read(app.root.join("shell/index.html"))
                .map_err(|e| ApiErr(500, e.to_string()))?;
            Ok((200, "text/html; charset=utf-8".into(), buf, vec![]))
        }
        ("GET", "/api/health") => Ok(json_resp(200, json!({
            "ok": true, "app": "asteros-backend", "versi": versi_saat_ini()}))),
        ("GET", "/api/downloads") => {
            let mut jobs = app.jobs.lock().unwrap();
            let list: Vec<Value> = jobs.iter_mut().map(|j| job_json(j)).collect();
            Ok(json_resp(200, json!({"jobs": list})))
        }
        ("GET", "/api/apps/installed") =>
            Ok(json_resp(200, json!({"apps": installed_apps(app)}))),
        ("GET", "/api/update/check") =>
            Ok(json_resp(200, update_check(app, req.q("force") == "1"))),
        ("GET", "/api/status") => Ok(json_resp(200, status(app))),
        ("GET", "/api/containers") => Ok(json_resp(200, json!({
            "containers": containers(app), "jaringanLokal": jaringan_lokal(app)}))),
        ("GET", "/api/game/library") => Ok(json_resp(200, game_library(app))),
        ("GET", "/api/game/perf") => Ok(json_resp(200, game_perf(app))),
        ("GET", "/api/monitor/live") => Ok(json_resp(200, monitor_live(app))),
        ("GET", "/api/os/settings") => {
            if sidecar_running(app) {
                proxy_sidecar(app, m, &req.raw_path_q, &req.body, &req.content_type)
            } else { Ok(json_resp(200, os_settings_status_native(app))) }
        }
        ("POST", "/api/os/android") => {
            let b = req.json()?;
            let mut set = os_settings(app);
            if let (Some(dst), Some(src)) =
                (set["android"].as_object_mut(), b.as_object()) {
                for (k, v) in src { dst.insert(k.clone(), v.clone()); }
            }
            save_os_settings(app, &set);
            let berjalan = tinydroid_status(app)["berjalan"] == json!(true);
            Ok(json_resp(200, json!({"ok": true,
                "aksi": ["tersimpan ke data/os-settings.json",
                    if berjalan { "Tinydroid sedang jalan: flag baru berlaku setelah stop + start lagi" }
                    else { "flag locale/sim/share/adb/serve berlaku saat Tinydroid start berikutnya" },
                    "resolusi/DPI/RAM hanya saran tersimpan, tidak diklaim diterapkan"],
                "status": os_settings_status_native(app)})))
        }
        ("GET", "/api/monitor") => {
            // guest=1 -> sidecar unkernel (boot VM, angka guest asli).
            // Tanpa guest -> native Rust, tidak mem-boot VM hanya untuk mengukur host.
            if req.q("guest") == "1" {
                proxy_sidecar(app, m, &req.raw_path_q, &req.body, &req.content_type)
            } else {
                let live = monitor_live(app);
                Ok(json_resp(200, json!({
                    "vmHidup": sidecar_running(app), "bootMs": Value::Null,
                    "sections": {}, "host": live["host"], "backend": live["backend"],
                    "penyimpanan": live["penyimpanan"],
                    "guest": {"boot": sidecar_running(app),
                        "catatan": "guest tidak diukur di jalur native; minta /api/monitor?guest=1"},
                    "tinydroid": live["tinydroid"],
                    "containers": containers(app),
                    "jaringanLokal": jaringan_lokal(app), "error": Value::Null})))
            }
        }
        ("GET", "/api/ram/adaptive") => {
            if sidecar_running(app) {
                proxy_sidecar(app, m, &req.raw_path_q, &req.body, &req.content_type)
            } else { Ok(json_resp(200, ram_status_native(app))) }
        }
        ("GET", "/api/webapps") => Ok(json_resp(200, json!({"webapps": read_webapps(app)}))),
        ("GET", "/api/storage") => {
            ensure_data(app);
            let mut folder = vec![];
            let mut total = 0u64;
            for nama in ["Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video"] {
                let dir = app.data.join(nama);
                let ukuran = dir_size(&dir);
                folder.push(json!({"nama": nama, "ukuran": ukuran,
                    "berkas": count_files(&dir)}));
                total += ukuran;
            }
            let live = monitor_live(app);
            Ok(json_resp(200, json!({"folder": folder, "total": total,
                "totalDataByte": live["penyimpanan"]["dataByte"],
                "cacheApkByte": live["penyimpanan"]["cacheApkByte"],
                "disk": live["host"]["disk"], "lokasi": "data/"})))
        }
        ("GET", "/api/flatpak/search") => {
            let q = req.q("q").trim().to_string();
            if q.is_empty() || q.len() > 60
                || !q.chars().all(|c| c.is_alphanumeric() || " .+-_".contains(c)) {
                return err(400, "kata cari tidak valid");
            }
            let d = flathub_json("/search", "POST",
                Some(&json!({"query": q}).to_string()))?;
            let antre: Vec<String> = read_flatpak_queue(app).iter()
                .filter_map(|x| x["id"].as_str().map(|s| s.to_string())).collect();
            let hasil: Vec<Value> = d["hits"].as_array().cloned().unwrap_or_default()
                .iter().take(24).filter_map(|h| {
                    let id = h["app_id"].as_str().map(|s| s.to_string())
                        .unwrap_or_else(|| h["id"].as_str().unwrap_or("").replace('_', "."));
                    if !valid_flatpak_id(&id) { return None; }
                    Some(json!({"id": id, "nama": h["name"].as_str().unwrap_or(""),
                        "ringkasan": h["summary"].as_str().unwrap_or(""),
                        "ikon": h["icon"].as_str().unwrap_or(""),
                        "pengembang": h["developer_name"].as_str().unwrap_or(""),
                        "lisensi": h["project_license"].as_str().unwrap_or(""),
                        "arsitektur": h["arches"],
                        "terverifikasi": h["verification_verified"].as_bool().unwrap_or(false),
                        "unduhanSebulan": h["installs_last_month"].as_u64().unwrap_or(0),
                        "antre": antre.contains(&id)}))
                }).collect();
            Ok(json_resp(200, json!({"q": q, "hasil": hasil,
                "sumber": "Flathub (flathub.org/api/v2)"})))
        }
        ("GET", "/api/flatpak/info") => {
            let id = req.q("id");
            if !valid_flatpak_id(&id) { return err(400, "id Flatpak tidak valid"); }
            Ok(json_resp(200, flatpak_info(&id)?))
        }
        ("GET", "/api/flatpak/icon") => {
            let target = req.q("u");
            if !target.starts_with("https://dl.flathub.org/") {
                return err(400, "ikon hanya dari dl.flathub.org");
            }
            let r = curl_fetch(&target, "GET", None, 512 * 1024, true, 20)?;
            if r.code >= 400 { return err(502, format!("ikon Flathub HTTP {}", r.code)); }
            Ok((200, if r.ctype.is_empty() { "image/png".into() } else { r.ctype },
                r.body, vec![("Cache-Control".into(), "public, max-age=86400".into())]))
        }
        ("GET", "/api/webapps/icon") => {
            // Ikon webapp lewat backend: hindari gagal tunnel/CORS di shell,
            // SSRF dicek, redirect tidak diikuti (fallback glyph di shell).
            let target = req.q("u");
            assert_url_publik(&target)?;
            let r = curl_fetch(&target, "GET", None, 512 * 1024, false, 15)?;
            if r.code >= 300 { return err(502, format!("ikon webapp HTTP {}", r.code)); }
            if !r.ctype.starts_with("image/") && !r.ctype.is_empty() {
                return err(502, "ikon webapp bukan gambar");
            }
            Ok((200, if r.ctype.is_empty() { "image/png".into() } else { r.ctype },
                r.body, vec![("Cache-Control".into(), "public, max-age=86400".into())]))
        }
        ("GET", "/api/flatpak/queue") =>
            Ok(json_resp(200, json!({"antrean": read_flatpak_queue(app)}))),
        ("GET", "/api/flatpak/status") => {
            if sidecar_running(app) {
                return proxy_sidecar(app, m, &req.raw_path_q, &req.body, &req.content_type);
            }
            Ok(json_resp(200, json!({
                "paketTerpasang": saved_packages(app).iter().any(|x| x == "flatpak"),
                "catatan": "Aplikasi Flatpak belum bisa dijalankan di unkernel: bubblewrap gagal membuat mount slave, user namespace ditolak, dbus tidak ada, dan jaringan guest hanya menjangkau mirror Alpine. Aplikasi Flathub masuk antrean persisten sampai runtime-nya bisa jalan.",
                "uji": Value::Null, "antrean": read_flatpak_queue(app)})))
        }
        ("GET", "/api/android/tinydroid/status") =>
            Ok(json_resp(200, tinydroid_status(app))),
        ("GET", "/api/android") => {
            let mut antrean = read_queue(app);
            for a in antrean.iter_mut() {
                let nama = a["nama"].as_str().unwrap_or("").to_string();
                match std::fs::metadata(app.data.join("APK").join(&nama)) {
                    Ok(md) => { a["ukuran"] = json!(md.len()); a["berkasAda"] = json!(true); }
                    Err(_) => { a["berkasAda"] = json!(false); }
                }
            }
            let microg_apk: Vec<Value> = antrean.iter()
                .filter(|a| a["sumber"].as_str().unwrap_or("").starts_with("microG"))
                .map(|a| a["nama"].clone()).collect();
            let ada_microg = !microg_apk.is_empty();
            Ok(json_resp(200, json!({
                "tinydroid": tinydroid_status(app),
                "jaringan": {"hostDariApk":"10.0.2.2","backendDariApk":"http://10.0.2.2:8787",
                    "adb":"127.0.0.1:5555","folderBersama":"/sdcard/Computer",
                    "catatan":"APK -> backend AsterOS lewat 10.0.2.2:8787 (/api/status, /api/exec, /api/files). Container Alpine hidup di unkernel, jadi APK tidak menembak IP container langsung; backend yang meneruskan."},
                "microg": {"terintegrasi": false, "apkSiap": microg_apk,
                    "catatan": if ada_microg {
                        "APK microG asli sudah di antrean; pasang lewat Tinydroid. Berfungsi penuh butuh signature spoofing; Play Integrity tetap tidak lolos."
                    } else {
                        "microG belum disiapkan. Tombol Siapkan APK microG mengunduh GmsCore+GsfProxy+FakeStore asli dari repo resmi microg.org ke antrean." }},
                "antrean": antrean})))
        }
        ("GET", "/api/android/fdroid/info") => {
            let id = req.q("packageId");
            if !valid_package_id(&id) { return err(400, "packageId tidak valid"); }
            let d = curl_fetch(&format!("https://f-droid.org/api/v1/packages/{}", id),
                "GET", None, 4 * 1024 * 1024, true, 20)?;
            if d.code >= 400 { return err(404, "paket tidak ditemukan di F-Droid"); }
            let d: Value = serde_json::from_slice(&d.body)
                .map_err(|_| ApiErr(502, "respons F-Droid bukan JSON".into()))?;
            let svc = d["suggestedVersionCode"].as_u64().unwrap_or(0);
            let v = d["packages"].as_array().and_then(|a| a.iter()
                .find(|x| x["versionCode"].as_u64() == Some(svc))
                .or_else(|| a.first())).cloned().unwrap_or(json!({}));
            let url = format!("https://f-droid.org/repo/{}_{}.apk", id, svc);
            Ok(json_resp(200, json!({"packageId": id,
                "versi": v["versionName"].as_str().unwrap_or(""),
                "versionCode": svc, "ukuran": head_ukuran(&url),
                "ikon": format!("https://f-droid.org/repo/{}/en-US/icon.png", id),
                "url": url})))
        }
        ("GET", "/api/search") => {
            let q = req.q("q").trim().to_lowercase();
            if q.is_empty() {
                return Ok(json_resp(200, json!({"berkas": [], "paket": [], "apk": []})));
            }
            let mut all = vec![];
            walk_files(app, "", &mut all, 0);
            let berkas: Vec<Value> = all.into_iter()
                .filter(|i| i["nama"].as_str().unwrap_or("").to_lowercase().contains(&q))
                .take(30).collect();
            // paket terpasang butuh guest (sidecar), sama seperti Node
            let mut paket = vec![];
            if let Ok((_, _, body, _)) = proxy_sidecar(app, "GET",
                    "/api/packages/installed", &[], "application/json") {
                if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                    paket = v["terpasang"].as_array().cloned().unwrap_or_default()
                        .into_iter()
                        .filter(|x| x["nama"].as_str().unwrap_or("").contains(&q))
                        .take(20).collect();
                }
            }
            let apk: Vec<Value> = read_queue(app).into_iter()
                .filter(|a| a["nama"].as_str().unwrap_or("").to_lowercase().contains(&q))
                .collect();
            Ok(json_resp(200, json!({"q": q, "berkas": berkas, "paket": paket, "apk": apk})))
        }
        ("GET", "/api/files/download") => {
            let (abs, rel) = safe_existing(app, &req.q("path"))?;
            let md = std::fs::metadata(&abs).map_err(|e| ApiErr(500, e.to_string()))?;
            if !md.is_file() { return err(400, "bukan berkas"); }
            if md.len() > 128 * 1024 * 1024 { return err(413, "berkas terlalu besar"); }
            let nama = rel.rsplit('/').next().unwrap_or("berkas").replace('"', "");
            let buf = std::fs::read(&abs).map_err(|e| ApiErr(500, e.to_string()))?;
            let disp = if req.query.contains_key("inline") { "inline" } else { "attachment" };
            Ok((200, mime_of(&nama).into(), buf, vec![
                ("Content-Disposition".into(),
                 format!("{}; filename=\"{}\"", disp, nama))]))
        }
        ("GET", "/api/browser/status") => Ok(json_resp(200, browser_status(app))),
        ("GET", "/api/browser/servo") => {
            let w = req.q("w").parse::<u32>().unwrap_or(1000).clamp(320, 1600);
            let h = req.q("h").parse::<u32>().unwrap_or(750).clamp(320, 1600);
            let buf = servo_render(app, &req.q("url"), w, h)?;
            Ok((200, "image/png".into(), buf, vec![]))
        }
        ("GET", "/api/browser/chromium") => {
            let w = req.q("w").parse::<u32>().unwrap_or(1000).clamp(320, 1600);
            let h = req.q("h").parse::<u32>().unwrap_or(750).clamp(320, 1600);
            let buf = chromium_render(app, &req.q("url"), w, h)?;
            Ok((200, "image/png".into(), buf, vec![]))
        }
        ("GET", "/api/proxy") => {
            let target = req.q("url");
            if !(target.starts_with("http://") || target.starts_with("https://")) {
                return err(400, "URL tidak valid");
            }
            if url_aman(&target).is_none() {
                return err(403, "alamat lokal/pribadi ditolak");
            }
            let r = curl_fetch(&target, "GET", None, 16 * 1024 * 1024, true, 30)?;
            if r.ctype.contains("text/html") {
                let mut html = String::from_utf8_lossy(&r.body).into_owned();
                html = strip_csp_meta(&html);
                let base = format!("<base href=\"{}\">", r.final_url.replace('"', "&quot;"));
                html = match find_head_end(&html) {
                    Some(i) => format!("{}{}{}", &html[..i], base, &html[i..]),
                    None => format!("{}{}", base, html),
                };
                return Ok((200, "text/html; charset=utf-8".into(), html.into_bytes(), vec![]));
            }
            Ok((200, if r.ctype.is_empty() { "application/octet-stream".into() } else { r.ctype },
                r.body, vec![]))
        }
        ("GET", "/api/notifications") =>
            Ok(json_resp(200, json!({"notifikasi": read_notifs(app)}))),
        ("GET", "/api/files/info") => Ok(json_resp(200, file_info(app, &req.q("path"))?)),
        ("GET", "/api/files") => Ok(json_resp(200, list_files(app, &req.q("path"))?)),
        ("GET", "/api/files/read") => {
            let (abs, rel) = safe_existing(app, &req.q("path"))?;
            let md = std::fs::metadata(&abs).map_err(|e| ApiErr(500, e.to_string()))?;
            if !md.is_file() { return err(400, "bukan berkas"); }
            if md.len() > FILE_MAX {
                return err(413, "berkas terlalu besar untuk dibaca sebagai teks");
            }
            let content = std::fs::read_to_string(&abs)
                .map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"path": rel, "content": content, "ukuran": md.len()})))
        }
        ("POST", "/api/downloads") => {
            let b = req.json()?;
            Ok(json_resp(200, buat_unduhan(app, &b)?))
        }
        ("POST", "/api/downloads/cancel") => {
            let b = req.json()?;
            let id = b["id"].as_str().unwrap_or("").to_string();
            let mut jobs = app.jobs.lock().unwrap();
            let job = jobs.iter_mut().find(|j| j.spec.id == id)
                .ok_or_else(|| ApiErr(404, "job tidak ditemukan".into()))?;
            if job.status == "mengunduh" {
                job.dibatalkan = true;
                job.status = "dibatalkan".into();
                job.kecepatan = 0;
                job.generasi += 1;
                if let Some(mut c) = job.child.take() {
                    let _ = c.kill(); let _ = c.wait(); // reap, .part dipertahankan
                }
            }
            Ok(json_resp(200, json!({"ok": true, "job": job_json(job)})))
        }
        ("POST", "/api/downloads/resume") => {
            let b = req.json()?;
            let id = b["id"].as_str().unwrap_or("").to_string();
            let (spec, gen, out) = {
                let mut jobs = app.jobs.lock().unwrap();
                let job = jobs.iter_mut().find(|j| j.spec.id == id)
                    .ok_or_else(|| ApiErr(404, "job tidak ditemukan".into()))?;
                if job.status == "mengunduh" || job.status == "selesai" {
                    return Ok(json_resp(200, json!({"ok": true, "job": job_json(job)})));
                }
                job.dibatalkan = false;
                job.status = "mengunduh".into();
                job.error = None;
                job.child = None;
                job.generasi += 1;
                job.last_bytes = std::fs::metadata(&job.spec.part)
                    .map(|m| m.len()).unwrap_or(0);
                job.last_at = Instant::now();
                (job.spec.clone(), job.generasi, job_json(job))
            };
            let app2 = app.clone();
            std::thread::spawn(move || run_download(app2, spec, gen));
            Ok(json_resp(200, json!({"ok": true, "job": out})))
        }
        ("POST", "/api/update/download") => {
            let b = req.json()?;
            let nama = b["nama"].as_str().unwrap_or("");
            if nama.is_empty() { return err(400, "isi nama aset update"); }
            let mut body = b.clone();
            body["jenis"] = json!("update");
            Ok(json_resp(200, buat_unduhan(app, &body)?))
        }
        ("POST", "/api/update/install") => {
            let b = req.json()?;
            let job_id = b["jobId"].as_str().unwrap_or("");
            if job_id.is_empty() { return err(400, "isi jobId"); }
            Ok(json_resp(200, update_install(app, job_id)?))
        }
        ("POST", "/api/game/optimize") => {
            let b = req.json()?;
            let target = b["target"].as_str()
                .filter(|t| ["android", "linux", "web"].contains(t));
            let nama: String = b["nama"].as_str().unwrap_or("").chars().take(120)
                .filter(|c| c.is_alphanumeric() || " .@/-_".contains(*c)).collect();
            Ok(json_resp(200, game_optimize(app,
                b["on"].as_bool().unwrap_or(false), target,
                if nama.is_empty() { None } else { Some(&nama) })))
        }
        ("POST", "/api/webapps") => {
            let b = req.json()?;
            let entry = resolve_webapp(b["url"].as_str().unwrap_or(""))?;
            let mut webapps = read_webapps(app);
            let pos = webapps.iter().position(|x| x["id"] == entry["id"]
                || x["url"] == entry["url"]);
            let sudah_ada = pos.is_some();
            let tersimpan = match pos {
                Some(i) => {
                    let id = webapps[i]["id"].clone();
                    let mut merged = entry.clone();
                    merged["id"] = id;
                    webapps[i] = merged.clone();
                    merged
                }
                None => { webapps.push(entry.clone()); entry }
            };
            write_webapps(app, &webapps);
            add_notif(app, &format!("Web app {} {}",
                tersimpan["nama"].as_str().unwrap_or(""),
                if sudah_ada { "diperbarui" } else { "ditambahkan" }),
                tersimpan["url"].as_str().unwrap_or(""), "browser");
            Ok(json_resp(200, json!({"ok": true, "sudahAda": sudah_ada,
                "webapp": tersimpan, "webapps": webapps})))
        }
        ("POST", "/api/files/upload") => {
            let dir = req.q("path");
            let nama = req.q("name").rsplit(['\\', '/']).next().unwrap_or("").to_string();
            if nama.is_empty() || nama == "." || nama == ".." {
                return err(400, "nama berkas tidak valid");
            }
            if req.body.len() > UPLOAD_MAX { return err(413, "berkas terlalu besar"); }
            let rel_in = if dir.is_empty() { nama.clone() } else { format!("{}/{}", dir, nama) };
            let (abs, rel) = safe_path(app, &rel_in)?;
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| ApiErr(500, e.to_string()))?;
            }
            // cek symlink induk
            let parent_rel = rel.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
            safe_existing(app, parent_rel)?;
            std::fs::write(&abs, &req.body).map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"ok": true, "path": rel, "ukuran": req.body.len()})))
        }
        ("POST", "/api/android/tinydroid/start") => {
            let r = start_tinydroid(app, None);
            Ok(json_resp(if r["ok"] == json!(true) { 200 } else { 502 }, r))
        }
        ("POST", "/api/android/tinydroid/stop") => {
            let mut td = app.td.lock().unwrap();
            if let Some(mut c) = td.child.take() { let _ = c.kill(); }
            drop(td);
            Ok(json_resp(200, merge(json!({"ok": true}), tinydroid_status(app))))
        }
        ("POST", "/api/android/run") => {
            let b = req.json()?;
            let nama = b["nama"].as_str().unwrap_or("")
                .rsplit(['\\', '/']).next().unwrap_or("").to_string();
            if !nama.to_lowercase().ends_with(".apk") {
                return err(400, "nama APK tidak valid");
            }
            let apk_path = app.data.join("APK").join(&nama);
            if !apk_path.exists() {
                return err(404, format!("berkas APK tidak ada di data/APK: {}", nama));
            }
            let r = start_tinydroid(app, Some(&apk_path));
            let ok = r["ok"] == json!(true);
            let mut q = read_queue(app);
            if let Some(i) = q.iter().position(|x| x["nama"].as_str() == Some(&nama)) {
                q[i]["status"] = json!(if ok {
                    "dipasang/dijalankan di Tinydroid".to_string()
                } else {
                    format!("gagal jalan: {}",
                        r["error"].as_str().unwrap_or("lihat log Tinydroid")
                            .chars().take(200).collect::<String>())
                });
                q[i]["terakhirDicoba"] = json!(iso_now());
                write_queue(app, &q);
            }
            if ok {
                add_notif(app, &format!("APK {} jalan di Tinydroid", nama),
                    &format!("Layar Android: {}", r["urlLayar"].as_str().unwrap_or("")),
                    "android");
            }
            let mut out = r;
            out["nama"] = json!(nama);
            out["antrean"] = json!(q);
            Ok(json_resp(if ok { 200 } else { 502 }, out))
        }
        ("POST", "/api/android/apk") => {
            let nama = req.q("name").rsplit(['\\', '/']).next().unwrap_or("").to_string();
            if !nama.to_lowercase().ends_with(".apk") {
                return err(400, "berkas harus .apk");
            }
            if req.body.len() > APK_MAX { return err(413, "berkas terlalu besar"); }
            ensure_data(app);
            let (abs, _) = safe_path(app, &format!("APK/{}", nama))?;
            std::fs::write(&abs, &req.body).map_err(|e| ApiErr(500, e.to_string()))?;
            let info = parse_apk(&req.body);
            let antrean = queue_add(app, json!({"nama": nama,
                "ukuran": req.body.len(), "sumber": "sideload",
                "status": "antre — siap dipasang ke Tinydroid", "info": info,
                "ditambah": iso_now()}));
            register_app(app, json!({
                "id": stem_berkas(&nama), "nama": stem_berkas(&nama),
                "jenis": "android", "packageId": Value::Null, "versi": "",
                "ukuran": req.body.len(), "ikon": "",
                "status": "antre — siap dipasang ke Tinydroid",
                "sumber": "sideload", "berkas": format!("APK/{}", nama),
                "url": "", "ditambah": iso_now()}));
            add_notif(app, &format!("APK {} masuk antrean", nama),
                "Tersimpan persisten; pasang dari jendela Android.", "android");
            Ok(json_resp(200, json!({"ok": true, "nama": nama,
                "ukuran": req.body.len(), "info": info, "antrean": antrean})))
        }
        ("POST", "/api/android/fdroid") => {
            // Dulu sinkron memblokir sampai APK selesai; sekarang job async.
            let b = req.json()?;
            let id = b["packageId"].as_str().unwrap_or("");
            if !valid_package_id(id) { return err(400, "packageId tidak valid"); }
            let job = job_fdroid(app, "fdroid", id, None)?;
            Ok(json_resp(200, json!({"ok": true, "job": job.clone(),
                "nama": job["berkas"].as_str().unwrap_or("").rsplit('/').next().unwrap_or(""),
                "versi": job["versi"], "ukuran": job["total"],
                "antrean": read_queue(app)})))
        }
        ("POST", "/api/android/microg") => {
            // 3 job async (gms/gsf/vending), bukan unduhan sinkron 180 dtk.
            let jobs = jobs_microg(app)?;
            let berkas: Vec<Value> = jobs.iter().map(|j| json!({
                "nama": j["berkas"].as_str().unwrap_or("").rsplit('/').next().unwrap_or(""),
                "packageId": j["packageId"], "versi": j["versi"],
                "ukuran": j["total"]})).collect();
            Ok(json_resp(200, json!({"ok": true, "jobs": jobs,
                "job": jobs[0].clone(), "berkas": berkas,
                "catatan": "microG diunduh sebagai job async; berfungsi penuh butuh signature spoofing di Tinydroid, Play Integrity tetap tidak lolos."})))
        }
        ("POST", "/api/flatpak/queue") => {
            let b = req.json()?;
            let id = b["id"].as_str().unwrap_or("");
            if !valid_flatpak_id(id) { return err(400, "id Flatpak tidak valid"); }
            let info = flatpak_info(id)?;
            let mut q = read_flatpak_queue(app);
            let mut entry = info.clone();
            entry["status"] = json!("antre — runtime Flatpak belum bisa jalan di unkernel");
            entry["ditambah"] = json!(iso_now());
            if let Some(i) = q.iter().position(|x| x["id"].as_str() == Some(id)) {
                let mut merged = q[i].clone();
                if let (Some(o), Some(n)) = (merged.as_object_mut(), entry.as_object()) {
                    for (k, v) in n { o.insert(k.clone(), v.clone()); }
                }
                q[i] = merged;
            } else { q.push(entry); }
            write_flatpak_queue(app, &q);
            add_notif(app, &format!("Flatpak {} masuk antrean",
                info["nama"].as_str().unwrap_or(id)),
                "Runtime Flatpak belum bisa jalan di unkernel — antrean tersimpan persisten.",
                "store");
            Ok(json_resp(200, json!({"ok": true, "antrean": q})))
        }
        ("POST" | "PUT", "/api/files/write") => {
            let b = req.json()?;
            let rel = b["path"].as_str().unwrap_or("");
            let content = b["content"].as_str().unwrap_or("");
            if rel.trim().is_empty() { return err(400, "path kosong"); }
            if content.len() as u64 > FILE_MAX {
                return err(413, format!("berkas melebihi {} KB", FILE_MAX / 1024));
            }
            let (abs, clean) = safe_path(app, rel)?;
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| ApiErr(500, e.to_string()))?;
            }
            let parent_rel = clean.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
            safe_existing(app, parent_rel)?;
            std::fs::write(&abs, content).map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"ok": true, "path": clean,
                "ukuran": content.len()})))
        }
        ("POST", "/api/notifications") => {
            let b = req.json()?;
            let judul = b["judul"].as_str().unwrap_or("");
            if judul.trim().is_empty() { return err(400, "judul kosong"); }
            let list = add_notif(app, judul, b["isi"].as_str().unwrap_or(""),
                b["app"].as_str().unwrap_or(""));
            Ok(json_resp(200, json!({"ok": true, "notifikasi": list})))
        }
        ("POST", "/api/notifications/read") => {
            let mut list = read_notifs(app);
            for n in list.iter_mut() { n["dibaca"] = json!(true); }
            write_notifs(app, &list);
            Ok(json_resp(200, json!({"ok": true, "notifikasi": list})))
        }
        ("POST", "/api/files/rename") => {
            let b = req.json()?;
            let (src_abs, src_rel) = safe_existing(app, b["path"].as_str().unwrap_or(""))?;
            if src_rel.is_empty() {
                return err(400, "folder data tidak boleh diganti nama");
            }
            let nama = valid_name(b["name"].as_str().unwrap_or(""))?;
            let parent = src_rel.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
            let dest_rel = if parent.is_empty() { nama.clone() }
                else { format!("{}/{}", parent, nama) };
            let (dest_abs, dest_rel) = safe_path(app, &dest_rel)?;
            if dest_abs.exists() {
                return err(409, format!("nama sudah dipakai: {}", nama));
            }
            std::fs::rename(&src_abs, &dest_abs)
                .map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"ok": true, "path": dest_rel})))
        }
        ("POST", "/api/files/copy" | "/api/files/move") => {
            let b = req.json()?;
            let (src_abs, src_rel) = safe_existing(app, b["from"].as_str().unwrap_or(""))?;
            if src_rel.is_empty() {
                return err(400, "folder data tidak boleh disalin/dipindah");
            }
            let (dst_abs, dst_rel) = safe_existing(app, b["toDir"].as_str().unwrap_or(""))?;
            if !dst_abs.is_dir() { return err(400, "tujuan bukan folder"); }
            if dst_rel == src_rel || dst_rel.starts_with(&format!("{}/", src_rel)) {
                return err(400, "tidak bisa memindah folder ke dalam dirinya sendiri");
            }
            let base = src_rel.rsplit('/').next().unwrap_or("");
            let nama = unique_dest(&dst_abs, base);
            let dest_rel = if dst_rel.is_empty() { nama.clone() }
                else { format!("{}/{}", dst_rel, nama) };
            let (dest_abs, dest_rel) = safe_path(app, &dest_rel)?;
            if p.ends_with("copy") {
                copy_recursive(&src_abs, &dest_abs)
                    .map_err(|e| ApiErr(500, e.to_string()))?;
            } else {
                std::fs::rename(&src_abs, &dest_abs)
                    .map_err(|e| ApiErr(500, e.to_string()))?;
            }
            Ok(json_resp(200, json!({"ok": true, "path": dest_rel})))
        }
        ("POST", "/api/files/mkdir") => {
            let b = req.json()?;
            let (abs, clean) = safe_path(app, b["path"].as_str().unwrap_or(""))?;
            if clean.is_empty() { return err(400, "path kosong"); }
            std::fs::create_dir_all(&abs).map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"ok": true, "path": clean})))
        }
        ("DELETE", "/api/apps/installed") => {
            let id = req.q("id");
            if id.is_empty() { return err(400, "isi ?id=<id aplikasi>"); }
            Ok(json_resp(200, hapus_installed(app, &id)?))
        }
        ("DELETE", "/api/webapps") => {
            let id = req.q("id");
            if id.is_empty() { return err(400, "isi ?id=<id webapp>"); }
            let sebelum = read_webapps(app);
            let webapps: Vec<Value> = sebelum.iter()
                .filter(|x| x["id"].as_str() != Some(&id)).cloned().collect();
            if webapps.len() == sebelum.len() {
                return Ok(json_resp(404, json!({"ok": false,
                    "error": format!("webapp tidak ditemukan: {}", id),
                    "webapps": webapps})));
            }
            write_webapps(app, &webapps);
            Ok(json_resp(200, json!({"ok": true, "dihapus": id, "webapps": webapps})))
        }
        ("DELETE", "/api/flatpak/queue") => {
            let id = req.q("id");
            let q: Vec<Value> = read_flatpak_queue(app).into_iter()
                .filter(|x| x["id"].as_str() != Some(&id)).collect();
            write_flatpak_queue(app, &q);
            Ok(json_resp(200, json!({"ok": true, "antrean": q})))
        }
        ("DELETE", "/api/android/queue") => {
            let nama = req.q("name").rsplit(['\\', '/']).next().unwrap_or("").to_string();
            let q: Vec<Value> = read_queue(app).into_iter()
                .filter(|x| x["nama"].as_str() != Some(&nama)).collect();
            write_queue(app, &q);
            if req.q("hapusFile") == "1" && !nama.is_empty() {
                let _ = std::fs::remove_file(app.data.join("APK").join(&nama));
            }
            Ok(json_resp(200, json!({"ok": true, "antrean": q})))
        }
        ("DELETE", "/api/notifications") => {
            let id = req.q("id");
            let list: Vec<Value> = if id.is_empty() { vec![] } else {
                read_notifs(app).into_iter()
                    .filter(|n| n["id"].as_str() != Some(&id)).collect()
            };
            write_notifs(app, &list);
            Ok(json_resp(200, json!({"ok": true, "notifikasi": list})))
        }
        ("DELETE", "/api/files") => {
            let (abs, rel) = safe_existing(app, &req.q("path"))?;
            if rel.is_empty() { return err(400, "folder data tidak boleh dihapus"); }
            if abs.is_dir() { std::fs::remove_dir_all(&abs) }
            else { std::fs::remove_file(&abs) }
                .map_err(|e| ApiErr(500, e.to_string()))?;
            Ok(json_resp(200, json!({"ok": true, "path": rel})))
        }
        _ => {
            if let Some(name) = p.strip_prefix("/api/state/") {
                if !STATE_NAMES.contains(&name) {
                    return err(404, "state tidak dikenal");
                }
                let file = app.data.join(format!("state-{}.json", name));
                return match m {
                    "GET" => Ok(json_resp(200, read_json_file(&file, json!({})))),
                    "POST" => {
                        let b = req.json()?;
                        if b.to_string().len() > 262144 {
                            return err(413, "state terlalu besar");
                        }
                        ensure_data(app);
                        write_json_file(&file, &b);
                        Ok(json_resp(200, json!({"ok": true, "name": name})))
                    }
                    _ => err(405, "metode tidak didukung"),
                };
            }
            if m == "GET" {
                err(404, "tidak ditemukan")
            } else {
                err(405, "metode tidak didukung")
            }
        }
    }
}
fn valid_package_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2 && parts.iter().all(|p| !p.is_empty()
        && p.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
        && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}
fn strip_csp_meta(html: &str) -> String {
    let lower = html.to_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    while let Some(i) = lower[pos..].find("<meta") {
        let start = pos + i;
        let end = match lower[start..].find('>') {
            Some(e) => start + e + 1, None => break };
        let tag = &lower[start..end];
        out.push_str(&html[pos..start]);
        if !(tag.contains("http-equiv") && tag.contains("content-security-policy")) {
            out.push_str(&html[start..end]);
        }
        pos = end;
    }
    out.push_str(&html[pos..]);
    out
}
fn find_head_end(html: &str) -> Option<usize> {
    let lower = html.to_lowercase();
    let i = lower.find("<head")?;
    lower[i..].find('>').map(|e| i + e + 1)
}

/* ---------- HTTP server std ---------- */
fn handle_conn(app: Arc<App>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s, Err(_) => return });
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() { return; }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 { return; }
    let method = parts[0].to_string();
    let raw_path_q = parts[1].to_string();
    let (mut content_length, mut content_type) = (0usize, String::new());
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if line == "\r\n" || line == "\n" { break; }
                if let Some((k, v)) = line.split_once(':') {
                    match k.trim().to_lowercase().as_str() {
                        "content-length" => content_length =
                            v.trim().parse().unwrap_or(0),
                        "content-type" => content_type = v.trim().to_string(),
                        "expect" if v.trim().eq_ignore_ascii_case("100-continue") => {
                            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                        }
                        _ => {}
                    }
                }
            }
            Err(_) => return,
        }
    }
    if content_length > APK_MAX + 65536 {
        let body = json!({"error": "body terlalu besar"}).to_string();
        let _ = stream.write_all(format!(
            "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(), body).as_bytes());
        return;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() { return; }
    let (path_raw, query_raw) = raw_path_q.split_once('?').unwrap_or((&raw_path_q, ""));
    let req = Req {
        method: method.clone(),
        path: pct_decode(path_raw),
        query: parse_query(query_raw),
        raw_path_q,
        body,
        content_type: if content_type.is_empty() {
            "application/json".into() } else { content_type },
    };
    let (code, ctype, resp_body, extra) = match route(&app, &req) {
        Ok(r) => r,
        Err(ApiErr(code, msg)) => {
            // 404 GET menyertakan path, sama seperti Node
            let v = if code == 404 && method == "GET" && msg == "tidak ditemukan" {
                json!({"error": msg, "path": req.path})
            } else { json!({"error": msg}) };
            json_resp(code, v)
        }
    };
    let reason = match code {
        200 => "OK", 400 => "Bad Request", 403 => "Forbidden",
        404 => "Not Found", 405 => "Method Not Allowed",
        409 => "Conflict", 413 => "Payload Too Large",
        502 => "Bad Gateway", 503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nCross-Origin-Resource-Policy: same-origin\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        code, reason, ctype, resp_body.len());
    for (k, v) in &extra {
        if k.eq_ignore_ascii_case("cache-control") {
            head = head.replace("Cache-Control: no-store\r\n", "");
        }
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" { let _ = stream.write_all(&resp_body); }
}
fn main() {
    let exe_dir = std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    // root AsterOS: ASTER_ROOT, atau folder induk bila binary di backend-rust/target/*,
    // atau cwd bila ada shell/index.html di sana.
    let root = std::env::var("ASTER_ROOT").map(PathBuf::from).unwrap_or_else(|_| {
        let mut dir = exe_dir.clone();
        for _ in 0..5 {
            if dir.join("shell/index.html").exists() { return dir; }
            if !dir.pop() { break; }
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if cwd.join("shell/index.html").exists() { return cwd; }
        if cwd.join("asteros/shell/index.html").exists() { return cwd.join("asteros"); }
        exe_dir
    });
    let data = std::env::var("ASTER_DATA").map(PathBuf::from)
        .unwrap_or_else(|_| root.join("data"));
    let port: u16 = std::env::var("PORT").ok()
        .and_then(|v| v.parse().ok()).unwrap_or(8787);
    let sidecar_port: u16 = std::env::var("ASTER_NODE_PORT").ok()
        .and_then(|v| v.parse().ok()).unwrap_or(18787);
    let os_awal = sanitize_os(&read_json_file(&data.join("os-settings.json"), json!({})));
    let ram_awal = os_awal["linux"]["ramMiB"].as_i64().unwrap_or(256);
    let mode_awal = os_awal["linux"]["ramMode"].as_str().unwrap_or("manual").to_string();
    let app = Arc::new(App {
        root, data, sidecar_port,
        sidecar: Mutex::new(None),
        td: Mutex::new(TdState {
            child: None,
            log: Arc::new(Mutex::new(vec![])),
            last: Value::Null,
        }),
        ram_cache: Mutex::new((ram_awal, mode_awal)),
        containers_cache: Mutex::new(None),
        jobs: Mutex::new(vec![]),
        registry_lock: Mutex::new(()),
        mulai: Instant::now(),
    });
    ensure_data(&app);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("bind 127.0.0.1:{} gagal: {}", port, e));
    println!("AsterOS backend Rust: http://127.0.0.1:{}/  (COOP/COEP, terminal asli via sidecar Node lazy, data persisten)", port);
    for stream in listener.incoming() {
        if let Ok(s) = stream {
            let app2 = app.clone();
            std::thread::spawn(move || handle_conn(app2, s));
        }
    }
}
