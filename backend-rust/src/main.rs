// AsterOS backend — Rust tuan rumah, satu binary hemat RAM.
// API kompatibel dengan backend Node (backend/server.mjs) yang tetap
// dipertahankan sebagai fallback. Endpoint yang butuh unkernel (library
// JS: exec/PTY/paket/monitor/RAM guest) diteruskan ke proses Node anak
// (sidecar server.mjs di port internal) yang baru dinyalakan saat pertama
// kali dibutuhkan; semua endpoint lain native Rust.
// Bind dikunci 127.0.0.1: exec/file tidak boleh terekspos LAN.
mod apkmeta;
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
struct DuState {
    child: Option<Child>,
    log: Arc<Mutex<Vec<String>>>,
    paket: String,
    lebar: i64,
    tinggi: i64,
    mulai: Option<Instant>,
    frame_terakhir: Mutex<(u64, Instant, u64)>, // mtime ms, kapan disajikan, hitungan
}
#[derive(Clone)]
struct DeltaState {
    fase: String, // diam|memeriksa|mengunduh|memverifikasi|menerapkan|selesai|gagal|rollback
    persen: f64,
    byte_diunduh: u64,
    total_unduh: u64,
    pesan: String,
    error: Option<String>,
    versi_baru: Option<String>,
    perlu_restart: bool,
    diterapkan: Vec<String>,
    di_stage: Vec<String>,
}
impl Default for DeltaState {
    fn default() -> Self {
        DeltaState { fase: "diam".into(), persen: 0.0, byte_diunduh: 0,
            total_unduh: 0, pesan: "belum ada update delta berjalan".into(),
            error: None, versi_baru: None, perlu_restart: false,
            diterapkan: vec![], di_stage: vec![] }
    }
}
struct App {
    root: PathBuf,
    data: PathBuf,
    port: u16,
    // Port dasar sidecar (default 18787); port aktif bisa bergeser
    // 18787..=18796 bila dasar diduduki sisa proses lama/aplikasi lain.
    sidecar_base_port: u16,
    sidecar_port: Mutex<u16>,
    sidecar: Mutex<Option<Child>>,
    sidecar_eksternal: Mutex<bool>, // sidecar lama sehat yang dipakai ulang
    sidecar_lock: Mutex<()>,
    delta: Mutex<DeltaState>,
    td: Mutex<TdState>,
    du: Mutex<DuState>,
    ram_cache: Mutex<(i64, String)>, // alokasiMiB, mode (cermin state sidecar)
    containers_cache: Mutex<Option<(Instant, Value)>>,
    jobs: Mutex<Vec<DlJob>>,
    registry_lock: Mutex<()>,
    td_extract_lock: Mutex<()>,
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
    for d in ["", "Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video", "updates", "packages", "icons"] {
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
    // Label/package/versi asli dari AndroidManifest biner + resources.arsc.
    let meta = apkmeta::apk_meta_buf(buf);
    info["label"] = json!(meta.label);
    info["packageId"] = if meta.package_id.is_empty() { Value::Null }
        else { json!(meta.package_id) };
    info["versi"] = json!(meta.versi);
    info["versionCode"] = json!(meta.version_code);
    info["ikonPath"] = json!(meta.ikon_path);
    info
}
/* Nama tampilan yang sudah diketahui (fallback bila label APK tidak
   terbaca; label asli dari manifest tetap yang utama). */
fn nama_dikenal(package_id: &str) -> Option<&'static str> {
    match package_id {
        "org.fdroid.fdroid" => Some("F-Droid"),
        "com.aurora.store" => Some("Aurora Store"),
        "org.schabi.newpipe" => Some("NewPipe"),
        "com.google.android.gms" => Some("microG Services"),
        "com.google.android.gsf" => Some("microG Services Framework Proxy"),
        "com.android.vending" => Some("microG Companion"),
        _ => None,
    }
}
fn label_terbaik(meta: &apkmeta::ApkMeta, tampil: &str,
                 package_id: &str, nama_file: &str) -> String {
    if !meta.label.trim().is_empty() { return meta.label.trim().to_string(); }
    let tampil = tampil.trim();
    if !tampil.is_empty() && !tampil.to_lowercase().ends_with(".apk")
        && !valid_package_id(tampil) && tampil != stem_berkas(nama_file) {
        return tampil.to_string();
    }
    if let Some(n) = nama_dikenal(package_id) { return n.to_string(); }
    if !package_id.is_empty() { return package_id.to_string(); }
    stem_berkas(nama_file)
}
/* Simpan ikon asli dari APK ke data/icons/<id>.<ext>; kembalikan URL
   endpoint ikon ("" bila APK tidak punya ikon raster). */
