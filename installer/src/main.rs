// AsterOS installer stub — super ringan.
// Unduh paket dari GitHub Releases (curl sistem, resume -C -), verifikasi
// SHA-256 (implementasi sendiri di bawah), ekstrak tar.gz (tar sistem),
// buat shortcut + skrip jalankan backend.
// Mode: CLI (--list / --install a,b --dir PATH) dan UI web lokal (--ui).
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MANIFEST_BAWAAN: &str = include_str!("../packages.manifest.json");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ambil = |nama: &str| args.windows(2).find(|w| w[0] == nama).map(|w| w[1].clone());
    let manifest = muat_manifest(ambil("--manifest").as_deref());
    let base = ambil("--base-url"); // timpa awalan URL (uji lokal / mirror)
    if args.iter().any(|a| a == "--list") {
        for p in paket(&manifest) {
            println!("{:<18} {:>10}  {}", s(p, "id"), ukuran(p["ukuran"].as_u64().unwrap_or(0)), s(p, "nama"));
        }
        return;
    }
    if args.iter().any(|a| a == "--ui") {
        let port: u16 = ambil("--port").and_then(|v| v.parse().ok()).unwrap_or(8790);
        ui(manifest, base, port);
        return;
    }
    if let Some(daftar) = ambil("--install") {
        let dir = PathBuf::from(ambil("--dir").unwrap_or_else(|| "AsterOS".into()));
        let ids: Vec<&str> = daftar.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).collect();
        match pasang(&manifest, &ids, &dir, base.as_deref(), &mut |m| println!("{m}")) {
            Ok(()) => {
                println!("Selesai. Jalankan: {}/jalankan-asteros{}", dir.display(), if cfg!(windows) { ".bat" } else { ".sh" });
                if args.iter().any(|a| a == "--run") { jalankan(&dir); }
            }
            Err(e) => { eprintln!("GAGAL: {e}"); std::process::exit(1); }
        }
        return;
    }
    println!("AsterOS Installer {}\n  --list\n  --install inti,linux-minimal --dir AsterOS [--run]\n  --ui [--port 8790]\n  --manifest FILE  --base-url URL (mirror/uji lokal)", env!("CARGO_PKG_VERSION"));
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str { v[k].as_str().unwrap_or("") }
fn paket(m: &Value) -> Vec<&Value> { m["paket"].as_array().map(|a| a.iter().collect()).unwrap_or_default() }
fn ukuran(b: u64) -> String {
    if b >= 1_000_000 { format!("{:.1} MB", b as f64 / 1e6) }
    else if b >= 1_000 { format!("{:.1} KB", b as f64 / 1e3) }
    else { format!("{b} B") }
}
fn muat_manifest(path: Option<&str>) -> Value {
    let teks = match path {
        Some(p) => std::fs::read_to_string(p).unwrap_or_else(|e| { eprintln!("manifest {p}: {e}"); std::process::exit(1) }),
        None => MANIFEST_BAWAAN.to_string(),
    };
    serde_json::from_str(&teks).expect("manifest JSON tidak valid")
}

fn pasang(m: &Value, ids: &[&str], dir: &Path, base: Option<&str>, log: &mut dyn FnMut(String)) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let cache = dir.join(".unduhan");
    std::fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    for id in ids {
        let p = paket(m).into_iter().find(|p| s(p, "id") == *id)
            .ok_or_else(|| format!("paket tidak dikenal: {id}"))?;
        let berkas = s(p, "berkas");
        let url = match base {
            Some(b) => format!("{}/{}", b.trim_end_matches('/'), berkas),
            None => s(p, "url").to_string(),
        };
        let tujuan = cache.join(berkas);
        // Sudah terunduh utuh + checksum cocok -> lewati (resume antar-jalan).
        if tujuan.exists() && sha256_file(&tujuan).as_deref() == Some(s(p, "sha256")) {
            log(format!("[{id}] sudah ada, checksum cocok, lewati unduh"));
        } else {
            log(format!("[{id}] unduh {} dari {url}", ukuran(p["ukuran"].as_u64().unwrap_or(0))));
            unduh_resume(&url, &tujuan)?;
            let got = sha256_file(&tujuan).ok_or("gagal membaca hasil unduhan")?;
            if got != s(p, "sha256") {
                let _ = std::fs::remove_file(&tujuan);
                return Err(format!("[{id}] checksum SHA-256 TIDAK cocok (dapat {got}), berkas dibuang"));
            }
            log(format!("[{id}] checksum cocok"));
        }
        // Paket Tinydroid (bundel 0.11.1) diekstrak ke data/packages
        // supaya langsung terdeteksi backend di data/packages/tinydroid;
        // paket lain ke folder instalasi.
        let dest = if *id == "tinydroid" {
            dir.join("data").join("packages")
        } else {
            dir.to_path_buf()
        };
        std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
        // Validasi daftar isi dulu: tanpa path absolut/.. (tar sistem
        // GNU/bsdtar sama-sama mendukung -tf untuk .tar.gz).
        let daftar = Command::new("tar").arg("-tf").arg(&tujuan)
            .output().map_err(|e| format!("tar: {e}"))?;
        if !daftar.status.success() {
            return Err(format!("[{id}] daftar isi paket gagal dibaca"));
        }
        for nama in String::from_utf8_lossy(&daftar.stdout).lines() {
            let n = nama.trim().replace('\\', "/");
            if n.starts_with('/') || n.contains(':')
                || n.split('/').any(|c| c == "..") {
                return Err(format!("[{id}] entri paket tidak aman ditolak: {nama}"));
            }
        }
        log(format!("[{id}] ekstrak ke {}", dest.display()));
        let st = Command::new("tar").arg("-xf").arg(&tujuan).arg("-C").arg(&dest)
            .status().map_err(|e| format!("tar: {e}"))?;
        if !st.success() { return Err(format!("[{id}] ekstrak gagal")); }
    }
    buat_shortcut(dir)?;
    Ok(())
}

