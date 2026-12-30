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
    for d in ["", "Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video"] {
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
fn get_priority() -> Value {
    #[cfg(unix)]
    unsafe {
        let p = libc::getpriority(libc::PRIO_PROCESS, 0);
        if p == -1 && *libc::__errno_location() != 0 { return Value::Null; }
        return json!(p);
    }
    #[allow(unreachable_code)] Value::Null
}
fn set_priority(nice: i32) -> Result<(), String> {
    #[cfg(unix)]
    unsafe {
        if libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0 { return Ok(()); }
        return Err(format!("errno {}", *libc::__errno_location()));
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
fn route(app: &App, req: &Req) -> R<Resp> {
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
            Ok(json_resp(200, json!({"packageId": id,
                "versi": v["versionName"].as_str().unwrap_or(""),
                "versionCode": svc,
                "url": format!("https://f-droid.org/repo/{}_{}.apk", id, svc)})))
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
            add_notif(app, &format!("APK {} masuk antrean", nama),
                "Tersimpan persisten; pasang dari jendela Android.", "android");
            Ok(json_resp(200, json!({"ok": true, "nama": nama,
                "ukuran": req.body.len(), "info": info, "antrean": antrean})))
        }
        ("POST", "/api/android/fdroid") => {
            let b = req.json()?;
            let id = b["packageId"].as_str().unwrap_or("");
            if !valid_package_id(id) { return err(400, "packageId tidak valid"); }
            let meta = curl_fetch(&format!("https://f-droid.org/api/v1/packages/{}", id),
                "GET", None, 4 * 1024 * 1024, true, 20)?;
            let meta: Value = serde_json::from_slice(&meta.body).unwrap_or(Value::Null);
            let svc = meta["suggestedVersionCode"].as_u64().unwrap_or(0);
            if svc == 0 { return err(404, "paket tidak ditemukan di F-Droid"); }
            let v = meta["packages"].as_array().and_then(|a| a.iter()
                .find(|x| x["versionCode"].as_u64() == Some(svc))).cloned()
                .unwrap_or(json!({}));
            let apk = curl_fetch(&format!("https://f-droid.org/repo/{}_{}.apk", id, svc),
                "GET", None, APK_MAX, true, 120)?;
            if apk.code >= 400 {
                return err(502, format!("unduhan APK F-Droid gagal: HTTP {}", apk.code));
            }
            ensure_data(app);
            let nama = format!("{}_{}.apk", id, svc);
            std::fs::write(app.data.join("APK").join(&nama), &apk.body)
                .map_err(|e| ApiErr(500, e.to_string()))?;
            let info = parse_apk(&apk.body);
            let versi = v["versionName"].as_str().unwrap_or("").to_string();
            let antrean = queue_add(app, json!({"nama": nama,
                "ukuran": apk.body.len(), "sumber": "F-Droid", "packageId": id,
                "versi": if versi.is_empty() { svc.to_string() } else { versi.clone() },
                "status": "antre — siap dipasang ke Tinydroid", "info": info,
                "ditambah": iso_now()}));
            add_notif(app, &format!("Unduhan F-Droid selesai: {}", nama),
                "APK asli terunduh dan masuk antrean install.", "fdroid");
            Ok(json_resp(200, json!({"ok": true, "nama": nama,
                "ukuran": apk.body.len(), "versi": versi, "info": info,
                "antrean": antrean})))
        }
        ("POST", "/api/android/microg") => {
            let idx = curl_fetch("https://microg.org/fdroid/repo/index-v1.json",
                "GET", None, 32 * 1024 * 1024, true, 30)?;
            let idx: Value = serde_json::from_slice(&idx.body).unwrap_or(Value::Null);
            if idx["packages"].is_null() {
                return err(502, "indeks repo microG tidak terjangkau");
            }
            ensure_data(app);
            let mut berkas = vec![];
            for id in ["com.google.android.gms", "com.google.android.gsf", "com.android.vending"] {
                let v = match idx["packages"][id].as_array().and_then(|a| a.first()) {
                    Some(v) => v.clone(), None => continue };
                let nama = v["apkName"].as_str().unwrap_or("").to_string();
                if nama.is_empty() { continue; }
                let dest = app.data.join("APK").join(&nama);
                let existing = std::fs::read(&dest).unwrap_or_default();
                let buf = if !existing.is_empty()
                    && existing.len() as u64 == v["size"].as_u64().unwrap_or(0) {
                    existing
                } else {
                    let r = curl_fetch(
                        &format!("https://microg.org/fdroid/repo/{}", nama),
                        "GET", None, APK_MAX, true, 180)?;
                    if r.code >= 400 {
                        return err(502, format!(
                            "unduhan microG gagal: HTTP {} {}", r.code, nama));
                    }
                    std::fs::write(&dest, &r.body)
                        .map_err(|e| ApiErr(500, e.to_string()))?;
                    r.body
                };
                queue_add(app, json!({"nama": nama, "ukuran": buf.len(),
                    "sumber": "microG (repo resmi microg.org)", "packageId": id,
                    "versi": v["versionName"],
                    "status": "antre — siap dipasang ke Tinydroid (butuh signature spoofing agar berfungsi penuh)",
                    "info": parse_apk(&buf), "ditambah": iso_now()}));
                berkas.push(json!({"nama": nama, "packageId": id,
                    "versi": v["versionName"], "ukuran": buf.len()}));
            }
            add_notif(app, "APK microG asli siap di antrean",
                &format!("{} — pasang lewat jendela Android.",
                    berkas.iter().filter_map(|b| b["nama"].as_str())
                        .collect::<Vec<_>>().join(", ")), "microg");
            Ok(json_resp(200, json!({"ok": true, "berkas": berkas,
                "catatan": "microG terunduh asli; berfungsi penuh butuh signature spoofing di Tinydroid, Play Integrity tetap tidak lolos."})))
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