fn simpan_ikon_apk(app: &App, id: &str, meta: &apkmeta::ApkMeta) -> String {
    if meta.ikon_bytes.is_empty() || id.is_empty() { return String::new(); }
    let aman: String = id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let ext = match meta.ikon_mime.as_str() {
        "image/webp" => "webp", "image/jpeg" => "jpg", _ => "png",
    };
    let dir = app.data.join("icons");
    if std::fs::create_dir_all(&dir).is_err() { return String::new(); }
    if std::fs::write(dir.join(format!("{}.{}", aman, ext)), &meta.ikon_bytes).is_err() {
        return String::new();
    }
    format!("/api/apps/icon?id={}", aman)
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
fn sidecar_port_aktif(app: &App) -> u16 { *app.sidecar_port.lock().unwrap() }
fn sidecar_running(app: &App) -> bool {
    {
        let mut g = app.sidecar.lock().unwrap();
        match g.as_mut() {
            Some(c) => match c.try_wait() {
                Ok(None) => return true,
                _ => { *g = None; }
            },
            None => {}
        }
    }
    // Sidecar lama (proses AsterOS sebelumnya) yang masih sehat dipakai
    // ulang; bila sudah mati, tandai tidak eksternal lagi supaya
    // ensure_sidecar menyalakan yang baru (watchdog).
    if *app.sidecar_eksternal.lock().unwrap() {
        if backend_health_ok(sidecar_port_aktif(app)) { return true; }
        *app.sidecar_eksternal.lock().unwrap() = false;
    }
    false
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
        "terminal": {"asli":true,"pty":true,"vmHidup":vm_hidup,"sidecarPort":sidecar_port_aktif(app),"sidecarPortDasar":app.sidecar_base_port,"container":CONTAINERS,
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
/* Tinydroid bundel AsterOS = 0.11.1 (Apache 2.0). Versi 0.11.4+
   berlisensi PolyForm Noncommercial (bundel produk lain perlu lisensi
   berbayar), jadi endpoint install TIDAK mengambil 0.11.5/paket lama:
   aset resmi zhinea/tinydroid v0.11.1 sesuai platform (Windows zip
   50,4 MB, Linux tar.xz 37,2 MB), checksum dari SHA256SUMS rilis resmi
   diverifikasi download manager, LICENSE.txt+NOTICE.txt rilis resmi
   dipastikan ada di folder terpasang. Di Android (HP) Tinydroid tidak
   bisa jalan native — status jujur, install ditolak tanpa unduh. */
const TD_VERSI: &str = "0.11.1";
const TD_LISENSI: &str = "Apache-2.0";
const TD_RILIS: &str = "https://github.com/zhinea/tinydroid/releases/download/v0.11.1";
const TD_ASSET_WINDOWS: (&str, u64, &str) = ("tinydroid-v0.11.1.zip", 50438555,
    "2a6ef778321d822c03f8b4d494c85fa14d9ff1b1b44298524c5bdd0c2a58ce23");
const TD_ASSET_WINDOWS_EXE: (&str, u64, &str) = ("tinydroid-v0.11.1.exe", 17202688,
    "31bb9e4f3cc13810a9045bbb51dba6b2e4513b113ed34e9321959ef703595682");
const TD_ASSET_LINUX: (&str, u64, &str) = ("tinydroid-v0.11.1-linux-x86_64.tar.xz", 37159720,
    "5992849816d796eb83c7177674d06cd50eda7677cad707b0b0c2a509f7609105");
/* Paket bundel AsterOS v0.1.2: tinydroid/tinydroid (ELF Linux) +
   tinydroid/tinydroid.exe (PE Windows) + image/ bersama +
   LICENSE.txt/NOTICE.txt + ASTEROS-BUNDEL.txt, dari aset resmi
   zhinea v0.11.1 tanpa diubah. Ini yang diunduh endpoint install. */
const TD_PAKET_BUNDEL: (&str, u64, &str) = ("asteros-tinydroid-v0.1.2.tar.gz",
    58188785, "0eb237ddf7e6e5222f4a1c31b915587db39040ecea744da6563b55ac5efe4280");
const TD_PAKET_BUNDEL_URL: &str =
    "https://github.com/Ruselmi/asteros/releases/download/v0.1.2/asteros-tinydroid-v0.1.2.tar.gz";
const TD_LICENSE: (&str, u64, &str) = ("LICENSE.txt", 11358,
    "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30");
const TD_NOTICE: (&str, u64, &str) = ("NOTICE.txt", 188851,
    "5953510250715434c7e41fce7d601ecc40a7c40472252ce4840a378ed13f88c9");

fn platform_host() -> String {
    if let Ok(p) = std::env::var("ASTER_PLATFORM") {
        let p = p.trim().to_lowercase();
        if !p.is_empty() {
            return match p.as_str() {
                "win32" | "win" => "windows".into(),
                "darwin" => "macos".into(),
                _ => p,
            };
        }
    }
    if cfg!(target_os = "android") { "android".into() }
    else if cfg!(windows) { "windows".into() }
    else if cfg!(target_os = "macos") { "macos".into() }
    else { "linux".into() }
}
fn tinydroid_didukung() -> bool { platform_host() != "android" }
/* Paket yang diunduh endpoint install: bundel AsterOS v0.1.2 (berisi
   biner Linux+Windows 0.11.1). None di platform tanpa biner bundel. */
fn td_aset_platform() -> Option<(String, String, u64, String)> {
    match platform_host().as_str() {
        "windows" | "linux" => Some((TD_PAKET_BUNDEL.0.into(),
            TD_PAKET_BUNDEL_URL.into(), TD_PAKET_BUNDEL.1, TD_PAKET_BUNDEL.2.into())),
        _ => None,
    }
}
fn td_aset_json(a: (&str, u64, &str)) -> Value {
    json!({"berkas": a.0, "ukuran": a.1, "sha256": a.2,
           "url": format!("{}/{}", TD_RILIS, a.0)})
}
fn td_paket_info() -> Value {
    let terpilih = td_aset_platform().map(|(berkas, url, ukuran, sha)| json!({
        "berkas": berkas, "url": url, "ukuran": ukuran, "sha256": sha,
        "platform": platform_host()}));
    json!({"id": "tinydroid", "versi": TD_VERSI, "lisensi": TD_LISENSI,
        "paketBundel": {"berkas": TD_PAKET_BUNDEL.0, "ukuran": TD_PAKET_BUNDEL.1,
            "sha256": TD_PAKET_BUNDEL.2, "url": TD_PAKET_BUNDEL_URL,
            "isi": "tinydroid/tinydroid (ELF) + tinydroid/tinydroid.exe (PE) + image/ + LICENSE.txt+NOTICE.txt + ASTEROS-BUNDEL.txt"},
        "sumber": "Paket bundel AsterOS v0.1.2 dari aset resmi zhinea/tinydroid v0.11.1 (SHA256SUMS upstream di dalam paket)",
        "asetTerpilih": terpilih,
        "aset": {"windows": td_aset_json(TD_ASSET_WINDOWS),
                 "windowsExe": td_aset_json(TD_ASSET_WINDOWS_EXE),
                 "linux": td_aset_json(TD_ASSET_LINUX)},
        "berkasLisensi": [td_aset_json(TD_LICENSE), td_aset_json(TD_NOTICE)]})
}
fn td_bases(app: &App) -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = vec![];
    let mut tambah = |bases: &mut Vec<PathBuf>, p: PathBuf| {
        if !p.as_os_str().is_empty() && !bases.contains(&p) { bases.push(p); }
    };
    // Payload installer all-in-one didahulukan: di sanalah
    // asteros-tinydroid-0.11.1.tar.gz berada (ASTER_PAYLOAD_DIR dari
    // host/launcher). Tanpa ini status bilang "biner tidak ditemukan"
    // padahal paketnya terbundel di laptop user.
    if let Ok(v) = std::env::var("ASTER_PAYLOAD_DIR") {
        if !v.trim().is_empty() {
            tambah(&mut bases, PathBuf::from(&v));
            if let Some(parent) = PathBuf::from(&v).parent() {
                tambah(&mut bases, parent.to_path_buf());
            }
        }
    }
    for k in ["ASTER_HOME", "ASTER_PACKAGES_DIR"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                tambah(&mut bases, PathBuf::from(&v).join("payload"));
                tambah(&mut bases, PathBuf::from(v));
            }
        }
    }
    tambah(&mut bases, app.data.clone());
    if let Some(parent) = app.data.parent() { tambah(&mut bases, parent.to_path_buf()); }
    tambah(&mut bases, app.root.clone());
    if let Some(parent) = app.root.parent() { tambah(&mut bases, parent.to_path_buf()); }
    let exe_dir = std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    if let Some(d) = &exe_dir {
        tambah(&mut bases, d.clone()); // samping EXE (portable)
        tambah(&mut bases, d.join("AsterOS-data"));
        if let Some(parent) = d.parent() { tambah(&mut bases, parent.to_path_buf()); }
    }
    if let Ok(cwd) = std::env::current_dir() { tambah(&mut bases, cwd); }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        tambah(&mut bases, PathBuf::from(&local).join("AsterOS"));
        tambah(&mut bases, PathBuf::from(local));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        tambah(&mut bases, PathBuf::from(appdata).join("AsterOS"));
    }
    if let Ok(home) = std::env::var("HOME") {
        tambah(&mut bases, PathBuf::from(&home).join(".local/share/AsterOS"));
        tambah(&mut bases, PathBuf::from(&home).join("AsterOS-data"));
        tambah(&mut bases, PathBuf::from(home));
    }
    bases
}
fn td_subpaths() -> Vec<PathBuf> {
    // Sadar platform: bundel berisi ELF+PE berdampingan; Windows harus
    // memilih tinydroid.exe dulu (urutan lama salah pilih ELF), Linux
    // memilih ELF dulu.
    let sisa_urut: Vec<&str> = if platform_host() == "windows" {
        vec!["tinydroid/tinydroid.exe", "tinydroid/tinydroid-v0.11.1.exe",
             "tinydroid/tinydroid-windows-x86_64/tinydroid.exe",
             "tinydroid/tinydroid",
             "tinydroid/tinydroid-linux-x86_64/tinydroid",
             "tinydroid-linux-x86_64/tinydroid"]
    } else {
        vec!["tinydroid/tinydroid",
             "tinydroid/tinydroid-linux-x86_64/tinydroid",
             "tinydroid-linux-x86_64/tinydroid",
             "tinydroid/tinydroid.exe", "tinydroid/tinydroid-v0.11.1.exe",
             "tinydroid/tinydroid-windows-x86_64/tinydroid.exe"]
    };
    let mut out = vec![];
    for awalan in ["", "packages/", "runtime/", "runtime/packages/",
                   "data/", "data/packages/", "AsterOS-data/",
                   "AsterOS-data/data/", "AsterOS-data/data/packages/"] {
        for sisa in &sisa_urut {
            out.push(PathBuf::from(format!("{}{}", awalan, sisa)));
        }
    }
    if platform_host() == "windows" {
        out.push(PathBuf::from("tinydroid.exe"));
        out.push(PathBuf::from("tinydroid-v0.11.1.exe"));
        out.push(PathBuf::from("tinydroid"));
    } else {
        out.push(PathBuf::from("tinydroid"));
        out.push(PathBuf::from("tinydroid.exe"));
    }
    out
}
fn td_nama_biner_urut() -> Vec<&'static str> {
    if platform_host() == "windows" {
        vec!["tinydroid.exe", "tinydroid-v0.11.1.exe",
             "tinydroid-windows-x86_64/tinydroid.exe", "tinydroid",
             "tinydroid-linux-x86_64/tinydroid"]
    } else {
        vec!["tinydroid", "tinydroid-linux-x86_64/tinydroid",
             "tinydroid.exe", "tinydroid-v0.11.1.exe",
             "tinydroid-windows-x86_64/tinydroid.exe"]
    }
}
fn find_tinydroid_raw(app: &App) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ASTER_TINYDROID") {
        let p = PathBuf::from(p.trim());
        if p.is_file() && std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(p);
        }
        for sisa in td_nama_biner_urut() {
            let c = p.join(sisa);
            if c.is_file() { return Some(c); }
        }
    }
    let subs = td_subpaths();
    for base in td_bases(app) {
        for sub in &subs {
            let c = base.join(sub);
            if c.is_file() && std::fs::metadata(&c).map(|m| m.len() > 0).unwrap_or(false) {
                return Some(c);
            }
        }
    }
    // Pindai satu tingkat: folder bernama *tinydroid* di lokasi paket /
    // samping EXE / root (mis. hasil ekstrak installer dengan nama lain).
    let mut dirs = vec![app.data.join("packages"), app.data.clone(),
                        app.root.join("packages"), app.root.clone()];
    if let Some(d) = std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        dirs.push(d.join("AsterOS-data/data/packages"));
        dirs.push(d);
    }
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten().take(200) {
            let nama = e.file_name().to_string_lossy().to_lowercase();
            if !nama.contains("tinydroid") || !e.path().is_dir() { continue; }
            for sisa in td_nama_biner_urut() {
                let c = e.path().join(sisa);
                if c.is_file() && std::fs::metadata(&c).map(|m| m.len() > 0).unwrap_or(false) {
                    return Some(c);
                }
            }
            if let Ok(sub) = std::fs::read_dir(e.path()) {
                for e2 in sub.flatten().take(100) {
                    if e2.path().is_dir() {
                        for sisa in td_nama_biner_urut() {
                            let c = e2.path().join(sisa);
                            if c.is_file() && std::fs::metadata(&c).map(|m| m.len() > 0).unwrap_or(false) {
                                return Some(c);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}
fn td_tarball_candidates(app: &App) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    let mut dirs: Vec<PathBuf> = vec![];
    for base in td_bases(app) {
        for sub in ["", "payload", "payload/payload", "../payload",
                    "packages", "data/packages", "updates", "data/updates",
                    "Unduhan", "data/Unduhan", "installer/dist",
                    "runtime/packages", "AsterOS-data/data/packages"] {
            let d = if sub.is_empty() { base.clone() } else { base.join(sub) };
            if !dirs.contains(&d) { dirs.push(d); }
        }
    }
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten().take(300) {
            let nama = e.file_name().to_string_lossy().to_lowercase();
            // Hanya paket 0.11.1 (Apache) atau paket manual tanpa versi
            // jelas; bundel lama 0.11.4/0.11.5 (PolyForm) sengaja tidak
            // dipasang otomatis. PERHATIAN bug v0.1.3: payload all-in-one
            // bernama asteros-tinydroid-0.11.1.tar.gz — aturan lama
            // (asteros-tinydroid tanpa "v0.1.2" = lama) menyaringnya,
            // jadi biner "tidak ditemukan" padahal terbundel.
            let versi_lama = nama.contains("0.11.4") || nama.contains("0.11.5")
                || (nama.starts_with("asteros-tinydroid")
                    && !nama.contains("v0.1.2")
                    && !nama.contains("0.11.1"));
            if nama.contains("tinydroid") && !versi_lama
                && (nama.ends_with(".tar.gz") || nama.ends_with(".tgz")
                    || nama.ends_with(".tar.xz") || nama.ends_with(".zip"))
                && e.path().is_file() && !out.contains(&e.path()) {
                out.push(e.path());
            }
        }
    }
    // Paket resmi persis dulu, lalu yang terbaru diubah.
    out.sort_by_key(|p| {
        let resmi = p.file_name()
            .map(|n| { let n = n.to_string_lossy();
                n.contains("asteros-tinydroid-v0.1.2")
                    || n.contains("asteros-tinydroid-0.11.1")
                    || n.contains("tinydroid-v0.11.1") })
            .unwrap_or(false);
        let mtime = std::fs::metadata(p).and_then(|m| m.modified())
            .ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()).unwrap_or(0);
        (!resmi, std::cmp::Reverse(mtime))
    });
    out
}
/* Ekstrak paket Tinydroid (zip Windows / tar.xz Linux / tar.gz manual)
   dengan aman: daftar isi divalidasi dulu (tanpa path absolut/..;
   symlink hanya bila target relatif dan tetap di dalam folder tujuan —
   paket Linux punya symlink internal image Android), ekstrak ke folder
   temp segar (symlink lama di tujuan tidak diikuti), lalu pindah ke
   data/packages/tinydroid + pastikan LICENSE.txt/NOTICE.txt resmi
   0.11.1 (Apache 2.0) ada di sana. */
fn td_nama_aman(nama: &str) -> bool {
    let n = nama.replace('\\', "/");
    !n.starts_with('/') && !n.contains(':')
        && !n.split('/').any(|c| c == "..")
}
fn td_symlink_aman(induk: &str, target: &str) -> bool {
    if target.starts_with('/') || target.contains(':') { return false; }
    let mut bagian: Vec<&str> = vec![];
    let gabung = format!("{}/{}", induk, target.replace('\\', "/"));
    for c in gabung.split('/') {
        match c {
            "" | "." => {}
            ".." => { if bagian.pop().is_none() { return false; } }
            _ => bagian.push(c),
        }
    }
    true
}
fn td_ekstrak_zip(paket: &Path, temp: &Path) -> Result<(), String> {
    let buf = std::fs::read(paket)
        .map_err(|e| format!("gagal membaca {}: {}", paket.display(), e))?;
    let u16le = |o: usize| buf.get(o..o + 2)
        .map(|x| u16::from_le_bytes([x[0], x[1]]) as usize);
    let u32le = |o: usize| buf.get(o..o + 4)
        .map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) as usize);
    let mut eocd = None;
    if buf.len() >= 22 {
        for i in (buf.len().saturating_sub(65558)..=buf.len() - 22).rev() {
            if u32le(i) == Some(0x06054b50) { eocd = Some(i); break; }
        }
    }
    let eocd = eocd.ok_or("zip tidak valid (EOCD tidak ditemukan)")?;
    let jumlah = u16le(eocd + 10).unwrap_or(0);
    let mut off = u32le(eocd + 16).unwrap_or(0);
    if jumlah > 20000 { return Err(format!("isi zip tidak wajar ({} entri)", jumlah)); }
    for _ in 0..jumlah {
        if u32le(off) != Some(0x02014b50) { return Err("central directory zip rusak".into()); }
        let metode = u16le(off + 10).unwrap_or(0);
        let kompres = u32le(off + 20).unwrap_or(0);
        let ukuran = u32le(off + 24).unwrap_or(0);
        let (nl, el, cl) = (u16le(off + 28).unwrap_or(0),
                            u16le(off + 30).unwrap_or(0),
                            u16le(off + 32).unwrap_or(0));
        let mode = u32le(off + 38).unwrap_or(0) >> 16;
        let lokal = u32le(off + 42).unwrap_or(0);
        let nama = buf.get(off + 46..off + 46 + nl)
            .map(|x| String::from_utf8_lossy(x).replace('\\', "/"))
            .unwrap_or_default();
        off += 46 + nl + el + cl;
        if nama.is_empty() { continue; }
        if !td_nama_aman(&nama) {
            return Err(format!("entri zip tidak aman ditolak: {}", nama));
        }
        let tujuan = temp.join(&nama);
        if nama.ends_with('/') {
            std::fs::create_dir_all(&tujuan)
                .map_err(|e| format!("gagal membuat folder {}: {}", nama, e))?;
            continue;
        }
        if ukuran > 512 * 1024 * 1024 {
            return Err(format!("entri zip terlalu besar: {}", nama));
        }
        if u32le(lokal) != Some(0x04034b50) { return Err("local header zip rusak".into()); }
        let mulai = lokal + 30 + u16le(lokal + 26).unwrap_or(0)
            + u16le(lokal + 28).unwrap_or(0);
        let mentah = buf.get(mulai..mulai + kompres)
            .ok_or("data entri zip terpotong")?;
        let isi = match metode {
            0 => mentah.to_vec(),
            8 => apkmeta::inflate(mentah, 512 * 1024 * 1024)
                .ok_or_else(|| format!("inflate entri zip gagal: {}", nama))?,
            _ => return Err(format!("metode kompresi zip {} tidak didukung ({})", metode, nama)),
        };
        if let Some(induk) = tujuan.parent() {
            std::fs::create_dir_all(induk)
                .map_err(|e| format!("gagal membuat folder: {}", e))?;
        }
        let symlink = mode & 0o170000 == 0o120000;
        if symlink {
            let target = String::from_utf8_lossy(&isi).into_owned();
            let induk_rel = nama.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
            if !td_symlink_aman(induk_rel, &target) {
                return Err(format!("symlink zip keluar folder tujuan ditolak: {} -> {}", nama, target));
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &tujuan)
                .map_err(|e| format!("gagal membuat symlink {}: {}", nama, e))?;
            #[cfg(not(unix))]
            std::fs::write(&tujuan, &isi)
                .map_err(|e| format!("gagal menulis {}: {}", nama, e))?;
        } else {
            std::fs::write(&tujuan, &isi)
                .map_err(|e| format!("gagal menulis {}: {}", nama, e))?;
            #[cfg(unix)]
            if mode & 0o777 != 0 {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tujuan,
                    std::fs::Permissions::from_mode((mode & 0o777) as u32));
            }
        }
    }
    Ok(())
}
fn td_ekstrak_tar(paket: &Path, temp: &Path) -> Result<(), String> {
    // tar sistem: GNU tar (Linux, .tar.xz/.tar.gz) / bsdtar (Windows).
    let daftar = Command::new("tar").arg("-tf").arg(paket)
        .output().map_err(|e| format!("tar tidak bisa jalan: {}", e))?;
    if !daftar.status.success() {
        return Err(format!("tar -tf gagal: {}",
            String::from_utf8_lossy(&daftar.stderr).trim().chars().take(200).collect::<String>()));
    }
    let nama_entri: Vec<String> = String::from_utf8_lossy(&daftar.stdout)
        .lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    if nama_entri.is_empty() || nama_entri.len() > 20000 {
        return Err(format!("isi paket tidak wajar ({} entri)", nama_entri.len()));
    }
    for nama in &nama_entri {
        if !td_nama_aman(nama) {
            return Err(format!("entri paket tidak aman ditolak: {}", nama));
        }
    }
    if let Ok(verbose) = Command::new("tar").arg("-tvf").arg(paket).output() {
        if verbose.status.success() {
            let teks = String::from_utf8_lossy(&verbose.stdout).into_owned();
            for (i, line) in teks.lines().enumerate() {
                let tipe = line.chars().next().unwrap_or('-');
                if tipe == 'h' { return Err("paket berisi hardlink, ditolak".into()); }
                if tipe == 'l' {
                    let target = line.split(" -> ").nth(1).unwrap_or("").trim();
                    let induk = nama_entri.get(i)
                        .and_then(|n| n.rsplit_once('/').map(|(a, _)| a.to_string()))
                        .unwrap_or_default();
                    if !td_symlink_aman(&induk, target) {
                        return Err(format!("symlink paket keluar folder tujuan ditolak: {} -> {}",
                            nama_entri.get(i).cloned().unwrap_or_default(), target));
                    }
                }
            }
        }
    }
    let hasil = Command::new("tar").arg("-xf").arg(paket)
        .arg("-C").arg(temp).output()
        .map_err(|e| format!("tar tidak bisa jalan: {}", e))?;
    if !hasil.status.success() {
        // Ekstrak parsial (mis. disk penuh) TIDAK boleh dianggap selesai.
        // Satu-satunya pengecualian: di Windows pembuatan symlink bisa
        // gagal tanpa hak istimewa padahal biner+image+lisensi utuh
        // (image/links.txt disertakan bundel untuk itu).
        let stderr = String::from_utf8_lossy(&hasil.stderr).into_owned();
        let hanya_symlink = platform_host() == "windows"
            && stderr.lines().filter(|l| !l.trim().is_empty())
                .all(|l| l.to_lowercase().contains("symlink")
                    || l.to_lowercase().contains("link"));
        let biner_utuh = td_cari_biner_di(temp)
            .map(|b| std::fs::metadata(&b).map(|m| m.len() > 1024 * 1024)
                .unwrap_or(false))
            .unwrap_or(false);
        if !(hanya_symlink && biner_utuh) {
            return Err(format!("tar ekstrak gagal (parsial tidak diterima): {}",
                stderr.trim().chars().take(300).collect::<String>()));
        }
        eprintln!("AsterOS: tar ekstrak Tinydroid selesai dengan peringatan symlink: {}",
            stderr.trim().chars().take(300).collect::<String>());
    }
    Ok(())
}
/* Cari biner Tinydroid di hasil ekstrak (kedalaman <=3). */
fn td_cari_biner_di(dir: &Path) -> Option<PathBuf> {
    fn rekursi(dir: &Path, kedalaman: u32, hasil: &mut Vec<PathBuf>) {
        if kedalaman > 3 || hasil.len() > 50 { return; }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let nama = e.file_name().to_string_lossy().to_lowercase();
            if e.path().is_file()
                && (nama == "tinydroid" || nama == "tinydroid.exe"
                    || (nama.starts_with("tinydroid-v") && nama.ends_with(".exe"))) {
                hasil.push(e.path());
            } else if e.path().is_dir() {
                rekursi(&e.path(), kedalaman + 1, hasil);
            }
        }
    }
    let mut hasil = vec![];
    rekursi(dir, 0, &mut hasil);
    let windows = platform_host() == "windows";
    hasil.sort_by_key(|p| {
        let n = p.file_name().map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        // Bundel berisi ELF+PE: pilih format platform ini dulu.
        let salah_platform = if windows { !n.ends_with(".exe") }
            else { n.ends_with(".exe") };
        (salah_platform, !n.contains("0.11.1"), p.components().count())
    });
    hasil.into_iter().next()
}
/* LICENSE.txt + NOTICE.txt rilis resmi 0.11.1 harus ada di folder
   terpasang (Apache 2.0). Paket resmi sudah membawanya; bila hilang /
   isinya bukan yang resmi (mis. LICENSE PolyForm lama), unduh berkas
   resminya dan verifikasi sha256 dari SHA256SUMS. */