fn unduh_resume(url: &str, tujuan: &Path) -> Result<(), String> {
    // curl -C - melanjutkan berkas parsial; server harus dukung Range
    // (GitHub Releases mendukung). Bila server menolak resume (416 dsb),
    // ulangi dari nol sekali.
    for percobaan in 0..2 {
        let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
        cmd.args(["-L", "--fail", "--retry", "3", "-o"]).arg(tujuan);
        if percobaan == 0 { cmd.args(["-C", "-"]); }
        let st = cmd.arg(url).status().map_err(|e| format!("curl: {e}"))?;
        if st.success() { return Ok(()); }
        if percobaan == 0 { let _ = std::fs::remove_file(tujuan); }
    }
    Err(format!("unduh gagal: {url}"))
}

fn buat_shortcut(dir: &Path) -> Result<(), String> {
    if cfg!(windows) {
        let bat = "@echo off\r\ncd /d %~dp0\r\nstart \"\" backend-rust\\asteros-backend.exe\r\ntimeout /t 1 >nul\r\nstart http://127.0.0.1:8787/\r\n";
        std::fs::write(dir.join("jalankan-asteros.bat"), bat).map_err(|e| e.to_string())?;
    } else {
        let sh = "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\n./backend-rust/asteros-backend &\nsleep 1\nxdg-open http://127.0.0.1:8787/ 2>/dev/null || echo 'Buka http://127.0.0.1:8787/'\nwait\n";
        let p = dir.join("jalankan-asteros.sh");
        std::fs::write(&p, sh).map_err(|e| e.to_string())?;
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)); }
        let abs = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let desktop = format!("[Desktop Entry]\nType=Application\nName=AsterOS\nExec={}/jalankan-asteros.sh\nTerminal=false\nCategories=System;\n", abs.display());
        let _ = std::fs::write(dir.join("AsterOS.desktop"), desktop);
    }
    Ok(())
}

fn jalankan(dir: &Path) {
    let bin = dir.join("backend-rust").join(if cfg!(windows) { "asteros-backend.exe" } else { "asteros-backend" });
    println!("Menjalankan backend {} — buka http://127.0.0.1:8787/", bin.display());
    let _ = Command::new(bin).current_dir(dir).status();
}

