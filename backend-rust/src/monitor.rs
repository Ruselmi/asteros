//! Monitor live native Rust: CPU delta /proc/stat, RAM /proc/meminfo,
//! jaringan delta /proc/net/dev, disk statvfs, baterai/suhu sysfs,
//! proses /proc. Sumber tidak ada -> null + tersedia:false, tidak dikarang.
//! Skema sama dengan backend/monitor-live.mjs (paritas Node).
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn r1(x: f64) -> Value { json!((x * 10.0).round() / 10.0) }
fn mib(b: Option<u64>) -> Value {
    match b { Some(v) => json!((v as f64 / 1048576.0).round() as i64), None => Value::Null }
}
fn read(p: &Path) -> Option<String> { std::fs::read_to_string(p).ok() }

#[derive(Clone)]
struct Cpu { total: u64, idle: u64, per: Vec<(u64, u64)> }
fn parse_stat(text: &str) -> Option<Cpu> {
    let mut agg = None; let mut per = vec![];
    for line in text.lines() {
        if !line.starts_with("cpu") { continue; }
        let mut it = line.split_whitespace();
        let name = it.next()?;
        let v: Vec<u64> = it.map(|x| x.parse().unwrap_or(0)).collect();
        if v.len() < 5 { continue; }
        let total: u64 = v.iter().sum();
        let idle = v[3] + v[4];
        if name == "cpu" { agg = Some((total, idle)); }
        else if name[3..].chars().all(|c| c.is_ascii_digit()) { per.push((total, idle)); }
    }
    agg.map(|(total, idle)| Cpu { total, idle, per })
}
fn cpu_pct(prev: Option<(u64, u64)>, cur: Option<(u64, u64)>) -> Value {
    if let (Some((pt, pi)), Some((ct, ci))) = (prev, cur) {
        if ct > pt {
            let p = 100.0 * (1.0 - (ci - pi) as f64 / (ct - pt) as f64);
            return r1(p.clamp(0.0, 100.0));
        }
    }
    Value::Null
}
fn parse_meminfo(text: &str) -> Option<Value> {
    let mut m: HashMap<String, u64> = HashMap::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(v)) = (it.next(), it.next()) {
            if let Ok(n) = v.parse::<u64>() { m.insert(k.trim_end_matches(':').into(), n * 1024); }
        }
    }
    let total = *m.get("MemTotal")?;
    let tersedia = m.get("MemAvailable").or_else(|| m.get("MemFree")).copied();
    let terpakai = tersedia.map(|t| total.saturating_sub(t));
    Some(json!({
        "totalMiB": mib(Some(total)), "tersediaMiB": mib(tersedia),
        "bebasMiB": mib(m.get("MemFree").copied()),
        "terpakaiMiB": mib(terpakai),
        "persenTerpakai": terpakai.map(|t| r1(100.0 * t as f64 / total as f64))
            .unwrap_or(Value::Null),
        "buffersMiB": mib(m.get("Buffers").copied()),
        "cachedMiB": mib(m.get("Cached").copied()),
        "swapTotalMiB": mib(m.get("SwapTotal").copied()),
        "swapBebasMiB": mib(m.get("SwapFree").copied()),
        "swapTerpakaiMiB": match (m.get("SwapTotal"), m.get("SwapFree")) {
            (Some(t), Some(f)) => mib(Some(t.saturating_sub(*f))), _ => Value::Null },
    }))
}
fn parse_netdev(text: &str) -> Vec<(String, u64, u64)> {
    let mut out = vec![];
    for line in text.lines().skip(2) {
        if let Some((nama, rest)) = line.split_once(':') {
            let v: Vec<u64> = rest.split_whitespace()
                .map(|x| x.parse().unwrap_or(0)).collect();
            if v.len() >= 9 { out.push((nama.trim().into(), v[0], v[8])); }
        }
    }
    out
}
#[derive(Clone)]
struct ProcInfo { pid: u32, nama: String, state: String, ticks: u64, rss_mib: Option<f64>, cmdline: String }
fn sample_procs() -> Option<Vec<ProcInfo>> {
    let rd = std::fs::read_dir("/proc").ok()?;
    let mut out = vec![];
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let pid: u32 = match name.parse() { Ok(p) => p, Err(_) => continue };
        let stat = match read(&e.path().join("stat")) { Some(s) => s, None => continue };
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else { continue };
        let nama = stat[open + 1..close].to_string();
        let f: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        if f.len() < 13 { continue; }
        let ticks = f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
        let rss = read(&e.path().join("status")).and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<f64>().ok()).map(|kb| (kb / 102.4).round() / 10.0)
        });
        let cmdline = read(&e.path().join("cmdline")).unwrap_or_default()
            .replace('\0', " ").trim().chars().take(220).collect();
        out.push(ProcInfo { pid, nama, state: f[0].into(), ticks, rss_mib: rss, cmdline });
    }
    Some(out)
}
struct Sample {
    t: Instant, cpu: Option<Cpu>, ram: Option<Value>,
    net: Option<Vec<(String, u64, u64)>>, uptime: Option<u64>,
    procs: Option<Vec<ProcInfo>>,
    diskstats: Option<Vec<(String, u64, u64)>>,
}
fn parse_diskstats(text: &str) -> Vec<(String, u64, u64)> {
    let mut out = vec![];
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 { continue; }
        let nama = f[2];
        if nama.starts_with("loop") || nama.starts_with("ram") || nama.starts_with("zram") { continue; }
        out.push((nama.into(), f[5].parse().unwrap_or(0), f[9].parse().unwrap_or(0)));
    }
    out
}
fn sample() -> Sample {
    Sample {
        t: Instant::now(),
        cpu: read(Path::new("/proc/stat")).and_then(|t| parse_stat(&t)),
        ram: read(Path::new("/proc/meminfo")).and_then(|t| parse_meminfo(&t)),
        net: read(Path::new("/proc/net/dev")).map(|t| parse_netdev(&t)),
        uptime: read(Path::new("/proc/uptime"))
            .and_then(|t| t.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()))
            .map(|x| x.round() as u64),
        procs: sample_procs(),
        diskstats: read(Path::new("/proc/diskstats")).map(|t| parse_diskstats(&t)),
    }
}
fn prev_slot() -> &'static Mutex<Option<Sample>> {
    static SLOT: OnceLock<Mutex<Option<Sample>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}
fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let ft = e.file_type().ok();
            if ft.map(|t| t.is_dir()).unwrap_or(false) { total += dir_size(&e.path()); }
            else if ft.map(|t| t.is_file()).unwrap_or(false) {
                if let Ok(m) = e.metadata() { total += m.len(); }
            }
        }
    }
    total
}
fn storage_slot() -> &'static Mutex<Option<(Instant, Value)>> {
    static SLOT: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}
fn penyimpanan(data: &Path) -> Value {
    {
        let g = storage_slot().lock().unwrap();
        if let Some((t, v)) = &*g {
            if t.elapsed() < Duration::from_secs(10) { return v.clone(); }
        }
    }
    let mut folder = vec![]; let mut total_folder = 0u64;
    for nama in ["Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video"] {
        let ukuran = dir_size(&data.join(nama));
        total_folder += ukuran;
        folder.push(json!({"nama": nama, "ukuran": ukuran}));
    }
    let v = json!({"folder": folder, "totalFolderByte": total_folder,
        "cacheApkByte": dir_size(&data.join(".apk-cache")),
        "dataByte": dir_size(data)});
    *storage_slot().lock().unwrap() = Some((Instant::now(), v.clone()));
    v
}
fn disk_info(data: &Path) -> Value {
    #[cfg(unix)]
    unsafe {
        let c = std::ffi::CString::new(data.to_string_lossy().as_bytes()).unwrap();
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) == 0 {
            let bs = st.f_frsize as u64;
            let total = st.f_blocks as u64 * bs;
            let bebas = st.f_bfree as u64 * bs;
            let tersedia = st.f_bavail as u64 * bs;
            let terpakai = total.saturating_sub(bebas);
            return json!({"tersedia": true, "path": "data/",
                "totalByte": total, "bebasByte": bebas, "tersediaByte": tersedia,
                "terpakaiByte": terpakai,
                "persenTerpakai": if total > 0 { r1(100.0 * terpakai as f64 / total as f64) }
                    else { Value::Null }});
        }
    }
    json!({"tersedia": false, "path": "data/", "totalByte": Value::Null,
        "bebasByte": Value::Null, "tersediaByte": Value::Null,
        "terpakaiByte": Value::Null, "persenTerpakai": Value::Null,
        "catatan": "statvfs tidak tersedia di platform ini"})
}
fn baterai() -> Value {
    if let Ok(rd) = std::fs::read_dir("/sys/class/power_supply") {
        for e in rd.flatten() {
            let base = e.path();
            let ty = read(&base.join("type")).unwrap_or_default();
            if ty.trim() == "Battery" {
                if let Some(cap) = read(&base.join("capacity"))
                    .and_then(|t| t.trim().parse::<i64>().ok()) {
                    let status = read(&base.join("status"))
                        .map(|t| t.trim().to_string()).unwrap_or_default();
                    return json!({"tersedia": true,
                        "nama": e.file_name().to_string_lossy(),
                        "persen": cap, "status": status,
                        "mengisi": status.eq_ignore_ascii_case("Charging"),
                        "sumber": "sysfs /sys/class/power_supply"});
                }
            }
        }
    }
    json!({"tersedia": false, "nama": Value::Null, "persen": Value::Null,
        "status": Value::Null, "mengisi": Value::Null, "sumber": Value::Null,
        "catatan": "tidak ada baterai di sysfs host (VM/desktop); shell memakai Battery API browser bila ada"})
}
fn suhu() -> Value {
    let mut sensor = vec![];
    if let Ok(rd) = std::fs::read_dir("/sys/class/thermal") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !n.starts_with("thermal_zone") { continue; }
            if let Some(v) = read(&e.path().join("temp"))
                .and_then(|t| t.trim().parse::<f64>().ok()) {
                if v != 0.0 {
                    let nama = read(&e.path().join("type"))
                        .map(|t| t.trim().to_string()).unwrap_or(n);
                    sensor.push(json!({"nama": nama, "celsius": r1(v / 1000.0)}));
                }
            }
        }
    }
    if sensor.is_empty() {
        if let Ok(rd) = std::fs::read_dir("/sys/class/hwmon") {
            for e in rd.flatten() {
                if let Ok(files) = std::fs::read_dir(e.path()) {
                    for f in files.flatten() {
                        let n = f.file_name().to_string_lossy().into_owned();
                        if !(n.starts_with("temp") && n.ends_with("_input")) { continue; }
                        if let Some(v) = read(&f.path())
                            .and_then(|t| t.trim().parse::<f64>().ok()) {
                            if v != 0.0 {
                                let label = read(&e.path().join(
                                    n.replace("_input", "_label")))
                                    .map(|t| t.trim().to_string())
                                    .unwrap_or_else(|| n.clone());
                                sensor.push(json!({"nama": label, "celsius": r1(v / 1000.0)}));
                            }
                        }
                    }
                }
            }
        }
    }
    let maks = sensor.iter().filter_map(|s| s["celsius"].as_f64())
        .fold(None::<f64>, |a, b| Some(a.map_or(b, |x: f64| x.max(b))));
    json!({"tersedia": !sensor.is_empty(), "sensor": sensor,
        "maksCelsius": maks.map(r1).unwrap_or(Value::Null),
        "catatan": if maks.is_some() { "sysfs thermal/hwmon" }
            else { "sensor suhu tidak tersedia di host ini (VM) — tidak dikarang" }})
}