fn td_pastikan_lisensi(dir: &Path) -> Result<(), String> {
    for (berkas, _ukuran, sha) in [TD_LICENSE, TD_NOTICE] {
        let tujuan = dir.join(berkas);
        if sha256_file(&tujuan).map(|h| h.eq_ignore_ascii_case(sha)).unwrap_or(false) {
            continue;
        }
        let url = format!("{}/{}", TD_RILIS, berkas);
        let r = curl_fetch(&url, "GET", None, 1024 * 1024, true, 30)
            .map_err(|e| format!("unduh {} resmi gagal: {}", berkas, e.1))?;
        if r.code != 200 {
            return Err(format!("unduh {} resmi gagal: HTTP {}", berkas, r.code));
        }
        std::fs::write(&tujuan, &r.body)
            .map_err(|e| format!("gagal menulis {}: {}", berkas, e))?;
        if !sha256_file(&tujuan).map(|h| h.eq_ignore_ascii_case(sha)).unwrap_or(false) {
            let _ = std::fs::remove_file(&tujuan);
            return Err(format!("sha256 {} resmi tidak cocok, berkas dibuang", berkas));
        }
    }
    Ok(())
}
fn ekstrak_tinydroid_paket(app: &App, paket: &Path) -> Result<PathBuf, String> {
    let packages = app.data.join("packages");
    std::fs::create_dir_all(&packages)
        .map_err(|e| format!("gagal membuat {}: {}", packages.display(), e))?;
    let temp = packages.join(format!(".tinydroid-extract-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp)
        .map_err(|e| format!("gagal membuat folder ekstrak: {}", e))?;
    let nama_paket = paket.file_name().map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let hasil_ekstrak = if nama_paket.ends_with(".zip") {
        td_ekstrak_zip(paket, &temp)
    } else if nama_paket.ends_with(".exe") {
        // Aset exe tunggal (update folder lama): salin sebagai biner,
        // lisensi dilengkapi td_pastikan_lisensi.
        std::fs::copy(paket, temp.join("tinydroid-v0.11.1.exe"))
            .map(|_| ()).map_err(|e| format!("gagal menyalin exe: {}", e))
    } else {
        td_ekstrak_tar(paket, &temp)
    };
    if let Err(e) = hasil_ekstrak {
        let _ = std::fs::remove_dir_all(&temp);
        return Err(e);
    }
    let bin_temp = match td_cari_biner_di(&temp) {
        Some(b) => b,
        None => {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(format!("biner tinydroid tidak ada di hasil ekstrak {}",
                paket.display()));
        }
    };
    let sumber = bin_temp.parent().map(|p| p.to_path_buf())
        .unwrap_or_else(|| temp.clone());
    let nama_biner = bin_temp.file_name().map(|n| n.to_os_string())
        .unwrap_or_default();
    let tujuan = packages.join("tinydroid");
    if tujuan.exists() {
        let _ = std::fs::remove_dir_all(&tujuan);
        let _ = std::fs::remove_file(&tujuan);
    }
    let pindah = if sumber == temp {
        std::fs::create_dir_all(&tujuan).and_then(|_| {
            for e in std::fs::read_dir(&temp)?.flatten() {
                std::fs::rename(e.path(), tujuan.join(e.file_name()))?;
            }
            Ok(())
        })
    } else {
        std::fs::rename(&sumber, &tujuan)
    };
    // LICENSE/NOTICE/ASTEROS-BUNDEL bisa di akar paket, bukan di folder
    // biner (sumber): salin dari sisa temp sebelum temp dibuang, supaya
    // tidak perlu unduh lisensi (payload lokal harus bisa offline).
    if pindah.is_ok() {
        for nama in ["LICENSE.txt", "NOTICE.txt", "ASTEROS-BUNDEL.txt",
                     "LICENSE-TINYDROID.txt", "NOTICE-TINYDROID.txt"] {
            let asal = temp.join(nama);
            let nama_tujuan = nama.replace("-TINYDROID", "");
            if asal.is_file() && !tujuan.join(&nama_tujuan).exists() {
                let _ = std::fs::copy(&asal, tujuan.join(&nama_tujuan));
            }
        }
        // Lisensi juga bisa berdampingan dengan paket di payload
        // (payload/licenses/LICENSE-TINYDROID.txt).
        if let Some(induk) = paket.parent() {
            for (asal_nama, tujuan_nama) in [
                ("licenses/LICENSE-TINYDROID.txt", "LICENSE.txt"),
                ("licenses/NOTICE-TINYDROID.txt", "NOTICE.txt"),
                ("LICENSE-TINYDROID.txt", "LICENSE.txt"),
                ("NOTICE-TINYDROID.txt", "NOTICE.txt"),
            ] {
                let asal = induk.join(asal_nama);
                if asal.is_file() && !tujuan.join(tujuan_nama).exists() {
                    let _ = std::fs::copy(&asal, tujuan.join(tujuan_nama));
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&temp);
    pindah.map_err(|e| format!("gagal memindah hasil ekstrak ke {}: {}",
        tujuan.display(), e))?;
    let bin = tujuan.join(&nama_biner);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755));
    }
    td_pastikan_lisensi(&tujuan)?;
    // Penanda bundel: versi/lisensi/checksum aset yang terpasang.
    let aset = td_aset_platform();
    write_json_file(&tujuan.join(".asteros-tinydroid.json"), &json!({
        "versi": TD_VERSI, "lisensi": TD_LISENSI,
        "aset": aset.as_ref().map(|a| a.0.clone()),
        "sha256Aset": aset.as_ref().map(|a| a.3.clone()),
        "paketSumber": paket.to_string_lossy(),
        "terpasangPada": iso_now()}));
    Ok(bin)
}
fn find_tinydroid(app: &App) -> Option<PathBuf> {
    if let Some(b) = find_tinydroid_raw(app) { return Some(b); }
    if !tinydroid_didukung() { return None; }
    // Paket tarball sudah ada (unduhan installer / data/packages / dist)
    // tapi belum terekstrak: pasang otomatis sekali, bukan menyuruh user
    // ekstrak manual. Kegagalan dicatat di penanda agar status berikutnya
    // tidak mengulang ekstrak yang sama terus-menerus.
    // Coba semua kandidat (payload lokal dulu — urutan td_bases):
    // satu paket rusak tidak boleh menutupi paket payload yang sehat.
    let tarballs = td_tarball_candidates(app);
    if tarballs.is_empty() { return None; }
    let penanda = app.data.join("packages/.tinydroid-extract-gagal");
    let penanda_isi = std::fs::read_to_string(&penanda).unwrap_or_default();
    let _g = app.td_extract_lock.lock().unwrap();
    if let Some(b) = find_tinydroid_raw(app) { return Some(b); }
    for tarball in &tarballs {
        let sidik = format!("{}|{}|{}", tarball.display(),
            std::fs::metadata(tarball).map(|m| m.len()).unwrap_or(0),
            std::fs::metadata(tarball).and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()).unwrap_or(0));
        if penanda_isi.lines().any(|l| l.trim() == sidik) { continue; }
        match ekstrak_tinydroid_paket(app, tarball) {
            Ok(bin) => {
                let _ = std::fs::remove_file(&penanda);
                return Some(bin);
            }
            Err(e) => {
                eprintln!("AsterOS: ekstrak otomatis Tinydroid dari {} gagal: {}",
                    tarball.display(), e);
                let _ = std::fs::create_dir_all(app.data.join("packages"));
                let mut isi = penanda_isi.clone();
                if !isi.is_empty() && !isi.ends_with('\n') { isi.push('\n'); }
                isi.push_str(&sidik);
                let _ = std::fs::write(&penanda, isi);
            }
        }
    }
    None
}
fn td_format_biner(bin: &Path) -> &'static str {
    let mut kepala = [0u8; 4];
    if let Ok(mut f) = std::fs::File::open(bin) {
        use std::io::Read as _;
        if f.read_exact(&mut kepala).is_ok() {
            if &kepala == b"\x7fELF" { return "elf"; }
            if &kepala[..2] == b"MZ" { return "pe"; }
            if kepala == [0xcf, 0xfa, 0xed, 0xfe] || kepala == [0xfe, 0xed, 0xfa, 0xcf] {
                return "mach-o";
            }
        }
    }
    "tidak dikenal"
}
fn td_bisa_jalan(bin: Option<&Path>) -> (bool, Option<String>) {
    let platform = platform_host();
    if platform == "android" {
        return (false, Some(
            "Tinydroid tidak bisa berjalan native di HP Android; APK di HP dipasang lewat installer Android, bukan Tinydroid.".into()));
    }
    let Some(bin) = bin else { return (false, None) };
    let format = td_format_biner(bin);
    match (platform.as_str(), format) {
        ("linux", "elf") | ("windows", "pe") | ("macos", "mach-o") => (true, None),
        ("windows", "elf") => (false, Some(
            "Biner Tinydroid terdeteksi adalah biner Linux (ELF), tidak bisa dijalankan native di Windows; pasang aset Windows resmi 0.11.1 lewat POST /api/android/tinydroid/install.".into())),
        ("linux", "pe") => (false, Some(
            "Biner Tinydroid terdeteksi adalah executable Windows (PE), tidak bisa dijalankan native di Linux.".into())),
        _ => (false, Some(format!(
            "Format biner Tinydroid ({}) tidak cocok dengan platform {}.", format, platform))),
    }
}
fn td_job_terakhir(app: &App) -> Value {
    let mut jobs = app.jobs.lock().unwrap();
    match jobs.iter_mut().rev().find(|j| j.spec.jenis == "tinydroid") {
        Some(j) => job_json(j),
        None => Value::Null,
    }
}
fn tinydroid_version(bin: &Path) -> String {
    // ASTEROS-BUNDEL.txt di folder biner (nama berkas bundel tanpa versi:
    // tinydroid / tinydroid.exe; versi dibaca dari berkas ini).
    let mut dir_bundel = bin.parent().map(|p| p.to_path_buf());
    for _ in 0..2 {
        let Some(d) = dir_bundel.clone() else { break };
        if let Ok(teks) = std::fs::read_to_string(d.join("ASTEROS-BUNDEL.txt")) {
            for line in teks.lines() {
                if line.to_lowercase().starts_with("versi tinydroid") {
                    if let Some(v) = line.split(':').nth(1) {
                        let v: String = v.trim().chars()
                            .take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                        if !v.is_empty() {
                            return v.trim_end_matches('.').to_string();
                        }
                    }
                }
            }
        }
        dir_bundel = d.parent().map(|p| p.to_path_buf());
    }
    // Penanda bundel AsterOS di folder biner (ditulis saat install).
    if let Some(dir) = bin.parent() {
        let penanda = read_json_file(&dir.join(".asteros-tinydroid.json"), json!({}));
        if let Some(v) = penanda["versi"].as_str() {
            if !v.is_empty() { return v.to_string(); }
        }
    }
    let nama = bin.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(i) = nama.find("tinydroid-v") {
        let v: String = nama[i + 11..].chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        if !v.is_empty() { return v.trim_end_matches('.').to_string(); }
    }
    let mut dir = bin.parent().map(|p| p.to_path_buf());
    for _ in 0..3 {
        let Some(d) = dir.clone() else { break };
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(i) = n.find("tinydroid-v") {
                    let v: String = n[i + 11..].chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                    if !v.is_empty() { return v.trim_end_matches('.').to_string(); }
                }
            }
        }
        dir = d.parent().map(|p| p.to_path_buf());
    }
    String::new()
}
/* Biner terdeteksi lebih baru dari bundel 0.11.1 (0.11.4+ PolyForm
   Noncommercial): AsterOS menggantinya dengan bundel Apache 0.11.1
   lewat endpoint install, bukan membundel yang PolyForm. */
fn td_versi_lebih_baru_dari_bundel(versi: &str) -> bool {
    let bagian = |v: &str| v.split('.')
        .map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (bagian(versi), bagian(TD_VERSI));
    if a.is_empty() || versi.is_empty() { return false; }
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y { return x > y; }
    }
    false
}
fn tinydroid_status(app: &App) -> Value {
    let bin = find_tinydroid(app);
    let platform = platform_host();
    let didukung = platform != "android";
    let (bisa_jalan, alasan_tidak_bisa) = td_bisa_jalan(bin.as_deref());
    let tarball = if bin.is_none() {
        td_tarball_candidates(app).first()
            .map(|p| p.to_string_lossy().into_owned())
    } else { None };
    let (berjalan, pid, last, log) = {
        let mut td = app.td.lock().unwrap();
        let berjalan = match td.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        };
        if !berjalan { td.child = None; }
        let pid = if berjalan { td.child.as_ref().map(|c| c.id()) } else { None };
        let log: Vec<String> = td.log.lock().unwrap().iter().rev().take(12)
            .cloned().collect::<Vec<_>>().into_iter().rev().collect();
        (berjalan, pid, td.last.clone(), log)
    };
    let port = tinydroid_port(app);
    let job_install = td_job_terakhir(app);
    let sedang_install = job_install["status"].as_str() == Some("mengunduh");
    let versi_terdeteksi = bin.as_ref().map(|b| tinydroid_version(b)).unwrap_or_default();
    let perlu_ganti_bundel = bin.is_some()
        && td_versi_lebih_baru_dari_bundel(&versi_terdeteksi);
    let ada_aset = td_aset_platform().is_some();
    let bisa_install = didukung && ada_aset && (bin.is_none() || perlu_ganti_bundel);
    let catatan = if !didukung {
        "Tinydroid tidak bisa berjalan native di HP Android, jadi paketnya tidak diunduh di sini. APK dipasang lewat installer Android HP; Tinydroid dipakai di AsterOS desktop (Linux/Windows)."
            .to_string()
    } else if sedang_install {
        "Paket Tinydroid 0.11.1 sedang diunduh; progress asli ada di jobInstall (dan GET /api/downloads).".into()
    } else if perlu_ganti_bundel {
        format!("Tinydroid {} terdeteksi, tetapi bundel AsterOS adalah 0.11.1 (Apache 2.0) karena 0.11.4+ berlisensi PolyForm Noncommercial (tidak ada 0.11.2/0.11.3). Tombol Pasang Tinydroid (POST /api/android/tinydroid/install) mengunduh paket bundel v0.1.2 dan memasangnya di data/packages/tinydroid.", versi_terdeteksi)
    } else if bin.is_none() && !ada_aset {
        format!("Belum ada aset resmi Tinydroid 0.11.1 untuk platform {}; biner manual bisa ditunjuk lewat ASTER_TINYDROID.", platform)
    } else if bin.is_none() {
        "Biner Tinydroid belum terpasang. Tombol Pasang Tinydroid (POST /api/android/tinydroid/install) mengunduh paket bundel AsterOS v0.1.2 (Tinydroid 0.11.1 Apache 2.0, biner Linux+Windows), memverifikasi sha256, mengekstrak ke data/packages/tinydroid beserta LICENSE.txt+NOTICE.txt, lalu terdeteksi otomatis.".into()
    } else if !bisa_jalan {
        alasan_tidak_bisa.clone().unwrap_or_default()
    } else if berjalan {
        "Tinydroid berjalan; layar Android di urlLayar, adb di 127.0.0.1:5555.".into()
    } else if last["ok"] == json!(false) {
        "Tinydroid terdeteksi tapi start terakhir ditolak/gagal — lihat alasan asli di percobaanTerakhir.".into()
    } else {
        "Tinydroid terdeteksi, belum dijalankan. Tombol Pasang & jalankan memanggilnya sungguhan.".into()
    };
    json!({"terintegrasi": true, "terdeteksi": bin.is_some(), "api": 30,
        "platform": platform, "didukungPlatform": didukung,
        "bisaInstall": bisa_install,
        "perluInstall": bisa_install,
        "perluGantiBundel": perlu_ganti_bundel,
        "versiBundel": TD_VERSI, "lisensiBundel": TD_LISENSI,
        "lisensi": if perlu_ganti_bundel { "PolyForm-Noncommercial (terdeteksi); bundel AsterOS Apache-2.0" } else { TD_LISENSI },
        "bisaDijalankan": bisa_jalan,
        "alasanTidakBisa": alasan_tidak_bisa,
        "formatBiner": bin.as_ref().map(|b| td_format_biner(b)),
        "paket": td_paket_info(),
        "jobInstall": job_install,
        "endpointInstall": "/api/android/tinydroid/install",
        "payloadDir": std::env::var("ASTER_PAYLOAD_DIR").ok(),
        "tarballDitemukan": tarball,
        "versi": versi_terdeteksi,
        "biner": bin.as_ref().map(|b| b.to_string_lossy().into_owned()),
        "berjalan": berjalan, "pid": pid, "port": port,
        "urlLayar": if berjalan { json!(format!("http://127.0.0.1:{}/", port)) } else { Value::Null },
        "percobaanTerakhir": last, "log": log, "catatan": catatan,
        "pengaturan": os_settings(app)["android"],
        "diterapkanSaatStart": ["--serve (servePort)","--adb (adbPort)","--sim","--locale","--share","--net"],
        "hanyaSaran": {"resolusi": os_settings(app)["android"]["resolusi"],
            "dpi": os_settings(app)["android"]["dpi"],
            "ramSaranMiB": os_settings(app)["android"]["ramSaranMiB"],
            "catatan": "flag resolusi/DPI/RAM Tinydroid tidak terdokumentasi yang kami ketahui — tersimpan sebagai saran, TIDAK diklaim diterapkan"}})
}
/* Kontrak POST /api/android/tinydroid/install:
   - Android (HP): 409 {ok:false, error, ...status} — tidak mengunduh.
   - Sudah terdeteksi 0.11.1: 200 {ok:true, sudahTerpasang:true, job:null, tinydroid:status}
   - Terdeteksi >0.11.1 (PolyForm): tetap 202, bundel Apache 0.11.1 dipasang menggantikan
   - Job unduhan sedang jalan: 202 {ok:true, job, tinydroid:status}
   - Job baru dibuat: 202 {ok:true, job, tinydroid:status}; progress job
     sama seperti download manager (GET /api/downloads, status.jobInstall):
     {id,nama,jenis:"tinydroid",status:"mengunduh|selesai|gagal|dibatalkan",
      terunduh,total,persen,kecepatanBps,etaDetik,error,berkas,sha256}.
     Selesai = sha256 cocok + terekstrak ke data/packages/tinydroid +
     terdeteksi (status.terdeteksi=true). Gagal = job.error alasan asli,
     .part dipertahankan untuk resume (POST /api/downloads/resume). */