// ---------- UI web lokal ----------
fn ui(m: Value, base: Option<String>, port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("port UI terpakai");
    println!("UI installer: http://127.0.0.1:{port}/  (Ctrl+C untuk berhenti)");
    for stream in listener.incoming() {
        let Ok(mut st) = stream else { continue };
        let mut buf = [0u8; 16384];
        let n = st.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let (kode, tipe, isi) = if req.starts_with("POST /pasang") {
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let ids: Vec<String> = v["paket"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let dir = PathBuf::from(v["dir"].as_str().unwrap_or("AsterOS"));
            let mut log = String::new();
            let r = pasang(&m, &ids.iter().map(|x| x.as_str()).collect::<Vec<_>>(), &dir, base.as_deref(), &mut |x| { log.push_str(&x); log.push('\n'); });
            match r { Ok(()) => (200, "text/plain; charset=utf-8", format!("{log}Selesai. Jalankan skrip di folder tujuan.")),
                      Err(e) => (500, "text/plain; charset=utf-8", format!("{log}GAGAL: {e}")) }
        } else {
            (200, "text/html; charset=utf-8", halaman(&m))
        };
        let _ = write!(st, "HTTP/1.1 {kode} OK\r\nContent-Type: {tipe}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", isi.len(), isi);
    }
}

fn halaman(m: &Value) -> String {
    let mut kartu = String::new();
    for p in paket(m) {
        let wajib = p["wajib"].as_bool().unwrap_or(false);
        kartu.push_str(&format!(
            "<label class=kartu><input type=checkbox value={} {} {}> <b>{}</b> <span>{}</span><small>{}</small></label>",
            s(p, "id"), if wajib || p["bawaan"].as_bool().unwrap_or(false) { "checked" } else { "" },
            if wajib { "disabled" } else { "" }, s(p, "nama"),
            ukuran(p["ukuran"].as_u64().unwrap_or(0)), s(p, "deskripsi")));
    }
    format!(r#"<!doctype html><html lang=id><meta charset=utf-8>
<meta name=viewport content="width=device-width,initial-scale=1"><title>Pasang AsterOS</title>
<style>body{{font-family:system-ui;background:#101418;color:#e8edf2;max-width:640px;margin:24px auto;padding:0 16px}}
.kartu{{display:block;background:#1a2129;border:1px solid #2b3542;border-radius:12px;padding:14px;margin:10px 0;cursor:pointer;min-height:36px}}
.kartu span{{float:right;color:#9fb3c8}}.kartu small{{display:block;color:#9fb3c8;margin-top:4px}}
button{{background:#7c5cff;color:#fff;border:0;border-radius:10px;padding:14px 22px;font-size:16px;min-height:44px}}
input[type=text]{{background:#1a2129;color:inherit;border:1px solid #2b3542;border-radius:8px;padding:10px;width:100%}}
pre{{white-space:pre-wrap;background:#0b0e11;padding:12px;border-radius:10px}}
@media (prefers-reduced-motion:reduce){{*{{transition:none!important}}}}</style>
<h1>Pasang AsterOS</h1><p>Pilih paket. Unduhan dari GitHub Releases, terverifikasi SHA-256, bisa dilanjutkan bila terputus.</p>
{kartu}
<p>Folder tujuan<br><input type=text id=dir value=AsterOS></p>
<button id=btn>Pasang</button><pre id=log></pre>
<script>btn.onclick=async()=>{{btn.disabled=true;log.textContent='Memasang...';
const paket=[...document.querySelectorAll('input[type=checkbox]:checked')].map(x=>x.value);
const r=await fetch('/pasang',{{method:'POST',body:JSON.stringify({{paket,dir:dir.value}})}});
log.textContent=await r.text();btn.disabled=false;}};</script>"#)
}

// ---------- SHA-256 (implementasi sendiri, tanpa dependensi) ----------
fn sha256_file(p: &Path) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop { let n = f.read(&mut buf).ok()?; if n == 0 { break; } h.update(&buf[..n]); }
    Some(h.hex())
}
struct Sha256 { state: [u32; 8], buf: [u8; 64], buflen: usize, total: u64 }
const K: [u32; 64] = [
    0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
    0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
    0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
    0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
    0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
    0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
    0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
    0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2];
impl Sha256 {
    fn new() -> Self { Self { state: [0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19], buf: [0; 64], buflen: 0, total: 0 } }
    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.buflen).min(data.len());
            self.buf[self.buflen..self.buflen + take].copy_from_slice(&data[..take]);
            self.buflen += take; data = &data[take..];
            if self.buflen == 64 { let b = self.buf; self.compress(&b); self.buflen = 0; }
        }
    }
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 { w[i] = u32::from_be_bytes([block[i*4], block[i*4+1], block[i*4+2], block[i*4+3]]); }
        for i in 16..64 {
            let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
            let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
            w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) =
            (self.state[0], self.state[1], self.state[2], self.state[3], self.state[4], self.state[5], self.state[6], self.state[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (i, v) in [a, b, c, d, e, f, g, h].iter().enumerate() { self.state[i] = self.state[i].wrapping_add(*v); }
    }
    fn hex(mut self) -> String {
        let bitlen = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buflen != 56 { self.update(&[0]); }
        // total sudah berubah oleh padding; tulis bitlen asli langsung
        self.buf[56..64].copy_from_slice(&bitlen.to_be_bytes());
        let b = self.buf; self.compress(&b);
        self.state.iter().map(|v| format!("{v:08x}")).collect()
    }
}
#[allow(dead_code)]
fn _unused(_: Stdio) {}