fn gpu_info() -> Value {
    use std::sync::OnceLock as OL;
    static CACHE: OL<Mutex<Option<(Instant, Value)>>> = OL::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    {
        let g = cache.lock().unwrap();
        if let Some((t, v)) = &*g {
            if t.elapsed() < Duration::from_secs(2) { return v.clone(); }
        }
    }
    let mut v: Option<Value> = None;
    // NVIDIA asli (RTX 3050 laptop Rayhan): nvidia-smi di Linux & Windows.
    if let Ok(out) = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
               "--format=csv,noheader,nounits"])
        .output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let daftar: Vec<Value> = text.lines().filter(|l| !l.trim().is_empty())
                .map(|line| {
                    let f: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
                    let num = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok());
                    let (used, total) = (num(2), num(3));
                    json!({"nama": f.first().copied().unwrap_or(""),
                        "utilPersen": num(1).map(r1).unwrap_or(Value::Null),
                        "vramTerpakaiMiB": used.map(|x| json!(x.round() as i64)).unwrap_or(Value::Null),
                        "vramTotalMiB": total.map(|x| json!(x.round() as i64)).unwrap_or(Value::Null),
                        "vramPersen": match (used, total) {
                            (Some(u), Some(t)) if t > 0.0 => r1(100.0 * u / t),
                            _ => Value::Null },
                        "suhuCelsius": num(4).map(r1).unwrap_or(Value::Null),
                        "dayaWatt": num(5).map(r1).unwrap_or(Value::Null)})
                }).collect();
            if !daftar.is_empty() {
                v = Some(json!({"tersedia": true, "daftar": daftar, "sumber": "nvidia-smi"}));
            }
        }
    }
    if v.is_none() {
        // DRM sysfs AMD/Intel Linux; VRAM hanya bila driver mengekspos.
        let mut daftar = vec![];
        if let Ok(rd) = std::fs::read_dir("/sys/class/drm") {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if !(n.starts_with("card") && n[4..].chars().all(|c| c.is_ascii_digit())) { continue; }
                let dev = e.path().join("device");
                let vendor = read(&dev.join("vendor")).unwrap_or_default();
                if vendor.trim().is_empty() { continue; }
                let vt = read(&dev.join("mem_info_vram_total"))
                    .and_then(|t| t.trim().parse::<u64>().ok());
                let vu = read(&dev.join("mem_info_vram_used"))
                    .and_then(|t| t.trim().parse::<u64>().ok());
                let busy = read(&dev.join("gpu_busy_percent"))
                    .and_then(|t| t.trim().parse::<f64>().ok());
                daftar.push(json!({"nama": format!("{} vendor {}", n, vendor.trim()),
                    "utilPersen": busy.map(r1).unwrap_or(Value::Null),
                    "vramTerpakaiMiB": mib(vu), "vramTotalMiB": mib(vt),
                    "vramPersen": match (vu, vt) {
                        (Some(u), Some(t)) if t > 0 => r1(100.0 * u as f64 / t as f64),
                        _ => Value::Null },
                    "suhuCelsius": Value::Null, "dayaWatt": Value::Null}));
            }
        }
        if !daftar.is_empty() {
            v = Some(json!({"tersedia": true, "daftar": daftar, "sumber": "sysfs /sys/class/drm"}));
        }
    }
    let v = v.unwrap_or_else(|| json!({"tersedia": false, "daftar": [], "sumber": Value::Null,
        "catatan": "GPU/VRAM tidak tersedia dari host ini (VM tanpa GPU; di laptop NVIDIA terbaca lewat nvidia-smi) — tidak dikarang"}));
    *cache.lock().unwrap() = Some((Instant::now(), v.clone()));
    v
}
fn disk_io(prev: &Sample, cur: &Sample, dt: f64) -> Value {
    match &cur.diskstats {
        None => json!({"tersedia": false, "perangkat": [],
            "totalBacaPerDetik": Value::Null, "totalTulisPerDetik": Value::Null,
            "catatan": "/proc/diskstats tidak tersedia di platform ini"}),
        Some(list) => {
            let pm: HashMap<&str, (u64, u64)> = prev.diskstats.as_ref()
                .map(|l| l.iter().map(|(n, r, w)| (n.as_str(), (*r, *w))).collect())
                .unwrap_or_default();
            let (mut tr, mut tw, mut ada) = (0f64, 0f64, false);
            let perangkat: Vec<Value> = list.iter().map(|(nama, rb, wb)| {
                let rate = pm.get(nama.as_str()).filter(|_| dt > 0.0).map(|(pr, pw)| (
                    rb.saturating_sub(*pr) as f64 * 512.0 / dt,
                    wb.saturating_sub(*pw) as f64 * 512.0 / dt));
                let utuh = !nama.chars().last().map(|c| c.is_ascii_digit()).unwrap_or(false)
                    || (nama.starts_with("nvme") && nama.matches('n').count() == 1
                        && !nama.contains('p'));
                if utuh { if let Some((a, b)) = rate { tr += a; tw += b; ada = true; } }
                json!({"nama": nama,
                    "bacaPerDetik": rate.map(|x| json!(x.0.round() as i64)).unwrap_or(Value::Null),
                    "tulisPerDetik": rate.map(|x| json!(x.1.round() as i64)).unwrap_or(Value::Null),
                    "totalBacaByte": rb * 512, "totalTulisByte": wb * 512})
            }).collect();
            json!({"tersedia": true, "perangkat": perangkat,
                "totalBacaPerDetik": if ada { json!(tr.round() as i64) } else { Value::Null },
                "totalTulisPerDetik": if ada { json!(tw.round() as i64) } else { Value::Null },
                "catatan": "delta sektor /proc/diskstats x512 byte/detik; total disk utuh saja"})
        }
    }
}
fn runtime_list(proses: &[Value]) -> Vec<Value> {
    proses.iter().filter_map(|p| {
        let c = p["cmdline"].as_str().unwrap_or("").to_lowercase();
        let n = p["nama"].as_str().unwrap_or("").to_lowercase();
        let peran = if n.contains("asteros-backend") { "Backend Rust AsterOS" }
            else if !n.contains("bash") && (c.contains("backend/server.mjs") || c.contains("backend\\server.mjs")) {
                "Sidecar Node (unkernel+Tinydroid)" }
            else if n.contains("tinydroid") { "Tinydroid (Android API 30)" }
            else if n.contains("servoshell") || n == "servo" { "Servo (render browser)" }
            else if n.contains("chrome") || n.contains("chromium") || n.contains("headless") {
                "Chromium headless (render browser)" }
            else if n.contains("host-tauri") || n.contains("asteros-host") {
                "Host Tauri (WebView native)" }
            else { return None };
        let mut x = p.clone();
        x["peran"] = json!(peran);
        Some(x)
    }).collect()
}