fn install_tinydroid(app: &Arc<App>) -> (u16, Value) {
    if !tinydroid_didukung() {
        let status = tinydroid_status(app);
        return (409, merge(json!({"ok": false,
            "error": "Tinydroid tidak bisa berjalan native di HP Android; paket tidak diunduh di sini.",
            "job": Value::Null}), status));
    }
    let Some((berkas_aset, url_aset, ukuran_aset, sha_aset)) = td_aset_platform()
    else {
        let status = tinydroid_status(app);
        return (409, merge(json!({"ok": false,
            "error": format!("belum ada aset resmi Tinydroid {} untuk platform {}",
                TD_VERSI, platform_host()),
            "job": Value::Null}), status));
    };
    if let Some(bin) = find_tinydroid(app) {
        let versi = tinydroid_version(&bin);
        if !td_versi_lebih_baru_dari_bundel(&versi) {
            return (200, json!({"ok": true, "sudahTerpasang": true,
                "versi": if versi.is_empty() { TD_VERSI.to_string() } else { versi },
                "lisensi": TD_LISENSI,
                "biner": bin.to_string_lossy(), "job": Value::Null,
                "tinydroid": tinydroid_status(app)}));
        }
        // Biner >0.11.1 (PolyForm) terdeteksi: lanjut unduh bundel
        // Apache 0.11.1 ke data/packages (diprioritaskan pencarian).
    }
    // Job yang sedang jalan: kembalikan job yang sama (idempoten).
    {
        let mut jobs = app.jobs.lock().unwrap();
        if let Some(j) = jobs.iter_mut().rev()
            .find(|j| j.spec.jenis == "tinydroid" && j.status == "mengunduh") {
            let job = job_json(j);
            drop(jobs);
            return (202, json!({"ok": true, "job": job,
                "tinydroid": tinydroid_status(app)}));
        }
    }
    // Paket bundel lokal sudah ada (unduhan installer / installer/dist /
    // data/packages): ekstrak langsung, tidak unduh ulang. Ini juga
    // jalur mengganti biner lama >0.11.1 yang terdeteksi di tempat lain.
    let _ = std::fs::remove_file(app.data.join("packages/.tinydroid-extract-gagal"));
    if let Some(bin) = find_tinydroid(app) {
        if !td_versi_lebih_baru_dari_bundel(&tinydroid_version(&bin)) {
            return (200, json!({"ok": true, "sudahTerpasang": true,
                "dariPaketLokal": true, "versi": TD_VERSI, "lisensi": TD_LISENSI,
                "biner": bin.to_string_lossy(),
                "job": Value::Null, "tinydroid": tinydroid_status(app)}));
        }
    }
    for tarball in td_tarball_candidates(app) {
        let _g = app.td_extract_lock.lock().unwrap();
        match ekstrak_tinydroid_paket(app, &tarball) {
            Ok(bin) => {
                return (200, json!({"ok": true, "sudahTerpasang": true,
                    "dariPaketLokal": true, "paketLokal": tarball.to_string_lossy(),
                    "versi": TD_VERSI, "lisensi": TD_LISENSI,
                    "biner": bin.to_string_lossy(),
                    "job": Value::Null, "tinydroid": tinydroid_status(app)}));
            }
            Err(e) => {
                eprintln!("AsterOS: ekstrak paket Tinydroid lokal {} gagal: {}",
                    tarball.display(), e);
            }
        }
    }
    // Manifest/checksum: coba aset rilis v0.11.1 dari GitHub API zhinea
    // (digest sha256 resmi); gagal/rate-limit -> checksum SHA256SUMS
    // tertanam di atas. Env override mirror lokal/pengujian:
    // ASTER_TINYDROID_URL/_SHA256/_UKURAN.
    let (mut url, mut total, mut sha) = (url_aset, ukuran_aset, sha_aset);
    let mut sumber_manifest = "checksum paket bundel v0.1.2 (tertanam)";
    if std::env::var("ASTER_TINYDROID_URL").is_err() {
        if let Ok(r) = curl_fetch(
            "https://api.github.com/repos/Ruselmi/asteros/releases/tags/v0.1.2",
            "GET", None, 4 * 1024 * 1024, true, 8) {
            if r.code == 200 {
                if let Ok(d) = serde_json::from_slice::<Value>(&r.body) {
                    if let Some(aset) = d["assets"].as_array().and_then(|a| a.iter()
                        .find(|x| x["name"].as_str() == Some(berkas_aset.as_str()))) {
                        if let Some(u) = aset["browser_download_url"].as_str() {
                            url = u.to_string();
                        }
                        if let Some(n) = aset["size"].as_u64() { if n > 0 { total = n; } }
                        if let Some(digest) = aset["digest"].as_str() {
                            if let Some(h) = digest.strip_prefix("sha256:") {
                                if sha256_valid(h) { sha = h.to_lowercase(); }
                            }
                        }
                        sumber_manifest = "GitHub API Ruselmi/asteros v0.1.2 (digest aset bundel)";
                    }
                }
            }
        }
    }
    if let Ok(u) = std::env::var("ASTER_TINYDROID_URL") {
        if u.starts_with("http://") || u.starts_with("https://") {
            url = u;
            sumber_manifest = "ASTER_TINYDROID_URL (mirror lokal)";
        }
    }
    if let Ok(h) = std::env::var("ASTER_TINYDROID_SHA256") {
        if sha256_valid(h.trim()) { sha = h.trim().to_lowercase(); }
    }
    if let Ok(n) = std::env::var("ASTER_TINYDROID_UKURAN") {
        if let Ok(n) = n.trim().parse::<u64>() { if n > 0 { total = n; } }
    }
    let (dest, part, berkas) = spec_dasar(app, "tinydroid", &berkas_aset);
    let job = buat_job(app, DlSpec {
        id: String::new(),
        tampil: format!("Tinydroid {} (Android API 30)", TD_VERSI),
        jenis: "tinydroid".into(), url, total, sha256: Some(sha),
        package_id: None, versi: TD_VERSI.into(), dest, part, berkas,
        sumber: "Paket bundel AsterOS v0.1.2 (Tinydroid 0.11.1 Apache 2.0 dari zhinea/tinydroid)".into(),
        ikon: String::new(),
        catatan: format!("lisensi {}; sha256 diverifikasi ({}); selesai unduh langsung diekstrak aman ke data/packages/tinydroid beserta LICENSE.txt+NOTICE.txt resmi",
            TD_LISENSI, sumber_manifest),
    });
    (202, json!({"ok": true, "job": job, "tinydroid": tinydroid_status(app)}))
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
/* Sehat = /api/health menjawab identitas asteros-backend, bukan
   sekadar port terbuka (aplikasi lain bisa menduduki port itu). */
fn backend_health_ok(port: u16) -> bool {
    let addr = format!("127.0.0.1:{}", port);
    let Ok(mut s) = TcpStream::connect_timeout(
        &addr.parse().unwrap(), Duration::from_millis(800)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    if s.write_all(b"GET /api/health HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").is_err() {
        return false;
    }
    let mut buf = String::new();
    let _ = s.take(65536).read_to_string(&mut buf);
    buf.contains("\"app\": \"asteros-backend\"")
        || buf.contains("\"app\":\"asteros-backend\"")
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
            let alasan = if tinydroid_didukung() {
                "biner Tinydroid belum terpasang — pasang dulu lewat POST /api/android/tinydroid/install"
            } else {
                "Tinydroid tidak bisa berjalan native di HP Android"
            };
            app.td.lock().unwrap().last = json!({"ok": false, "waktu": iso_now(),
                "apk": apk.map(|p| p.to_string_lossy().into_owned()), "alasan": alasan});
            return merge(json!({"ok": false, "error": alasan}), tinydroid_status(app));
        }
    };
    let (bisa_jalan, alasan_tidak_bisa) = td_bisa_jalan(Some(&bin));
    if !bisa_jalan {
        let alasan = alasan_tidak_bisa
            .unwrap_or_else(|| "Tinydroid tidak bisa dijalankan di platform ini".into());
        app.td.lock().unwrap().last = json!({"ok": false, "waktu": iso_now(),
            "apk": apk.map(|p| p.to_string_lossy().into_owned()), "alasan": alasan});
        return merge(json!({"ok": false, "error": alasan}), tinydroid_status(app));
    }
    let port = tinydroid_port(app);
    let set = os_settings(app);
    let a = &set["android"];
    let share_rel = a["share"].as_str().unwrap_or("").trim_start_matches('/');
    let share_dir = if share_rel.is_empty() { app.data.clone() }
        else { app.data.join(share_rel) };
    // Catatan: --no-stats TIDAK ada di Tinydroid 0.11.1 (biner menolak
    // "unknown option --no-stats", terverifikasi di VM; statistik harian
    // + flag itu baru di versi lebih baru). Jangan ditambahkan.
    let mut args: Vec<String> = vec!["--serve".into(), port.to_string(),
        "--net".into(),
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
                "catatan": "SARAN tersimpan saja: flag resolusi/DPI Tinydroid v0.11.1 tidak terdokumentasi yang kami ketahui, tidak diklaim diterapkan"},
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
// Bug v0.1.2 Windows asli: installer all-in-one hanya mengekstrak
// payload.zip ke folder payload (isi linux-minimal masih .tar.gz) dan
// tidak membundel node.exe, jadi terminal gagal di laptop tanpa Node
// (CI lolos karena runner punya Node). Perbaikan v0.1.3: Node resmi
// dibundel installer (ASTER_NODE dari host/launcher) dan backend
// mengekstrak asteros-linux-minimal.tar.gz dari payload ke
// data/linux-runtime sendiri sebelum sidecar jalan.
fn exe_dir() -> PathBuf {
    std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}
fn cari_node(app: &App) -> String {
    if let Ok(n) = std::env::var("ASTER_NODE") {
        if !n.trim().is_empty() { return n; }
    }
    let nama = if cfg!(windows) { "node.exe" } else { "node" };
    let exe = exe_dir();
    let mut kandidat = vec![
        exe.join(nama), exe.join("node").join(nama),
        exe.join("../node").join(nama),
        exe.join("payload").join(nama),
        exe.join("payload/node").join(nama),
        exe.join("../payload").join(nama),
        exe.join("../payload/node").join(nama),
        app.root.join(nama), app.root.join("node").join(nama),
        app.root.join("payload").join(nama),
        app.root.join("payload/node").join(nama),
        app.data.join("node").join(nama),
        app.data.join("payload").join(nama),
    ];
    if let Ok(d) = std::env::var("ASTER_PAYLOAD_DIR") {
        let p = PathBuf::from(d);
        kandidat.insert(0, p.join("node").join(nama));
        kandidat.insert(0, p.join(nama));
    }
    if let Ok(d) = std::env::var("ASTER_HOME") {
        kandidat.push(PathBuf::from(&d).join("payload").join(nama));
        kandidat.push(PathBuf::from(d).join(nama));
    }
    for k in kandidat { if k.is_file() { return k.display().to_string(); } }
    nama.to_string() // fallback PATH (pengembangan)
}
fn linux_runtime_siap(dir: &Path) -> bool {
    dir.join("unkernel-test/package/dist/node.mjs").is_file()
        && dir.join("linux/aster-buildroot.ext4").is_file()
}
fn ensure_linux_runtime(app: &App) -> Result<PathBuf, String> {
    if let Ok(d) = std::env::var("ASTER_LINUX_ROOT") {
        let p = PathBuf::from(&d);
        if linux_runtime_siap(&p) { return Ok(p); }
    }
    if linux_runtime_siap(&app.root) { return Ok(app.root.clone()); }
    let tujuan = app.data.join("linux-runtime");
    if linux_runtime_siap(&tujuan) { return Ok(tujuan); }
    // Cari arsip linux-minimal di payload installer.
    let exe = exe_dir();
    let mut basis: Vec<PathBuf> = vec![];
    if let Ok(d) = std::env::var("ASTER_PAYLOAD_DIR") { basis.push(PathBuf::from(d)); }
    if let Ok(d) = std::env::var("ASTER_HOME") { basis.push(PathBuf::from(d).join("payload")); }
    basis.extend([
        exe.join("payload"), exe.join("../payload"),
        app.root.join("payload"), app.root.join("../payload"),
        app.data.join("payload"), app.data.join("../payload"),
        app.root.clone(), app.data.clone(),
    ]);
    let mut arsip: Option<PathBuf> = None;
    let mut dicari: Vec<String> = vec![];
    for b in &basis {
        for rel in ["payload/asteros-linux-minimal.tar.gz",
                    "asteros-linux-minimal.tar.gz"] {
            let k = b.join(rel);
            dicari.push(k.display().to_string());
            if k.is_file() { arsip = Some(k); break; }
        }
        if arsip.is_some() { break; }
    }
    let arsip = arsip.ok_or_else(|| format!(
        "paket Linux minimal (asteros-linux-minimal.tar.gz) tidak ditemukan di payload installer; dicari di: {}",
        dicari.join(", ")))?;
    std::fs::create_dir_all(&tujuan)
        .map_err(|e| format!("gagal membuat {}: {e}", tujuan.display()))?;
    // tar sistem: Windows 10 1803+ punya System32\tar.exe, Linux/Android
    // punya tar. Ekstrak ke folder sementara lalu pindah supaya folder
    // setengah jadi tidak dianggap siap.
    let tmp = app.data.join("linux-runtime.tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)
        .map_err(|e| format!("gagal membuat {}: {e}", tmp.display()))?;
    let tar = if cfg!(windows) {
        std::env::var("SystemRoot")
            .map(|s| format!("{s}\\System32\\tar.exe"))
            .unwrap_or_else(|_| "tar.exe".into())
    } else { "tar".into() };
    let mut cmd = Command::new(&tar);
    cmd.arg("-xzf").arg(&arsip).arg("-C").arg(&tmp)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!(
        "gagal menjalankan tar sistem ({tar}) untuk mengekstrak {}: {e}",
        arsip.display()))?;
    if !out.status.success() || !linux_runtime_siap(&tmp) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!(
            "ekstrak {} gagal (kode {:?}): {}",
            arsip.display(), out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()));
    }
    let _ = std::fs::remove_dir_all(&tujuan);
    std::fs::rename(&tmp, &tujuan)
        .map_err(|e| format!("gagal memindah runtime Linux ke {}: {e}", tujuan.display()))?;
    Ok(tujuan)
}
fn sidecar_server_path(app: &App) -> Option<PathBuf> {
    let exe = exe_dir();
    let mut kandidat = vec![
        app.root.join("backend/server.mjs"),
        exe.join("backend/server.mjs"),
        exe.join("../backend/server.mjs"),
        exe.join("payload/backend/server.mjs"),
        exe.join("../payload/backend/server.mjs"),
        app.root.join("payload/backend/server.mjs"),
        app.data.join("backend/server.mjs"),
    ];
    if let Ok(d) = std::env::var("ASTER_PAYLOAD_DIR") {
        kandidat.push(PathBuf::from(&d).join("backend/server.mjs"));
        kandidat.push(PathBuf::from(d).join("server.mjs"));
    }
    kandidat.into_iter().find(|k| k.is_file())
}
fn ekor_log(path: &Path, maks_baris: usize) -> String {
    let Ok(teks) = std::fs::read_to_string(path) else { return String::new() };
    let baris: Vec<&str> = teks.lines().filter(|l| !l.trim().is_empty()).collect();
    let mulai = baris.len().saturating_sub(maks_baris);
    baris[mulai..].join(" | ").chars().take(1200).collect()
}
fn port_bebas(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}
/* Satu percobaan spawn sidecar di port tertentu. stderr+stdout masuk
   data/backend-sidecar.log (append, dengan header percobaan) dan ekor
   log asli ikut di pesan error — bukan tebakan "(port dipakai?)".
   Node lama yang menolak --experimental-wasm-jspi dicoba sekali lagi
   tanpa flag itu (unkernel lalu melaporkan error aslinya sendiri). */
fn spawn_sidecar(app: &App, port: u16, server: &Path, node: &str,
                 linux_root: &Path, log_path: &Path) -> Result<Child, String> {
    for pakai_jspi in [true, false] {
        {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true)
                .append(true).open(log_path) {
                let _ = writeln!(f,
                    "--- {} spawn sidecar port={} node={} server={} jspi={}",
                    iso_now(), port, node, server.display(), pakai_jspi);
            }
        }
        let log = std::fs::OpenOptions::new().create(true).append(true)
            .open(log_path).ok();
        let log_err = log.as_ref().and_then(|f| f.try_clone().ok());
        let mut cmd = Command::new(node);
        if pakai_jspi { cmd.arg("--experimental-wasm-jspi"); }
        cmd.arg(server)
            .env("PORT", port.to_string())
            .env("ASTER_NODE_PORT", port.to_string())
            .env("ASTER_ROOT", &app.root)
            .env("ASTER_DATA", &app.data)
            .env("ASTER_PLATFORM", platform_host())
            .env("ASTER_SIDECAR", "1")
            .env("ASTER_LINUX_ROOT", linux_root)
            .current_dir(&app.root)
            .stdin(Stdio::null())
            .stdout(log.map(Stdio::from).unwrap_or_else(Stdio::null))
            .stderr(log_err.map(Stdio::from).unwrap_or_else(Stdio::null));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().map_err(|e| format!(
            "runtime Node terbundel gagal jalan ({node}): {e} — pasang ulang AsterOS dari installer resmi, tidak perlu install Node manual (log: {})",
            log_path.display()))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let ekor = ekor_log(log_path, 8);
                let rendah = ekor.to_lowercase();
                if pakai_jspi && (rendah.contains("experimental-wasm-jspi")
                    || rendah.contains("bad option")) {
                    eprintln!("AsterOS: Node menolak flag JSPI, coba tanpa flag: {ekor}");
                    break; // lanjut percobaan tanpa JSPI
                }
                return Err(format!(
                    "sidecar Node keluar sebelum siap (kode {:?}, port {}): {} (log: {})",
                    status.code(), port,
                    if ekor.is_empty() { "tanpa pesan di log".into() } else { ekor },
                    log_path.display()));
            }
            if backend_health_ok(port) { return Ok(child); }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err(format!(
                    "sidecar Node tidak siap dalam 15 detik (port {}): {} (log: {})",
                    port, ekor_log(log_path, 8), log_path.display()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Err(format!("sidecar Node gagal jalan di port {} (log: {}): {}",
        port, log_path.display(), ekor_log(log_path, 8)))
}
fn ensure_sidecar(app: &App) -> R<u16> {
    // Serial: dua klik Terminal bersamaan tidak spawn dua sidecar.
    let _g = app.sidecar_lock.lock().unwrap();
    if sidecar_running(app) { return Ok(sidecar_port_aktif(app)); }
    let Some(server) = sidecar_server_path(app) else {
        return err(503, &format!(
            "sidecar terminal tidak terbundel: {} tidak ada — pasang ulang AsterOS dari installer resmi",
            app.root.join("backend/server.mjs").display()));
    };
    let node = cari_node(app);
    ensure_data(app);
    let linux_root = ensure_linux_runtime(app)
        .map_err(|e| ApiErr(503, format!("runtime Linux terminal belum siap: {e}")))?;
    let log_path = app.data.join("backend-sidecar.log");
    let dasar = app.sidecar_base_port;
    // Watchdog: maksimal dua siklus (awal + satu restart) per panggilan;
    // tiap siklus memindai dasar..=dasar+9 (18787..=18796).
    let mut error_terakhir = String::new();
    for siklus in 0..2 {
        // 1) Sidecar lama yang sehat di rentang port dipakai ulang.
        for port in dasar..=dasar.saturating_add(9) {
            if port == app.port { continue; }
            if backend_health_ok(port) {
                *app.sidecar_port.lock().unwrap() = port;
                *app.sidecar_eksternal.lock().unwrap() = true;
                eprintln!("AsterOS: sidecar lama sehat di port {port} dipakai ulang");
                return Ok(port);
            }
        }
        // 2) Spawn di port bebas pertama; port bentrok (EADDRINUSE di
        //    log / port tidak bebas) lanjut ke port berikutnya.
        for port in dasar..=dasar.saturating_add(9) {
            if port == app.port || !port_bebas(port) { continue; }
            match spawn_sidecar(app, port, &server, &node, &linux_root, &log_path) {
                Ok(child) => {
                    *app.sidecar_port.lock().unwrap() = port;
                    *app.sidecar_eksternal.lock().unwrap() = false;
                    *app.sidecar.lock().unwrap() = Some(child);
                    if port != dasar {
                        eprintln!("AsterOS: port sidecar {dasar} dipakai, fallback ke {port}");
                    }
                    return Ok(port);
                }
                Err(e) => {
                    let bentrok = e.to_lowercase().contains("eaddrinuse")
                        || e.to_lowercase().contains("address already in use");
                    error_terakhir = e;
                    if bentrok { continue; }
                    break;
                }
            }
        }
        if siklus == 0 {
            eprintln!("AsterOS: sidecar gagal siklus pertama, watchdog restart sekali: {error_terakhir}");
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    err(503, if error_terakhir.is_empty() {
        format!("semua port sidecar {}..={} dipakai aplikasi lain (log: {})",
            dasar, dasar.saturating_add(9), log_path.display())
    } else { error_terakhir })
}
fn proxy_sidecar(app: &App, method: &str, path_q: &str, body: &[u8],
                 content_type: &str) -> R<Resp> {
    match proxy_sidecar_once(app, method, path_q, body, content_type) {
        Ok(r) => Ok(r),
        Err(ApiErr(502, pesan)) if pesan.starts_with("sidecar tidak terjangkau") => {
            // Watchdog: sidecar mati di tengah jalan -> bersihkan state,
            // nyalakan ulang sekali (ensure_sidecar), ulangi permintaan.
            eprintln!("AsterOS: proxy sidecar gagal ({pesan}), restart sidecar sekali");
            *app.sidecar_eksternal.lock().unwrap() = false;
            if let Some(mut c) = app.sidecar.lock().unwrap().take() {
                let _ = c.kill();
            }
            proxy_sidecar_once(app, method, path_q, body, content_type)
        }
        Err(e) => Err(e),
    }
}
fn proxy_sidecar_once(app: &App, method: &str, path_q: &str, body: &[u8],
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
        .args(["-sI", "-L", "--max-time", "15", "-A", "AsterOS/0.1.2", url])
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
    let part = std::fs::metadata(&job.spec.part).map(|m| m.len()).unwrap_or(0);
    if part == 0 && job.spec.total > 0 {
        // .part sudah di-rename ke tujuan, job sedang verifikasi/ekstrak:
        // progress tetap 100%, bukan turun ke 0.
        if std::fs::metadata(&job.spec.dest).map(|m| m.len()).unwrap_or(0)
            == job.spec.total {
            return job.spec.total;
        }
    }
    part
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
    if spec.jenis == "tinydroid" {
        // Unduhan selesai + sha256 cocok (finalisasi_part): ekstrak aman
        // ke data/packages/tinydroid dan pastikan terdeteksi. Ekstrak
        // gagal = job gagal dengan alasan asli, bukan "selesai" palsu.
        match ekstrak_tinydroid_paket(app, &spec.dest) {
            Ok(bin) => {
                add_notif(app, "Tinydroid terpasang",
                    &format!("Paket resmi terekstrak, biner terdeteksi di {}. APK sekarang bisa dijalankan dari jendela Android.", bin.display()),
                    "android");
            }
            Err(e) => {
                job_gagal(app, spec, gen, format!(
                    "paket Tinydroid terunduh tetapi ekstrak gagal: {}", e));
                return;
            }
        }
        set_job(app, &spec.id, gen, |j| {
            j.status = "selesai".into(); j.error = None; j.kecepatan = 0;
            if j.spec.total == 0 { j.spec.total = ukuran; }
        });
        return;
    }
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
        let meta = apkmeta::apk_meta_file(&spec.dest);
        let package_id = if !meta.package_id.is_empty() { meta.package_id.clone() }
            else { spec.package_id.clone().unwrap_or_default() };
        let label = label_terbaik(&meta, &spec.tampil, &package_id, &nama_file);
        let versi = if !meta.versi.is_empty() { meta.versi.clone() }
            else { spec.versi.clone() };
        let id_app = if package_id.is_empty() { stem_berkas(&nama_file) }
            else { package_id.clone() };
        let ikon = {
            let dari_apk = simpan_ikon_apk(app, &id_app, &meta);
            if dari_apk.is_empty() { spec.ikon.clone() } else { dari_apk }
        };
        let mut entry = json!({"nama": nama_file, "label": label,
            "ukuran": ukuran,
            "sumber": spec.sumber, "versi": versi,
            "status": "antre — siap dipasang ke Tinydroid", "info": info, "catatan": spec.catatan,
            "ditambah": iso_now()});
        if !package_id.is_empty() { entry["packageId"] = json!(package_id); }
        queue_add(app, entry);
        register_app(app, json!({
            "id": id_app,
            "nama": label, "label": label, "jenis": "android",
            "packageId": if package_id.is_empty() { Value::Null } else { json!(package_id) },
            "versi": versi, "ukuran": ukuran, "ikon": ikon,
            "status": "antre — siap dipasang ke Tinydroid",
            "sumber": spec.sumber, "berkas": spec.berkas, "url": spec.url, "catatan": spec.catatan,
            "labelDicek": true, "metaApkUkuran": ukuran,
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
               "-A", "AsterOS/0.1.2", "-o", &spec.part.to_string_lossy(), &spec.url])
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
        "tinydroid" => "packages",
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
        "tinydroid" => Ok(install_tinydroid(app).1),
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
        _ => err(400, "jenis harus fdroid|fdroid-app|microg|aurora|tinydroid|update|url"),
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
    if a["label"].as_str().unwrap_or("").is_empty() {
        a["label"] = a["nama"].clone();
    }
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
            "id": id,
            "nama": q["label"].as_str().filter(|l| !l.trim().is_empty())
                .map(|l| l.to_string())
                .or_else(|| pid.as_deref().and_then(nama_dikenal).map(|n| n.to_string()))
                .unwrap_or_else(|| pid.clone().unwrap_or_else(|| stem_berkas(&nama_file))),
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
    // Perbaiki registry lama yang namanya masih package/stem berkas:
    // parse ulang APK di data/APK (label+ikon+package+versi asli).
    // Sekali diperbaiki ditandai labelDicek+metaApkUkuran supaya APK
    // besar tidak diparse ulang tiap daftar diminta.
    let mut antrean = read_queue(app);
    let mut antrean_berubah = false;
    for entry in registry.iter_mut() {
        let berkas = entry["berkas"].as_str().unwrap_or("").to_string();
        let nama_file = berkas.rsplit('/').next().unwrap_or("").to_string();
        if !nama_file.to_lowercase().ends_with(".apk") { continue; }
        let apk_path = app.data.join("APK").join(&nama_file);
        let Ok(md) = std::fs::metadata(&apk_path) else { continue };
        let nama = entry["nama"].as_str().unwrap_or("").to_string();
        let nama_buruk = nama.is_empty()
            || nama == entry["id"].as_str().unwrap_or("")
            || nama == entry["packageId"].as_str().unwrap_or("\0")
            || nama == stem_berkas(&nama_file)
            || valid_package_id(&nama);
        let sudah_dicek = entry["labelDicek"] == json!(true)
            && entry["metaApkUkuran"].as_u64() == Some(md.len());
        if sudah_dicek && !nama_buruk { continue; }
        if !nama_buruk && !entry["ikon"].as_str().unwrap_or("").is_empty()
            && entry["packageId"].is_string() && sudah_dicek { continue; }
        let meta = apkmeta::apk_meta_file(&apk_path);
        let package_id = if !meta.package_id.is_empty() { meta.package_id.clone() }
            else { entry["packageId"].as_str().unwrap_or("").to_string() };
        let label = label_terbaik(&meta, &nama, &package_id, &nama_file);
        if entry["nama"].as_str() != Some(label.as_str()) {
            entry["nama"] = json!(label);
            berubah = true;
        }
        entry["label"] = json!(label);
        if !package_id.is_empty()
            && entry["packageId"].as_str() != Some(package_id.as_str()) {
            entry["packageId"] = json!(package_id);
            berubah = true;
        }
        if !meta.versi.is_empty() && entry["versi"].as_str() != Some(meta.versi.as_str()) {
            entry["versi"] = json!(meta.versi);
            berubah = true;
        }
        let id_app = entry["id"].as_str().unwrap_or("").to_string();
        let ikon = simpan_ikon_apk(app,
            if package_id.is_empty() { &id_app } else { &package_id }, &meta);
        if !ikon.is_empty() && entry["ikon"].as_str() != Some(ikon.as_str()) {
            entry["ikon"] = json!(ikon);
            berubah = true;
        }
        if entry["ukuran"].as_u64() != Some(md.len()) {
            entry["ukuran"] = json!(md.len());
            berubah = true;
        }
        if !sudah_dicek {
            entry["labelDicek"] = json!(true);
            entry["metaApkUkuran"] = json!(md.len());
            berubah = true;
        }
        for q in antrean.iter_mut() {
            if q["nama"].as_str() == Some(nama_file.as_str())
                && q["label"].as_str() != Some(label.as_str()) {
                q["label"] = json!(label);
                if !package_id.is_empty() { q["packageId"] = json!(package_id); }
                antrean_berubah = true;
            }
        }
    }
    // APK di data/APK yang belum ada di registry/antrean (mis. disalin
    // manual): daftarkan dengan label aslinya.
    {
        let berkas_ada: Vec<String> = registry.iter()
            .filter_map(|x| x["berkas"].as_str().map(|b| b.to_string())).collect();
        if let Ok(rd) = std::fs::read_dir(app.data.join("APK")) {
            let mut berkas_apk: Vec<PathBuf> = rd.flatten().map(|e| e.path())
                .filter(|p| p.extension().map(|e| e.to_string_lossy().to_lowercase() == "apk")
                    .unwrap_or(false)).collect();
            berkas_apk.sort();
            for apk_path in berkas_apk {
                let nama_file = apk_path.file_name()
                    .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let berkas = format!("APK/{}", nama_file);
                if berkas_ada.contains(&berkas) { continue; }
                let meta = apkmeta::apk_meta_file(&apk_path);
                let package_id = meta.package_id.clone();
                let id = if package_id.is_empty() { stem_berkas(&nama_file) }
                    else { package_id.clone() };
                if registry.iter().any(|x| x["id"].as_str() == Some(id.as_str())) {
                    continue;
                }
                let label = label_terbaik(&meta, "", &package_id, &nama_file);
                let ukuran = std::fs::metadata(&apk_path).map(|m| m.len()).unwrap_or(0);
                let ikon = simpan_ikon_apk(app, &id, &meta);
                registry.push(normalisasi_app(json!({
                    "id": id, "nama": label, "label": label, "jenis": "android",
                    "packageId": if package_id.is_empty() { Value::Null }
                        else { json!(package_id) },
                    "versi": meta.versi, "ukuran": ukuran, "ikon": ikon,
                    "status": "antre — siap dipasang ke Tinydroid",
                    "sumber": "data/APK", "berkas": berkas, "url": "",
                    "labelDicek": true, "metaApkUkuran": ukuran})));
                berubah = true;
            }
        }
    }
    if antrean_berubah { write_queue(app, &antrean); }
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
                    for ext in ["png", "webp", "jpg"] {
                        let _ = std::fs::remove_file(
                            app.data.join("icons").join(format!("{}.{}", id, ext)));
                    }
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
              "-w", "%{http_code}", "-A", "AsterOS/0.1.2",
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

/* ---------- update delta per komponen ----------
   Manifest rilis: {versi, komponen:[{nama,versi,url,ukuran,sha256,tujuan}]}
   tujuan relatif aman terhadap root instalasi ("data/..." terhadap
   folder data, "payload/..." terhadap ASTER_PAYLOAD_DIR bila ada).
   Hanya komponen yang hash lokalnya beda yang diunduh. Shell/komponen
   biasa diterapkan atomik langsung; komponen backend di-stage ke
   data/update-pending dan diterapkan saat backend restart berikutnya
   (biner yang sedang jalan tidak ditimpa diam-diam). */
fn delta_manifest_url() -> String {
    std::env::var("ASTER_UPDATE_MANIFEST_URL").ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://github.com/Ruselmi/asteros/releases/latest/download/update-manifest.json".into())
}
fn delta_ambil_manifest() -> Result<Value, String> {
    let url = delta_manifest_url();
    let body: Vec<u8> = if let Some(path) = url.strip_prefix("file://") {
        std::fs::read(path).map_err(|e| format!("manifest lokal {path} tidak terbaca: {e}"))?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        let r = curl_fetch(&url, "GET", None, 4 * 1024 * 1024, true, 20)
            .map_err(|e| format!("ambil manifest update gagal: {}", e.1))?;
        if r.code != 200 {
            return Err(format!("manifest update HTTP {} dari {}", r.code, url));
        }
        r.body
    } else {
        std::fs::read(&url).map_err(|e| format!("manifest {url} tidak terbaca: {e}"))?
    };
    let v: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("manifest update bukan JSON valid: {e}"))?;
    if v["komponen"].as_array().is_none() {
        return Err("manifest update tanpa array komponen".into());
    }
    Ok(v)
}
fn delta_tujuan_aman(tujuan: &str) -> Option<String> {
    let t = tujuan.trim().replace('\\', "/");
    if t.is_empty() || t.starts_with('/') || t.contains(':')
        || t.contains('\0') { return None; }
    let mut bagian: Vec<&str> = vec![];
    for p in t.split('/') {
        if p.is_empty() || p == "." { continue; }
        if p == ".." { return None; }
        bagian.push(p);
    }
    if bagian.is_empty() { return None; }
    Some(bagian.join("/"))
}
fn delta_tujuan_path(app: &App, tujuan: &str) -> PathBuf {
    if let Some(sisa) = tujuan.strip_prefix("data/") {
        return app.data.join(sisa);
    }
    if let Some(sisa) = tujuan.strip_prefix("payload/") {
        if let Ok(d) = std::env::var("ASTER_PAYLOAD_DIR") {
            if !d.trim().is_empty() { return PathBuf::from(d).join(sisa); }
        }
    }
    app.root.join(tujuan)
}
fn delta_state_lokal(app: &App) -> Value {
    read_json_file(&app.data.join("update-state.json"), json!({}))
}
fn delta_url_komponen(manifest_url: &str, url: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://")
        || url.starts_with("file://") { return url.to_string(); }
    // Relatif terhadap folder manifest.
    match manifest_url.rfind('/') {
        Some(i) => format!("{}/{}", &manifest_url[..i], url.trim_start_matches('/')),
        None => url.to_string(),
    }
}
fn delta_platform_cocok(nama: &str) -> bool {
    // Manifest berisi backend semua platform; user hanya mengunduh
    // backend platformnya sendiri.
    let platform = platform_host();
    match nama {
        "backend-windows" => platform == "windows",
        "backend-linux" => platform == "linux",
        "backend-android" => platform == "android",
        "backend-macos" => platform == "macos",
        _ => true,
    }
}
fn delta_arsip_folder(k: &Value, tujuan: &str) -> bool {
    // Komponen arsip (mis. shell zip) dengan tujuan folder (runtime):
    // diekstrak ke folder itu, bukan ditulis sebagai berkas.
    let url = k["url"].as_str().unwrap_or("").to_lowercase();
    let arsip = url.ends_with(".zip") || url.ends_with(".tar.gz")
        || url.ends_with(".tgz") || url.ends_with(".tar.xz");
    let segmen_terakhir = tujuan.rsplit('/').next().unwrap_or("");
    arsip && !segmen_terakhir.contains('.')
}
fn delta_check(app: &App) -> Result<Value, String> {
    let manifest = delta_ambil_manifest()?;
    let manifest_url = delta_manifest_url();
    let versi_baru = manifest["versi"].as_str().unwrap_or("").to_string();
    let state = delta_state_lokal(app);
    let versi_sekarang = state["versi"].as_str()
        .filter(|v| !v.is_empty()).map(|v| v.to_string())
        .unwrap_or_else(versi_saat_ini);
    let mut komponen_out: Vec<Value> = vec![];
    let (mut total_unduh, mut total_semua) = (0u64, 0u64);
    for k in manifest["komponen"].as_array().cloned().unwrap_or_default() {
        let nama = k["nama"].as_str().unwrap_or("").to_string();
        let versi = k["versi"].as_str().unwrap_or("").to_string();
        let ukuran = k["ukuran"].as_u64().unwrap_or(0);
        let sha = k["sha256"].as_str().unwrap_or("").to_lowercase();
        let tujuan_raw = k["tujuan"].as_str().unwrap_or("");
        total_semua += ukuran;
        let (perlu, alasan) = match delta_tujuan_aman(tujuan_raw) {
            None => (false, "tujuan tidak aman (traversal/absolut) ditolak".to_string()),
            Some(_tujuan) if !delta_platform_cocok(&nama) => {
                (false, format!("komponen platform lain, dilewati (host {})",
                    platform_host()))
            }
            Some(tujuan) => {
                if !sha256_valid(&sha) {
                    (false, "sha256 manifest tidak valid, komponen ditolak".to_string())
                } else {
                    let path = delta_tujuan_path(app, &tujuan);
                    if delta_arsip_folder(&k, &tujuan) {
                        // Folder hasil ekstrak: bandingkan sha arsip
                        // yang tercatat di update-state.json.
                        let sha_lokal = state["komponen"][&nama]["sha256"]
                            .as_str().unwrap_or("");
                        if sha_lokal.eq_ignore_ascii_case(&sha)
                            && path.is_dir() {
                            (false, "sudah sama (sha256 arsip tercatat cocok)".to_string())
                        } else {
                            (true, "arsip komponen berubah/belum tercatat di lokal".to_string())
                        }
                    } else if !path.is_file() {
                        (true, "belum ada di lokal".to_string())
                    } else if sha256_file(&path)
                        .map(|h| h.eq_ignore_ascii_case(&sha)).unwrap_or(false) {
                        (false, "sudah sama (sha256 lokal cocok)".to_string())
                    } else {
                        let versi_lokal = state["komponen"][&nama]["versi"]
                            .as_str().unwrap_or("");
                        if !versi_lokal.is_empty() && versi_lokal != versi {
                            (true, format!("versi lokal {versi_lokal} != {versi}, sha256 berbeda"))
                        } else {
                            (true, "sha256 lokal berbeda".to_string())
                        }
                    }
                }
            }
        };
        if perlu { total_unduh += ukuran; }
        komponen_out.push(json!({"nama": nama, "versi": versi,
            "ukuran": ukuran, "sha256": sha,
            "url": delta_url_komponen(&manifest_url, k["url"].as_str().unwrap_or("")),
            "tujuan": tujuan_raw, "perluUnduh": perlu, "alasan": alasan}));
    }
    let ada_update = komponen_out.iter()
        .any(|k| k["perluUnduh"] == json!(true));
    Ok(json!({"ok": true, "versiSekarang": versi_sekarang,
        "versiBaru": versi_baru, "adaUpdate": ada_update,
        "komponen": komponen_out, "totalUnduh": total_unduh,
        "totalSemua": total_semua, "manifestUrl": manifest_url,
        "dicekPada": iso_now()}))
}
fn delta_set(app: &App, ubah: impl FnOnce(&mut DeltaState)) {
    let mut d = app.delta.lock().unwrap();
    ubah(&mut d);
    if d.total_unduh > 0 && d.fase == "mengunduh" {
        d.persen = (d.byte_diunduh as f64 * 1000.0 / d.total_unduh as f64)
            .round() / 10.0;
    }
}
fn delta_status(app: &App) -> Value {
    let d = app.delta.lock().unwrap().clone();
    let pending = app.data.join("update-pending/pending.json").is_file();
    json!({"fase": d.fase, "persen": d.persen,
        "byteDiunduh": d.byte_diunduh, "totalUnduh": d.total_unduh,
        "pesan": d.pesan, "error": d.error, "versiBaru": d.versi_baru,
        "perluRestart": d.perlu_restart || pending,
        "diterapkan": d.diterapkan, "diStage": d.di_stage,
        "catatan": if pending {
            "komponen backend sudah di-stage di data/update-pending dan diterapkan saat backend restart berikutnya"
        } else { "" }})
}
fn delta_unduh(app: &App, url: &str, tujuan: &Path, ukuran: u64)
    -> Result<(), String> {
    if let Some(p) = tujuan.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let part = tujuan.with_extension("part");
    let _ = std::fs::remove_file(&part);
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-L", "--fail", "--max-time", "1800",
              "-A", "AsterOS/0.1.3", "-o"])
        .arg(&part);
    if ukuran > 0 {
        cmd.args(["--max-filesize", &ukuran.to_string()]);
    }
    cmd.arg(url).stdin(Stdio::null())
        .stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn()
        .map_err(|e| format!("curl gagal jalan untuk {url}: {e}"))?;
    let awal = delta_status(app)["byteDiunduh"].as_u64().unwrap_or(0);
    loop {
        let ada = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        delta_set(app, |d| { d.byte_diunduh = awal + ada; });
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() { break; }
                let mut err = String::new();
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut err);
                }
                return Err(format!("unduh {url} gagal (kode {:?}): {}",
                    status.code(), err.trim().chars().take(300).collect::<String>()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(format!("unduh {url} gagal: {e}")),
        }
    }
    std::fs::rename(&part, tujuan)
        .map_err(|e| format!("gagal memindah hasil unduh ke {}: {e}", tujuan.display()))
}
fn delta_adalah_backend(k: &Value) -> bool {
    let nama = k["nama"].as_str().unwrap_or("").to_lowercase();
    let tujuan = k["tujuan"].as_str().unwrap_or("").to_lowercase();
    nama.contains("backend") || tujuan.contains("backend")
        || tujuan.ends_with("asteros-backend")
        || tujuan.ends_with("asteros-backend.exe")
}
fn delta_apply_jalan(app: &Arc<App>) {
    let hasil = (|| -> Result<Value, String> {
        delta_set(app, |d| { d.fase = "memeriksa".into();
            d.pesan = "memeriksa manifest update".into(); d.error = None; });
        let cek = delta_check(app)?;
        let versi_baru = cek["versiBaru"].as_str().unwrap_or("").to_string();
        let total_unduh = cek["totalUnduh"].as_u64().unwrap_or(0);
        delta_set(app, |d| { d.versi_baru = Some(versi_baru.clone());
            d.total_unduh = total_unduh; d.byte_diunduh = 0;
            d.diterapkan = vec![]; d.di_stage = vec![]; });
        let perlu: Vec<Value> = cek["komponen"].as_array().cloned()
            .unwrap_or_default().into_iter()
            .filter(|k| k["perluUnduh"] == json!(true)).collect();
        if perlu.is_empty() {
            delta_set(app, |d| { d.fase = "selesai".into(); d.persen = 100.0;
                d.pesan = "semua komponen sudah sama, tidak ada yang diunduh".into(); });
            return Ok(cek);
        }
        let cap = format!("{}-{}", now_secs(), std::process::id());
        let staging = app.data.join("update-staging").join(&cap);
        let backup = app.data.join("update-backup").join(&cap);
        std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        // 1) Unduh hanya yang perlu + verifikasi sha256/ukuran.
        delta_set(app, |d| { d.fase = "mengunduh".into();
            d.pesan = format!("mengunduh {} komponen ({} byte)",
                perlu.len(), total_unduh); });
        let mut terunduh: Vec<(Value, PathBuf, String)> = vec![];
        for k in &perlu {
            let nama = k["nama"].as_str().unwrap_or("komponen");
            let tujuan = delta_tujuan_aman(k["tujuan"].as_str().unwrap_or(""))
                .ok_or_else(|| format!("tujuan komponen {nama} tidak aman"))?;
            let berkas_stage = staging.join(nama_berkas_aman(nama));
            delta_unduh(app, k["url"].as_str().unwrap_or(""),
                &berkas_stage, k["ukuran"].as_u64().unwrap_or(0))?;
            delta_set(app, |d| { d.fase = "memverifikasi".into();
                d.pesan = format!("memverifikasi sha256 {nama}"); });
            let sha = k["sha256"].as_str().unwrap_or("");
            if !sha256_file(&berkas_stage)
                .map(|h| h.eq_ignore_ascii_case(sha)).unwrap_or(false) {
                return Err(format!(
                    "sha256 komponen {nama} tidak cocok, update dibatalkan (staging di {})",
                    staging.display()));
            }
            let ukuran = k["ukuran"].as_u64().unwrap_or(0);
            let ada = std::fs::metadata(&berkas_stage).map(|m| m.len()).unwrap_or(0);
            if ukuran > 0 && ada != ukuran {
                return Err(format!(
                    "ukuran komponen {nama} {ada} != manifest {ukuran}, update dibatalkan"));
            }
            terunduh.push((k.clone(), berkas_stage, tujuan));
            delta_set(app, |d| { d.fase = "mengunduh".into(); });
        }
        // 2) Terapkan: backup lama, tulis atomik (tmp+rename sefolder).
        //    Backend di-stage untuk restart berikutnya.
        delta_set(app, |d| { d.fase = "menerapkan".into(); d.persen = 95.0;
            d.pesan = "menerapkan komponen (backup lama dibuat)".into(); });
        let mut sudah: Vec<(PathBuf, Option<PathBuf>)> = vec![];
        let mut diterapkan: Vec<String> = vec![];
        let mut di_stage: Vec<String> = vec![];
        let mut pending_komponen: Vec<Value> = vec![];
        let terapkan = |app: &App, k: &Value, stage: &Path, tujuan: &str,
                        sudah: &mut Vec<(PathBuf, Option<PathBuf>)>|
            -> Result<(), String> {
            let nama = k["nama"].as_str().unwrap_or("komponen");
            if delta_adalah_backend(k) {
                let pending_dir = app.data.join("update-pending/files");
                let dst = pending_dir.join(tujuan);
                if let Some(p) = dst.parent() {
                    std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                std::fs::copy(stage, &dst).map_err(|e| format!(
                    "gagal stage backend {nama}: {e}"))?;
                return Ok(());
            }
            if delta_arsip_folder(k, tujuan) {
                let ekstrak = stage.with_extension("ekstrak");
                let _ = std::fs::remove_dir_all(&ekstrak);
                std::fs::create_dir_all(&ekstrak).map_err(|e| e.to_string())?;
                let url_rendah = k["url"].as_str().unwrap_or("").to_lowercase();
                if url_rendah.ends_with(".zip") {
                    td_ekstrak_zip(stage, &ekstrak)?;
                } else {
                    td_ekstrak_tar(stage, &ekstrak)?;
                }
                fn kumpulkan(dir: &Path, dasar: &Path, out: &mut Vec<PathBuf>) {
                    if let Ok(rd) = std::fs::read_dir(dir) {
                        for e in rd.flatten() {
                            if e.path().is_dir() { kumpulkan(&e.path(), dasar, out); }
                            else if e.path().is_file() {
                                if let Ok(rel) = e.path().strip_prefix(dasar) {
                                    out.push(rel.to_path_buf());
                                }
                            }
                        }
                    }
                }
                let mut berkas: Vec<PathBuf> = vec![];
                kumpulkan(&ekstrak, &ekstrak, &mut berkas);
                if berkas.is_empty() {
                    return Err(format!("arsip komponen {nama} kosong"));
                }
                for rel in berkas {
                    let rel_s = rel.to_string_lossy().replace('\\', "/");
                    let Some(rel_aman) = delta_tujuan_aman(&rel_s) else {
                        return Err(format!(
                            "isi arsip {nama} tidak aman: {rel_s}"));
                    };
                    let dst = delta_tujuan_path(app,
                        &format!("{tujuan}/{rel_aman}"));
                    if let Some(p) = dst.parent() {
                        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                    }
                    let cadangan = if dst.is_file() {
                        let b = backup.join(tujuan).join(&rel_aman);
                        if let Some(p) = b.parent() {
                            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                        }
                        std::fs::copy(&dst, &b).map_err(|e| e.to_string())?;
                        Some(b)
                    } else { None };
                    let tmp = dst.with_extension(
                        format!("aster-tmp-{}", std::process::id()));
                    std::fs::copy(ekstrak.join(&rel), &tmp)
                        .map_err(|e| format!("gagal menulis {nama}: {e}"))?;
                    std::fs::rename(&tmp, &dst).map_err(|e| format!(
                        "gagal menerapkan {nama} ke {}: {e}", dst.display()))?;
                    sudah.push((dst, cadangan));
                }
                return Ok(());
            }
            let dst = delta_tujuan_path(app, tujuan);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            let cadangan = if dst.is_file() {
                let b = backup.join(tujuan);
                if let Some(p) = b.parent() {
                    std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                std::fs::copy(&dst, &b).map_err(|e| format!(
                    "gagal backup {nama}: {e}"))?;
                Some(b)
            } else { None };
            let tmp = dst.with_extension(format!("aster-tmp-{}", std::process::id()));
            std::fs::copy(stage, &tmp).map_err(|e| format!(
                "gagal menulis {nama}: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = std::fs::metadata(&dst) {
                    let _ = std::fs::set_permissions(&tmp, m.permissions());
                } else if tujuan.contains("tinydroid")
                    || !tujuan.contains('.') {
                    let _ = std::fs::set_permissions(&tmp,
                        std::fs::Permissions::from_mode(0o755));
                }
            }
            // Windows: berkas tujuan bisa terkunci; rename lama dulu.
            match std::fs::rename(&tmp, &dst) {
                Ok(()) => {}
                Err(_) => {
                    let lama = dst.with_extension(
                        format!("aster-lama-{}", std::process::id()));
                    let _ = std::fs::rename(&dst, &lama);
                    std::fs::rename(&tmp, &dst).map_err(|e| format!(
                        "gagal menerapkan {nama} ke {}: {e}", dst.display()))?;
                    let _ = std::fs::remove_file(&lama);
                }
            }
            sudah.push((dst, cadangan));
            Ok(())
        };
        for (k, stage, tujuan) in &terunduh {
            let nama = k["nama"].as_str().unwrap_or("komponen").to_string();
            match terapkan(app, k, stage, tujuan, &mut sudah) {
                Ok(()) => {
                    if delta_adalah_backend(k) {
                        di_stage.push(nama.clone());
                        pending_komponen.push(json!({"nama": nama,
                            "versi": k["versi"], "sha256": k["sha256"],
                            "tujuan": tujuan}));
                    } else { diterapkan.push(nama); }
                }
                Err(e) => {
                    // Rollback yang sudah diterapkan dari backup.
                    delta_set(app, |d| { d.fase = "rollback".into();
                        d.pesan = format!("menerapkan gagal ({e}), rollback dari backup"); });
                    for (dst, cadangan) in sudah.iter().rev() {
                        match cadangan {
                            Some(b) => { let _ = std::fs::copy(b, dst); }
                            None => { let _ = std::fs::remove_file(dst); }
                        }
                    }
                    return Err(format!("{e}; komponen yang sudah diterapkan di-rollback dari {}", backup.display()));
                }
            }
        }
        if !pending_komponen.is_empty() {
            write_json_file(&app.data.join("update-pending/pending.json"),
                &json!({"versiBaru": versi_baru, "komponen": pending_komponen,
                    "diStagePada": iso_now(),
                    "catatan": "diterapkan saat backend restart berikutnya"}));
        }
        // 3) Catat state lokal.
        let mut state = delta_state_lokal(app);
        if state["komponen"].as_object().is_none() {
            state["komponen"] = json!({});
        }
        for (k, _, tujuan) in &terunduh {
            let nama = k["nama"].as_str().unwrap_or("komponen");
            state["komponen"][nama] = json!({"versi": k["versi"],
                "sha256": k["sha256"], "tujuan": tujuan,
                "menungguRestart": delta_adalah_backend(k)});
        }
        if pending_komponen.is_empty() {
            state["versi"] = json!(versi_baru);
        } else {
            state["versiPending"] = json!(versi_baru);
        }
        state["diperbaruiPada"] = json!(iso_now());
        write_json_file(&app.data.join("update-state.json"), &state);
        let perlu_restart = !di_stage.is_empty();
        delta_set(app, |d| { d.fase = "selesai".into(); d.persen = 100.0;
            d.byte_diunduh = d.total_unduh;
            d.perlu_restart = perlu_restart;
            d.diterapkan = diterapkan.clone(); d.di_stage = di_stage.clone();
            d.pesan = if perlu_restart {
                format!("{} komponen diterapkan langsung, {} di-stage menunggu restart backend",
                    diterapkan.len(), di_stage.len())
            } else {
                format!("{} komponen diterapkan langsung", diterapkan.len())
            }; });
        Ok(cek)
    })();
    if let Err(e) = hasil {
        delta_set(app, |d| { d.fase = "gagal".into();
            d.error = Some(e.clone()); d.pesan = e; });
    }
}
fn delta_apply(app: &Arc<App>) -> (u16, Value) {
    {
        let d = app.delta.lock().unwrap();
        if ["memeriksa", "mengunduh", "memverifikasi", "menerapkan", "rollback"]
            .contains(&d.fase.as_str()) {
            return (409, json!({"ok": false,
                "error": "update delta sedang berjalan",
                "status": delta_status(app)}));
        }
    }
    delta_set(app, |d| { *d = DeltaState::default();
        d.fase = "memeriksa".into(); d.pesan = "memulai update delta".into(); });
    let app2 = app.clone();
    std::thread::spawn(move || delta_apply_jalan(&app2));
    (202, json!({"ok": true, "status": delta_status(app)}))
}
/* Terapkan komponen backend yang di-stage, dipanggil sekali saat start
   sebelum listen. Kegagalan dicatat, pending dipertahankan untuk
   percobaan berikutnya (tidak dihapus diam-diam). */
fn terapkan_update_pending(app: &App) {
    let pending_file = app.data.join("update-pending/pending.json");
    if !pending_file.is_file() { return; }
    let pending = read_json_file(&pending_file, json!({}));
    let Some(komponen) = pending["komponen"].as_array().cloned() else { return };
    let backup = app.data.join("update-backup")
        .join(format!("pending-{}-{}", now_secs(), std::process::id()));
    for k in &komponen {
        let Some(tujuan) = delta_tujuan_aman(k["tujuan"].as_str().unwrap_or(""))
        else { continue };
        let stage = app.data.join("update-pending/files").join(&tujuan);
        if !stage.is_file() {
            eprintln!("AsterOS: update pending {} berkas stage hilang", tujuan);
            return;
        }
        if !sha256_file(&stage).map(|h| h.eq_ignore_ascii_case(
            k["sha256"].as_str().unwrap_or(""))).unwrap_or(false) {
            eprintln!("AsterOS: update pending {} sha256 tidak cocok, tidak diterapkan", tujuan);
            return;
        }
        let dst = delta_tujuan_path(app, &tujuan);
        if let Some(p) = dst.parent() { let _ = std::fs::create_dir_all(p); }
        if dst.is_file() {
            let b = backup.join(&tujuan);
            if let Some(p) = b.parent() { let _ = std::fs::create_dir_all(p); }
            let _ = std::fs::copy(&dst, &b);
        }
        let tmp = dst.with_extension(format!("aster-tmp-{}", std::process::id()));
        if std::fs::copy(&stage, &tmp).is_err() {
            eprintln!("AsterOS: update pending {} gagal ditulis", tujuan);
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp,
                std::fs::Permissions::from_mode(0o755));
        }
        if std::fs::rename(&tmp, &dst).is_err() {
            let lama = dst.with_extension(
                format!("aster-lama-{}", std::process::id()));
            let _ = std::fs::rename(&dst, &lama);
            if std::fs::rename(&tmp, &dst).is_err() {
                eprintln!("AsterOS: update pending {} gagal diterapkan", tujuan);
                return;
            }
            let _ = std::fs::remove_file(&lama);
        }
        println!("AsterOS: update delta pending diterapkan: {tujuan}");
    }
    let mut state = delta_state_lokal(app);
    if let Some(v) = pending["versiBaru"].as_str() {
        state["versi"] = json!(v);
        if let Some(o) = state.as_object_mut() { o.remove("versiPending"); }
    }
    if let Some(komp) = state["komponen"].as_object_mut() {
        for (_, v) in komp.iter_mut() { v["menungguRestart"] = json!(false); }
    }
    write_json_file(&app.data.join("update-state.json"), &state);
    let _ = std::fs::remove_dir_all(app.data.join("update-pending"));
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
/* ---------- alpine-android: Linux + Droiduin (jalur Android utama) ----------
   Rootfs Alpine x86_64 + glibc + OpenJDK + Droiduin API 35 + cage headless.
   Frame JPEG diteruskan ke jendela AsterOS; input klik/sentuh/keyboard
   ditulis ke FIFO sesi. Di Windows butuh lapisan Linux (WSL2/container);
   di HP ARM tidak bisa (x86_64 saja) — dilaporkan jujur di status. */
fn du_rootfs(app: &App) -> Option<PathBuf> {
    let mut kandidat: Vec<PathBuf> = vec![];
    if let Ok(v) = std::env::var("ASTER_ALPINE_ANDROID") {
        kandidat.push(PathBuf::from(v));
    }
    kandidat.push(app.data.join("packages/alpine-android/rootfs"));
    kandidat.push(app.root.join("alpine-android/rootfs"));
    kandidat.into_iter()
        .find(|r| r.join("usr/lib/droiduin/bin/droiduin").exists())
}
fn du_berjalan(app: &App) -> bool {
    let mut du = app.du.lock().unwrap();
    match du.child.as_mut() {
        Some(c) => match c.try_wait() {
            Ok(Some(_)) => { du.child = None; du.mulai = None; false }
            Ok(None) => true,
            Err(_) => false,
        },
        None => false,
    }
}
/* ---------- WSL2 untuk Droiduin di Windows ---------- */
fn wsl_exe() -> String {
    if let Ok(v) = std::env::var("ASTER_WSL_EXE") {
        if !v.trim().is_empty() { return v; }
    }
    if cfg!(windows) {
        if let Ok(root) = std::env::var("SystemRoot") {
            let p = format!("{root}\\System32\\wsl.exe");
            if Path::new(&p).is_file() { return p; }
        }
    }
    "wsl.exe".into()
}
fn dekode_output_windows(bytes: &[u8]) -> String {
    // wsl.exe sering mengeluarkan UTF-16LE (BOM atau NUL berselang).
    let nul = bytes.iter().filter(|b| **b == 0).count();
    if bytes.len() > 1 && nul * 4 > bytes.len() {
        let units: Vec<u16> = bytes.chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units)
            .trim_start_matches('\u{feff}').to_string();
    }
    String::from_utf8_lossy(bytes).trim_start_matches('\u{feff}').to_string()
}
fn jalankan_wsl(args: &[&str]) -> Result<(bool, String), String> {
    let mut cmd = Command::new(wsl_exe());
    cmd.args(args).stdin(Stdio::null())
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output()
        .map_err(|e| format!("{} tidak bisa dijalankan: {}", wsl_exe(), e))?;
    let mut teks = dekode_output_windows(&out.stdout);
    let err = dekode_output_windows(&out.stderr);
    if !err.trim().is_empty() {
        if !teks.trim().is_empty() { teks.push('\n'); }
        teks.push_str(err.trim());
    }
    Ok((out.status.success(), teks.trim().to_string()))
}
fn wsl_status() -> Value {
    // Cache 10 detik: status Droiduin dipolling shell, wsl.exe tidak
    // perlu dijalankan tiap poll.
    use std::sync::OnceLock;
    static CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((kapan, nilai)) = cache.lock().unwrap().clone() {
        if kapan.elapsed() < Duration::from_secs(10) { return nilai; }
    }
    let nilai = wsl_status_mentah();
    *cache.lock().unwrap() = Some((Instant::now(), nilai.clone()));
    nilai
}
fn wsl_status_mentah() -> Value {
    let platform = platform_host();
    if platform != "windows" && std::env::var("ASTER_WSL_EXE").is_err() {
        return json!({"wslTerdeteksi": false, "distro": [],
            "distroDefault": Value::Null, "versiDefault": Value::Null,
            "adaDistroWsl2": false,
            "langkahBerikutnya": "WSL hanya di Windows; di platform ini Droiduin jalan native di Linux atau lewat Tinydroid.",
            "detail": format!("platform host {platform}, bukan Windows")});
    }
    let status = jalankan_wsl(&["--status"]);
    let (terdeteksi, detail_status) = match &status {
        Ok((ok, teks)) => (*ok || teks.to_lowercase().contains("default"),
            teks.clone()),
        Err(e) => (false, e.clone()),
    };
    let mut distro: Vec<Value> = vec![];
    let mut detail_list = String::new();
    if terdeteksi {
        match jalankan_wsl(&["--list", "--verbose"]) {
            Ok((_, teks)) => {
                detail_list = teks.clone();
                for line in teks.lines() {
                    let bersih = line.trim().trim_start_matches('*').trim();
                    if bersih.is_empty()
                        || bersih.to_lowercase().starts_with("name") { continue; }
                    let bagian: Vec<&str> = bersih.split_whitespace().collect();
                    if bagian.len() >= 3 {
                        if let Ok(versi) = bagian[bagian.len() - 1].parse::<i64>() {
                            distro.push(json!({
                                "nama": bagian[..bagian.len() - 2].join(" "),
                                "keadaan": bagian[bagian.len() - 2],
                                "versi": versi,
                                "default": line.trim_start().starts_with('*')}));
                        }
                    }
                }
            }
            Err(e) => detail_list = e,
        }
    }
    let cari = |kunci: &str| detail_status.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(kunci) {
            Some(v.trim().to_string())
        } else { None }
    });
    let distro_default = cari("Default Distribution")
        .or_else(|| distro.iter().find(|d| d["default"] == json!(true))
            .and_then(|d| d["nama"].as_str().map(|s| s.to_string())));
    let versi_default = cari("Default Version")
        .and_then(|v| v.parse::<i64>().ok());
    let ada_wsl2 = distro.iter().any(|d| d["versi"].as_i64() == Some(2));
    let langkah = if !terdeteksi {
        "WSL belum terdeteksi. Jalankan POST /api/android/droiduin/wsl-setup dengan {\"setujuInstall\":true} untuk mencoba `wsl --install --no-distribution` (butuh hak admin dan mungkin restart Windows — AsterOS tidak me-restart paksa), atau pasang WSL2 manual dari Microsoft Store."
    } else if distro.is_empty() {
        "WSL terdeteksi tapi belum ada distro. Pasang distro Linux (mis. `wsl --install -d Ubuntu`) atau impor rootfs alpine-android sebagai distro WSL2, lalu jalankan Droiduin di dalamnya."
    } else if !ada_wsl2 {
        "Distro ada tetapi belum ada yang WSL2. Ubah dengan `wsl --set-version <distro> 2` (konversi bisa lama), lalu coba lagi."
    } else {
        "WSL2 + distro siap. Langkah berikut: impor rootfs alpine-android sebagai distro WSL2 (wsl --import) dan jalankan sesi Droiduin di dalamnya; backend Windows belum menjalankan Droiduin langsung di WSL."
    };
    json!({"wslTerdeteksi": terdeteksi, "distro": distro,
        "distroDefault": distro_default, "versiDefault": versi_default,
        "adaDistroWsl2": ada_wsl2, "langkahBerikutnya": langkah,
        "detail": detail_status, "detailDistro": detail_list})
}
fn wsl_setup(setuju_install: bool) -> Value {
    let sebelum = wsl_status();
    if platform_host() != "windows" && std::env::var("ASTER_WSL_EXE").is_err() {
        return json!({"ok": false, "aksi": "tidak-dijalankan",
            "error": "wsl-setup hanya untuk Windows",
            "wsl": sebelum});
    }
    if sebelum["adaDistroWsl2"] == json!(true) {
        return json!({"ok": true, "aksi": "sudah-siap", "wsl": sebelum,
            "langkahBerikutnya": sebelum["langkahBerikutnya"]});
    }
    if sebelum["wslTerdeteksi"] == json!(true) {
        // Persiapan aman tanpa admin/reboot: jadikan WSL2 default.
        let hasil = jalankan_wsl(&["--set-default-version", "2"]);
        let sesudah = wsl_status_mentah();
        return match hasil {
            Ok((ok, teks)) => json!({"ok": ok,
                "aksi": "wsl --set-default-version 2",
                "output": teks, "perluRestart": false, "wsl": sesudah,
                "langkahBerikutnya": sesudah["langkahBerikutnya"]}),
            Err(e) => json!({"ok": false,
                "aksi": "wsl --set-default-version 2", "error": e,
                "wsl": sesudah,
                "langkahBerikutnya": sesudah["langkahBerikutnya"]}),
        };
    }
    if !setuju_install {
        return json!({"ok": false, "aksi": "menunggu-persetujuan",
            "perluPersetujuan": true, "perluRestart": Value::Null,
            "error": "WSL belum terpasang; memasangnya butuh hak admin dan mungkin restart Windows, jadi tidak dijalankan tanpa persetujuan eksplisit {\"setujuInstall\":true}. AsterOS tidak akan me-restart paksa.",
            "wsl": sebelum,
            "langkahBerikutnya": sebelum["langkahBerikutnya"]});
    }
    match jalankan_wsl(&["--install", "--no-distribution"]) {
        Ok((ok, teks)) => {
            let sesudah = wsl_status_mentah();
            let rendah = teks.to_lowercase();
            let perlu_restart = rendah.contains("restart")
                || rendah.contains("reboot")
                || sesudah["wslTerdeteksi"] != json!(true);
            json!({"ok": ok, "aksi": "wsl --install --no-distribution",
                "output": teks, "perluRestart": perlu_restart,
                "catatan": "Bila Windows meminta restart, restart manual oleh user; AsterOS tidak me-restart paksa. Setelah restart, cek lagi status Droiduin/WSL.",
                "wsl": sesudah,
                "langkahBerikutnya": sesudah["langkahBerikutnya"]})
        }
        Err(e) => json!({"ok": false,
            "aksi": "wsl --install --no-distribution", "error": e,
            "perluRestart": Value::Null, "wsl": wsl_status_mentah(),
            "langkahBerikutnya": "Jalankan PowerShell sebagai admin lalu `wsl --install --no-distribution`, restart Windows manual bila diminta, kemudian cek status lagi."}),
    }
}
fn du_status(app: &App) -> Value {
    let rootfs = du_rootfs(app);
    let berjalan = du_berjalan(app);
    let du = app.du.lock().unwrap();
    let log: Vec<String> = du.log.lock().unwrap().iter().rev().take(30)
        .cloned().collect::<Vec<_>>().into_iter().rev().collect();
    let frame = rootfs.as_ref().map(|r| r.join("run/asteros/frame.jpg"));
    let frame_ada = frame.as_ref().map(|f| f.exists()).unwrap_or(false);
    let frame_ukuran = frame.as_ref()
        .and_then(|f| std::fs::metadata(f).ok()).map(|m| m.len()).unwrap_or(0);
    let fps = {
        let ft = du.frame_terakhir.lock().unwrap();
        let dt = ft.1.elapsed().as_secs_f64();
        if ft.2 > 1 && dt > 0.0 { (ft.2 as f64 / dt * 10.0).round() / 10.0 } else { 0.0 }
    };
    let wsl = wsl_status();
    json!({
        "mesin": "Droiduin", "api": 35, "android": "15",
        "wslTerdeteksi": wsl["wslTerdeteksi"],
        "distro": wsl["distro"],
        "langkahBerikutnya": wsl["langkahBerikutnya"],
        "wsl": wsl,
        "lisensi": "Apache-2.0 (Droiduin)",
        "platformHost": platform_host(),
        "didukung": cfg!(target_os = "linux"),
        "terpasang": rootfs.is_some(),
        "rootfs": rootfs.as_ref().map(|r| r.display().to_string()),
        "berjalan": berjalan,
        "paket": du.paket, "lebar": du.lebar, "tinggi": du.tinggi,
        "frameAda": frame_ada, "frameUkuran": frame_ukuran,
        "frameFpsTerukur": fps,
        "log": log,
        "catatan": if !cfg!(target_os = "linux") {
            "alpine-android butuh host Linux x86_64 (di Windows lewat WSL2/container Linux; HP ARM tidak bisa). Jalur Android di platform ini tetap Tinydroid."
        } else if rootfs.is_none() {
            "Paket alpine-android belum terpasang. Pasang paket opsionalnya (rootfs Alpine+Droiduin) ke data/packages/alpine-android, atau set ASTER_ALPINE_ANDROID ke folder rootfs."
        } else if berjalan {
            "Sesi Droiduin berjalan; frame diteruskan ke jendela AsterOS."
        } else {
            "Rootfs alpine-android terdeteksi; pilih APK lalu Jalankan."
        }})
}
fn du_mount(rootfs: &Path) {
    // /proc + /dev/shm + device dasar; butuh root/capability di host Linux.
    // Kegagalan tidak fatal di sini: sesi akan melaporkan error aslinya.
    let _ = std::fs::create_dir_all(rootfs.join("proc"));
    let _ = std::fs::create_dir_all(rootfs.join("dev/shm"));
    let jalan = |args: &[&str]| {
        let _ = Command::new("mount").args(args)
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
    };
    jalan(&["-t", "proc", "proc", &rootfs.join("proc").display().to_string()]);
    for d in ["null", "zero", "full", "random", "urandom", "tty"] {
        let target = rootfs.join("dev").join(d);
        let _ = std::fs::File::create(&target);
        jalan(&["--bind", &format!("/dev/{}", d), &target.display().to_string()]);
    }
    jalan(&["-t", "tmpfs", "tmpfs", &rootfs.join("dev/shm").display().to_string()]);
}
fn du_start(app: &App, apk_nama: &str, paket: &str, lebar: i64, tinggi: i64) -> Value {
    if !cfg!(target_os = "linux") {
        return json!({"ok": false, "error":
            "alpine-android butuh host Linux x86_64 (Windows: WSL2/container).",
            "droiduin": du_status(app)});
    }
    let Some(rootfs) = du_rootfs(app) else {
        return json!({"ok": false, "error":
            "paket alpine-android belum terpasang (rootfs tidak ditemukan)",
            "droiduin": du_status(app)});
    };
    if du_berjalan(app) {
        return json!({"ok": true, "sudahJalan": true, "droiduin": du_status(app)});
    }
    // Salin skrip sesi terbaru ke rootfs (backend boleh lebih baru dari paket).
    for nama in ["session.sh", "input-dispatch.sh"] {
        let src = app.root.join("alpine-android/scripts").join(nama);
        if src.exists() {
            let dst = rootfs.join("opt/asteros-android").join(nama);
            let _ = std::fs::create_dir_all(dst.parent().unwrap());
            let _ = std::fs::copy(&src, &dst);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dst,
                    std::fs::Permissions::from_mode(0o755));
            }
        }
    }
    let target = if !apk_nama.is_empty() {
        let nama = apk_nama.rsplit(['\\', '/']).next().unwrap_or("");
        if !nama.to_lowercase().ends_with(".apk") {
            return json!({"ok": false, "error": "nama APK tidak valid"});
        }
        let src = app.data.join("APK").join(nama);
        if !src.exists() {
            return json!({"ok": false, "error":
                format!("berkas APK tidak ada di data/APK: {}", nama)});
        }
        let _ = std::fs::create_dir_all(rootfs.join("tmp"));
        if let Err(e) = std::fs::copy(&src, rootfs.join("tmp/aster.apk")) {
            return json!({"ok": false, "error": format!("gagal menyalin APK: {}", e)});
        }
        "/tmp/aster.apk".to_string()
    } else if valid_package_id(paket) {
        paket.to_string()
    } else {
        return json!({"ok": false, "error": "isi nama APK di antrean atau packageId"});
    };
    du_mount(&rootfs);
    let lebar = lebar.clamp(240, 2560);
    let tinggi = tinggi.clamp(240, 2560);
    let mut cmd = Command::new("chroot");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // stop membunuh seluruh grup (cage+droiduin+grim)
    }
    cmd.arg(&rootfs)
        .arg("/opt/asteros-android/session.sh")
        .arg(&target)
        .arg(format!("{}x{}", lebar, tinggi))
        .env("FRAME_INTERVAL", "0.08")
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    match cmd.spawn() {
        Ok(mut child) => {
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            for aliran in [child.stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>),
                           child.stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>)] {
                if let Some(r) = aliran {
                    let log2 = log.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(r).lines().map_while(Result::ok) {
                            let mut v = log2.lock().unwrap();
                            v.push(line);
                            if v.len() > 200 { v.drain(0..100); }
                        }
                    });
                }
            }
            {
                let mut du = app.du.lock().unwrap();
                du.child = Some(child);
                du.log = log;
                du.paket = if paket.is_empty() { apk_nama.to_string() } else { paket.to_string() };
                du.lebar = lebar; du.tinggi = tinggi;
                du.mulai = Some(Instant::now());
                *du.frame_terakhir.lock().unwrap() = (0, Instant::now(), 0);
            }
            // Tunggu frame pertama (install DEX bisa lama) maks 90 dtk.
            let frame = rootfs.join("run/asteros/frame.jpg");
            let batas = Instant::now() + Duration::from_secs(90);
            loop {
                if frame.exists()
                    && std::fs::metadata(&frame).map(|m| m.len()).unwrap_or(0) > 4000 {
                    break;
                }
                if !du_berjalan(app) || Instant::now() > batas { break; }
                std::thread::sleep(Duration::from_millis(500));
            }
            let jalan = du_berjalan(app);
            json!({"ok": jalan,
                "error": if jalan { Value::Null } else {
                    json!("sesi Droiduin berhenti sebelum frame pertama; lihat log") },
                "droiduin": du_status(app)})
        }
        Err(e) => json!({"ok": false,
            "error": format!("gagal menjalankan chroot sesi: {} (butuh root/capability di host Linux)", e),
            "droiduin": du_status(app)}),
    }
}
fn du_input(app: &App, b: &Value) -> R<Value> {
    let Some(rootfs) = du_rootfs(app) else {
        return err(404, "paket alpine-android belum terpasang");
    };
    if !du_berjalan(app) { return err(409, "sesi Droiduin belum jalan"); }
    let jenis = b["jenis"].as_str().unwrap_or("");
    let baris = match jenis {
        "tap" | "move" => {
            let x = b["x"].as_i64().unwrap_or(-1);
            let y = b["y"].as_i64().unwrap_or(-1);
            let (w, h) = { let du = app.du.lock().unwrap(); (du.lebar, du.tinggi) };
            if x < 0 || y < 0 || x >= w || y >= h {
                return err(400, "koordinat di luar layar Android");
            }
            format!("{} {} {}", jenis, x, y)
        }
        "swipe" => {
            let g = |k: &str| b[k].as_i64().unwrap_or(-1);
            format!("swipe {} {} {} {} {}", g("x1"), g("y1"), g("x2"), g("y2"),
                b["ms"].as_i64().unwrap_or(300).clamp(50, 3000))
        }
        "key" => {
            let k = b["key"].as_str().unwrap_or("");
            if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return err(400, "nama tombol tidak valid");
            }
            format!("key {}", k)
        }
        "type" => {
            let t = b["teks"].as_str().unwrap_or("");
            if t.is_empty() || t.len() > 500 || t.contains(['\n', '\r']) {
                return err(400, "teks tidak valid");
            }
            format!("type {}", t)
        }
        "resize" => {
            let w = b["lebar"].as_i64().unwrap_or(0).clamp(240, 2560);
            let h = b["tinggi"].as_i64().unwrap_or(0).clamp(240, 2560);
            let mut du = app.du.lock().unwrap();
            du.lebar = w; du.tinggi = h;
            format!("resize {} {}", w, h)
        }
        _ => return err(400, "jenis input tidak dikenal"),
    };
    let fifo = rootfs.join("run/asteros/input");
    // FIFO: buka nonblocking agar backend tidak menggantung bila sesi mati.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true)
            .custom_flags(libc::O_NONBLOCK).open(&fifo)
            .map_err(|e| ApiErr(502, format!("FIFO input tidak bisa dibuka: {}", e)))?;
        writeln!(f, "{}", baris)
            .map_err(|e| ApiErr(502, format!("gagal menulis input: {}", e)))?;
    }
    #[cfg(not(unix))]
    { return err(501, "input Droiduin hanya di host Linux"); }
    Ok(json!({"ok": true, "perintah": baris}))
}
fn du_frame(app: &App) -> R<Resp> {
    let Some(rootfs) = du_rootfs(app) else {
        return err(404, "paket alpine-android belum terpasang");
    };
    let frame = rootfs.join("run/asteros/frame.jpg");
    let buf = std::fs::read(&frame)
        .map_err(|_| ApiErr(404, "frame Android belum ada".into()))?;
    if buf.len() < 100 { return err(404, "frame Android belum siap"); }
    {
        let du = app.du.lock().unwrap();
        let mut ft = du.frame_terakhir.lock().unwrap();
        ft.2 += 1;
        if ft.1.elapsed() > Duration::from_secs(10) {
            *ft = (0, Instant::now(), 1);
        }
    }
    Ok((200, "image/jpeg".into(), buf,
        vec![("Cache-Control".into(), "no-store".into())]))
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
            "ok": true, "app": "asteros-backend", "versi": versi_saat_ini(),
            "platform": platform_host(), "port": app.port,
            "sidecarPort": sidecar_port_aktif(app),
            "sidecarBerjalan": sidecar_running(app),
            "pid": std::process::id(),
            "tinydroidVersiBundel": TD_VERSI, "tinydroidLisensi": TD_LISENSI}))),
        ("GET", "/api/downloads") => {
            let mut jobs = app.jobs.lock().unwrap();
            let list: Vec<Value> = jobs.iter_mut().map(|j| job_json(j)).collect();
            Ok(json_resp(200, json!({"jobs": list})))
        }
        ("GET", "/api/apps/installed") =>
            Ok(json_resp(200, json!({"apps": installed_apps(app)}))),
        ("GET", "/api/apps/icon") => {
            // Ikon asli hasil ekstrak APK (data/icons/<id>.png|webp|jpg).
            let id = req.q("id");
            if id.is_empty() || !id.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                || id.contains("..") {
                return err(400, "id ikon tidak valid");
            }
            let mut hasil = None;
            for (ext, mime) in [("png", "image/png"), ("webp", "image/webp"),
                                ("jpg", "image/jpeg")] {
                let path = app.data.join("icons").join(format!("{}.{}", id, ext));
                if let Ok(buf) = std::fs::read(&path) {
                    hasil = Some((200, mime.to_string(), buf,
                        vec![("Cache-Control".to_string(),
                              "public, max-age=86400".to_string())]));
                    break;
                }
            }
            match hasil {
                Some(r) => Ok(r),
                None => err(404, "ikon tidak ditemukan"),
            }
        }
        ("GET", "/api/update/check") =>
            Ok(json_resp(200, update_check(app, req.q("force") == "1"))),
        ("GET", "/api/update/delta/check") => match delta_check(app) {
            Ok(v) => Ok(json_resp(200, v)),
            Err(e) => Ok(json_resp(502, json!({"ok": false, "error": e,
                "versiSekarang": versi_saat_ini(), "versiBaru": Value::Null,
                "adaUpdate": false, "komponen": [],
                "totalUnduh": 0, "totalSemua": 0}))),
        },
        ("GET", "/api/update/delta/status") =>
            Ok(json_resp(200, delta_status(app))),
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
        ("GET", "/api/android/droiduin/status") =>
            Ok(json_resp(200, du_status(app))),
        ("GET", "/api/android/droiduin/frame") => du_frame(app),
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
                "droiduin": du_status(app),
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
        ("POST", "/api/update/delta/apply") => {
            let (code, r) = delta_apply(app);
            Ok(json_resp(code, r))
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
        ("POST", "/api/android/droiduin/wsl-setup") => {
            let b = req.json().unwrap_or(json!({}));
            let r = wsl_setup(b["setujuInstall"].as_bool().unwrap_or(false));
            Ok(json_resp(if r["ok"] == json!(true) { 200 } else { 409 }, r))
        }
        ("POST", "/api/android/droiduin/start") => {
            let b = req.json().unwrap_or(json!({}));
            let r = du_start(app,
                b["nama"].as_str().unwrap_or(""),
                b["packageId"].as_str().unwrap_or(""),
                b["lebar"].as_i64().unwrap_or(540),
                b["tinggi"].as_i64().unwrap_or(960));
            Ok(json_resp(if r["ok"] == json!(true) { 200 } else { 502 }, r))
        }
        ("POST", "/api/android/droiduin/stop") => {
            let mut du = app.du.lock().unwrap();
            if let Some(mut c) = du.child.take() {
                #[cfg(unix)]
                unsafe { libc::kill(-(c.id() as i32), libc::SIGTERM); }
                std::thread::sleep(Duration::from_millis(400));
                #[cfg(unix)]
                unsafe { libc::kill(-(c.id() as i32), libc::SIGKILL); }
                let _ = c.kill();
            }
            du.mulai = None;
            drop(du);
            Ok(json_resp(200, json!({"ok": true, "droiduin": du_status(app)})))
        }
        ("POST", "/api/android/droiduin/input") => {
            let b = req.json()?;
            Ok(json_resp(200, du_input(app, &b)?))
        }
        ("POST", "/api/android/tinydroid/install") => {
            let (code, r) = install_tinydroid(app);
            Ok(json_resp(code, r))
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
            let meta = apkmeta::apk_meta_buf(&req.body);
            let package_id = meta.package_id.clone();
            let label = label_terbaik(&meta, "", &package_id, &nama);
            let id_app = if package_id.is_empty() { stem_berkas(&nama) }
                else { package_id.clone() };
            let ikon = simpan_ikon_apk(app, &id_app, &meta);
            let mut qentry = json!({"nama": nama, "label": label,
                "ukuran": req.body.len(), "sumber": "sideload",
                "versi": meta.versi,
                "status": "antre — siap dipasang ke Tinydroid", "info": info,
                "ditambah": iso_now()});
            if !package_id.is_empty() { qentry["packageId"] = json!(package_id); }
            let antrean = queue_add(app, qentry);
            register_app(app, json!({
                "id": id_app, "nama": label, "label": label,
                "jenis": "android",
                "packageId": if package_id.is_empty() { Value::Null }
                    else { json!(package_id) },
                "versi": meta.versi,
                "ukuran": req.body.len(), "ikon": ikon,
                "status": "antre — siap dipasang ke Tinydroid",
                "sumber": "sideload", "berkas": format!("APK/{}", nama),
                "url": "", "labelDicek": true,
                "metaApkUkuran": req.body.len(), "ditambah": iso_now()}));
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
        202 => "Accepted", 409 => "Conflict", 413 => "Payload Too Large",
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
    // Host (Tauri/Android) menyetel PORT eksplisit dan mengelola fallback
    // sendiri; jalan manual tanpa PORT: coba 8787..=8796 supaya backend
    // tetap on walau 8787 diduduki aplikasi lain.
    let port_env: Option<u16> = std::env::var("PORT").ok()
        .and_then(|v| v.parse().ok());
    let sidecar_port: u16 = std::env::var("ASTER_NODE_PORT").ok()
        .and_then(|v| v.parse().ok()).unwrap_or(18787);
    let os_awal = sanitize_os(&read_json_file(&data.join("os-settings.json"), json!({})));
    let ram_awal = os_awal["linux"]["ramMiB"].as_i64().unwrap_or(256);
    let mode_awal = os_awal["linux"]["ramMode"].as_str().unwrap_or("manual").to_string();
    let (listener, port) = {
        let kandidat: Vec<u16> = match port_env {
            Some(p) => vec![p],
            None => (8787..=8796).collect(),
        };
        let mut hasil = None;
        let mut terakhir = String::new();
        for p in kandidat {
            match TcpListener::bind(("127.0.0.1", p)) {
                Ok(l) => { hasil = Some((l, p)); break; }
                Err(e) => terakhir = format!("bind 127.0.0.1:{} gagal: {}", p, e),
            }
        }
        hasil.unwrap_or_else(|| panic!("{}", terakhir))
    };
    let app = Arc::new(App {
        root, data, port, sidecar_base_port: sidecar_port,
        sidecar_port: Mutex::new(sidecar_port),
        sidecar: Mutex::new(None),
        sidecar_eksternal: Mutex::new(false),
        sidecar_lock: Mutex::new(()),
        delta: Mutex::new(DeltaState::default()),
        td: Mutex::new(TdState {
            child: None,
            log: Arc::new(Mutex::new(vec![])),
            last: Value::Null,
        }),
        du: Mutex::new(DuState { child: None,
            log: Arc::new(Mutex::new(vec![])), paket: String::new(),
            lebar: 540, tinggi: 960, mulai: None,
            frame_terakhir: Mutex::new((0, Instant::now(), 0)) }),
        ram_cache: Mutex::new((ram_awal, mode_awal)),
        containers_cache: Mutex::new(None),
        jobs: Mutex::new(vec![]),
        registry_lock: Mutex::new(()),
        td_extract_lock: Mutex::new(()),
        mulai: Instant::now(),
    });
    ensure_data(&app);
    // Komponen backend update delta yang di-stage diterapkan sekarang,
    // sebelum listen (biner lama sudah tidak melayani permintaan).
    terapkan_update_pending(&app);
    // Tinydroid dari payload lokal diekstrak di latar saat start supaya
    // status pertama sudah terdeteksi tanpa unduh.
    {
        let app2 = app.clone();
        std::thread::spawn(move || {
            match find_tinydroid(&app2) {
                Some(b) => println!("Tinydroid terdeteksi: {}", b.display()),
                None => eprintln!("Tinydroid belum terdeteksi (cek payload/status)"),
            }
        });
    }
    // Hangatkan ekstrak runtime Linux di latar supaya klik Terminal
    // pertama tidak menunggu ekstrak payload; kegagalan dicatat dan
    // dilaporkan jujur saat terminal dipakai (ensure_sidecar).
    {
        let app2 = app.clone();
        std::thread::spawn(move || {
            match ensure_linux_runtime(&app2) {
                Ok(d) => println!("runtime Linux terminal siap: {}", d.display()),
                Err(e) => eprintln!("runtime Linux terminal belum siap: {e}"),
            }
        });
    }
    // Berkas port: host/shell/manual bisa menemukan backend yang benar
    // (identitas + port + pid), bukan menebak 8787.
    write_json_file(&app.data.join("backend-port.json"), &json!({
        "app": "asteros-backend", "versi": versi_saat_ini(),
        "platform": platform_host(), "port": port,
        "pid": std::process::id(), "mulaiPada": iso_now()}));
    println!("AsterOS backend Rust: http://127.0.0.1:{}/  (COOP/COEP, terminal asli via sidecar Node lazy, data persisten)", port);
    for stream in listener.incoming() {
        if let Ok(s) = stream {
            let app2 = app.clone();
            std::thread::spawn(move || handle_conn(app2, s));
        }
    }
}