pub fn host_live(data: &PathBuf, backend: Value, iso_now: &str) -> Value {
    let mut cur = sample();
    let mut prev = {
        let mut g = prev_slot().lock().unwrap();
        match g.take() {
            Some(p) if p.t.elapsed() >= Duration::from_millis(100)
                && p.t.elapsed() <= Duration::from_secs(30) => p,
            _ => {
                drop(g);
                let p = sample();
                std::thread::sleep(Duration::from_millis(300));
                cur = sample();
                p
            }
        }
    };
    if prev.t.elapsed() < Duration::from_millis(100) {
        std::thread::sleep(Duration::from_millis(300));
        cur = sample();
    }
    let dt = cur.t.duration_since(prev.t).as_secs_f64();
    // simpan salinan ringan untuk delta berikutnya
    let simpan = Sample { t: cur.t, cpu: cur.cpu.clone(), ram: None,
        net: cur.net.clone(), uptime: cur.uptime, procs: cur.procs.clone(),
        diskstats: cur.diskstats.clone() };
    *prev_slot().lock().unwrap() = Some(simpan);
    let _ = &mut prev;

    let cpu_persen = cpu_pct(prev.cpu.as_ref().map(|c| (c.total, c.idle)),
        cur.cpu.as_ref().map(|c| (c.total, c.idle)));
    let per_inti: Vec<Value> = cur.cpu.as_ref().map(|c| c.per.iter().enumerate()
        .map(|(i, x)| cpu_pct(prev.cpu.as_ref().and_then(|p| p.per.get(i).copied()),
            Some(*x))).collect()).unwrap_or_default();
    let jaringan = match &cur.net {
        None => json!({"tersedia": false, "antarmuka": [],
            "totalRxPerDetik": Value::Null, "totalTxPerDetik": Value::Null,
            "catatan": "/proc/net/dev tidak tersedia di platform ini"}),
        Some(list) => {
            let prev_map: HashMap<&str, (u64, u64)> = prev.net.as_ref()
                .map(|l| l.iter().map(|(n, rx, tx)| (n.as_str(), (*rx, *tx))).collect())
                .unwrap_or_default();
            let (mut trx, mut ttx, mut ada) = (0f64, 0f64, false);
            let antarmuka: Vec<Value> = list.iter().map(|(nama, rx, tx)| {
                let rate = prev_map.get(nama.as_str()).filter(|_| dt > 0.0)
                    .map(|(prx, ptx)| (
                        rx.saturating_sub(*prx) as f64 / dt,
                        tx.saturating_sub(*ptx) as f64 / dt));
                if nama != "lo" { if let Some((a, b)) = rate { trx += a; ttx += b; ada = true; } }
                json!({"nama": nama, "rxByte": rx, "txByte": tx,
                    "rxPerDetik": rate.map(|x| x.0.round() as i64).map(|x| json!(x))
                        .unwrap_or(Value::Null),
                    "txPerDetik": rate.map(|x| x.1.round() as i64).map(|x| json!(x))
                        .unwrap_or(Value::Null)})
            }).collect();
            json!({"tersedia": true, "antarmuka": antarmuka,
                "totalRxPerDetik": if ada { json!(trx.round() as i64) } else { Value::Null },
                "totalTxPerDetik": if ada { json!(ttx.round() as i64) } else { Value::Null },
                "catatan": "delta byte /proc/net/dev per detik, total tanpa loopback"})
        }
    };
    let prev_proc: HashMap<u32, u64> = prev.procs.as_ref()
        .map(|l| l.iter().map(|p| (p.pid, p.ticks)).collect()).unwrap_or_default();
    let mut proses: Vec<Value> = cur.procs.as_ref().map(|l| l.iter().map(|p| {
        let cpu = prev_proc.get(&p.pid).filter(|_| dt > 0.0)
            .map(|q| r1(100.0 * p.ticks.saturating_sub(*q) as f64 / 100.0 / dt));
        json!({"pid": p.pid, "nama": p.nama, "state": p.state, "cmdline": p.cmdline,
            "rssMiB": p.rss_mib.map(|x| json!(x)).unwrap_or(Value::Null),
            "cpuPersen": cpu.unwrap_or(Value::Null)})
    }).collect()).unwrap_or_default();
    proses.sort_by(|a, b| {
        let ka = (a["cpuPersen"].as_f64().unwrap_or(0.0), a["rssMiB"].as_f64().unwrap_or(0.0));
        let kb = (b["cpuPersen"].as_f64().unwrap_or(0.0), b["rssMiB"].as_f64().unwrap_or(0.0));
        kb.partial_cmp(&ka).unwrap_or(std::cmp::Ordering::Equal)
    });
    let runtime = runtime_list(&proses);
    proses.truncate(20);
    let load: Vec<f64> = read(Path::new("/proc/loadavg")).unwrap_or_default()
        .split_whitespace().take(3)
        .map(|x| (x.parse::<f64>().unwrap_or(0.0) * 100.0).round() / 100.0).collect();
    let ram = cur.ram.clone().unwrap_or_else(|| json!({
        "totalMiB": Value::Null, "tersediaMiB": Value::Null, "bebasMiB": Value::Null,
        "terpakaiMiB": Value::Null, "persenTerpakai": Value::Null,
        "buffersMiB": Value::Null, "cachedMiB": Value::Null,
        "swapTotalMiB": Value::Null, "swapBebasMiB": Value::Null,
        "swapTerpakaiMiB": Value::Null,
        "catatan": "/proc/meminfo tidak tersedia di platform ini (mis. Windows) — tidak dikarang"}));
    let platform = match std::env::consts::OS {
        "windows" => "win32", "macos" => "darwin", x => x };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64", "aarch64" => "arm64", x => x };
    let _ = SystemTime::now().duration_since(UNIX_EPOCH);
    json!({
        "waktu": iso_now, "intervalDetik": r1(dt),
        "host": {
            "platform": platform, "arch": arch,
            "cpuInti": cur.cpu.as_ref().map(|c| c.per.len())
                .unwrap_or_else(|| std::thread::available_parallelism()
                    .map(|n| n.get()).unwrap_or(1)),
            "cpuPersen": cpu_persen, "cpuPerInti": per_inti,
            "loadavg": if load.iter().any(|x| *x > 0.0) { json!(load) } else { Value::Null },
            "ram": ram, "disk": disk_info(data), "diskIo": disk_io(&prev, &cur, dt),
            "jaringan": jaringan,
            "baterai": baterai(), "suhu": suhu(), "gpu": gpu_info(),
            "uptimeDetik": cur.uptime.map(|x| json!(x)).unwrap_or(Value::Null),
            "jumlahProses": cur.procs.as_ref().map(|l| json!(l.len()))
                .unwrap_or(Value::Null),
            "proses": proses, "runtime": runtime,
            "prosesCatatan": if cur.procs.is_some() {
                "top CPU dari delta utime+stime /proc/<pid>/stat (100% = 1 inti)"
            } else { "/proc tidak tersedia di platform ini" },
        },
        "backend": backend,
        "penyimpanan": penyimpanan(data),
    })
}
