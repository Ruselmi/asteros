// AsterOS backend — Node tanpa dependensi.
// Layani shell + /api/status + /api/containers (COOP/COEP untuk unkernel browser),
// /api/exec: terminal ASLI di container AsterOS lewat unkernel (VM persisten,
// antrean serial, timeout + cap output; hanya bind 127.0.0.1, bukan shell host),
// /api/files*: filesystem persisten bersama di ../data (path traversal ditolak).
import { createServer, request as httpRequest } from "node:http";
import { request as httpsRequest } from "node:https";
import { readFileSync, createReadStream, statSync, writeFileSync, mkdirSync } from "node:fs";
import { readFile, readdir, stat, mkdir, writeFile, rm, realpath, rename, cp, access, open, chmod, symlink } from "node:fs/promises";
import { spawn } from "node:child_process";
import os from "node:os";
import { createHash } from "node:crypto";
import { inflateRawSync } from "node:zlib";
import { lookup as dnsLookup } from "node:dns/promises";
import { isIP } from "node:net";
import { constants as fsConstants } from "node:fs";
import { dirname, join, resolve, sep, extname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { hostLive, storageInfo, parseGuestMonitor } from "./monitor-live.mjs";

const root = process.env.ASTER_ROOT ? resolve(process.env.ASTER_ROOT)
  : join(dirname(fileURLToPath(import.meta.url)), "..");
const shellFile = join(root, "shell", "index.html");
// Runtime Linux (unkernel+image+overlay) bisa di folder terpisah hasil
// ekstrak payload oleh backend Rust (data/linux-runtime), karena root
// instalasi bisa read-only / hanya berisi shell+backend tertanam.
const linuxRoot = process.env.ASTER_LINUX_ROOT ? resolve(process.env.ASTER_LINUX_ROOT) : root;
const optDir = join(linuxRoot, "buildroot", "overlay", "opt");
const asterNetFile = join(linuxRoot, "buildroot", "overlay", "etc", "aster-net");
const dataDir = resolve(process.env.ASTER_DATA || join(root, "data"));
const port = Number(process.env.PORT || 8787);
const host = "127.0.0.1"; // sengaja dikunci: exec/file tidak boleh terekspos LAN
const EXEC_TIMEOUT_MS = Number(process.env.ASTER_EXEC_TIMEOUT_MS || 20000);
const EXEC_CMD_MAX = 2000;
const EXEC_OUT_MAX = 32768;
const FILE_MAX = 1024 * 1024; // 1 MB per berkas teks
const BODY_MAX = FILE_MAX + 65536;
const CONTAINERS = ["alpine", "openwrt", "tinycore", "app-contoh", "host"];
const UPLOAD_MAX = 64 * 1024 * 1024;
const PKG_RE = /^[a-z0-9][a-z0-9+_.-]{0,63}$/;
const PKG_CORE = new Set(["busybox","busybox-binsh","musl","musl-utils","apk-tools","libapk",
  "alpine-baselayout","alpine-baselayout-data","alpine-keys","alpine-release",
  "ca-certificates-bundle","ssl_client","scanelf","zlib","libssl3","libcrypto3"]);
const STATE_NAMES = new Set(["calc","clock","calendar","browser","paint","settings"]);
const savedPkgsFile = join(dataDir, "packages.json");
const queueFile = join(dataDir, "android-queue.json");
/* ---------- Pengaturan OS persisten (Linux guest + Android/Tinydroid) ----------
   Satu berkas data/os-settings.json dibaca backend Node DAN Rust.
   Linux: ram/zram/swappiness/cpu/container/jaringan diterapkan asli ke
   guest unkernel. Android: locale/sim/share/adb/serve adalah flag
   Tinydroid yang memang dipakai backend (berlaku start berikutnya);
   resolusi/DPI/RAM hanya SARAN tersimpan (flag tidak terdokumentasi). */
const osSettingsFile = join(dataDir, "os-settings.json");
const OS_DEFAULT = {
  linux: { ramMiB: 256, ramMode: "manual", zramMiB: 0, zramAlgo: "lz4",
    swappiness: 60, cpus: 1, containerAktif: "alpine",
    jaringan: { eth0: true, dns: "10.0.2.3" } },
  android: { resolusi: "1280x720", dpi: 240, ramSaranMiB: 1024,
    locale: "id-ID", sim: "id", share: "", adbPort: 5555, servePort: 18080 },
};
function sanitizeOsSettings(raw) {
  const d = structuredClone(OS_DEFAULT), r = raw && typeof raw === "object" ? raw : {};
  const L = r.linux || {}, A = r.android || {};
  if ([128,256,384,512,768,1024].includes(Number(L.ramMiB))) d.linux.ramMiB = Number(L.ramMiB);
  if (["auto","manual"].includes(L.ramMode)) d.linux.ramMode = L.ramMode;
  if (Number.isFinite(Number(L.zramMiB))) d.linux.zramMiB = Math.max(0, Math.min(1024, Math.round(Number(L.zramMiB))));
  if (["lz4","zstd","lzo","lzo-rle"].includes(L.zramAlgo)) d.linux.zramAlgo = L.zramAlgo;
  if (Number.isFinite(Number(L.swappiness))) d.linux.swappiness = Math.max(0, Math.min(200, Math.round(Number(L.swappiness))));
  if (Number.isFinite(Number(L.cpus))) d.linux.cpus = Math.max(1, Math.min(4, Math.round(Number(L.cpus))));
  if (CONTAINERS.includes(L.containerAktif)) d.linux.containerAktif = L.containerAktif;
  if (L.jaringan && typeof L.jaringan === "object") {
    d.linux.jaringan.eth0 = L.jaringan.eth0 !== false;
    if (/^\d{1,3}(\.\d{1,3}){3}$/.test(String(L.jaringan.dns || ""))) d.linux.jaringan.dns = String(L.jaringan.dns);
  }
  if (/^\d{3,5}x\d{3,5}$/.test(String(A.resolusi || ""))) d.android.resolusi = String(A.resolusi);
  if (Number.isFinite(Number(A.dpi))) d.android.dpi = Math.max(120, Math.min(640, Math.round(Number(A.dpi))));
  if (Number.isFinite(Number(A.ramSaranMiB))) d.android.ramSaranMiB = Math.max(256, Math.min(8192, Math.round(Number(A.ramSaranMiB))));
  if (/^[a-z]{2,3}-[A-Z]{2}$/.test(String(A.locale || ""))) d.android.locale = String(A.locale);
  if (/^[a-z]{2}$/.test(String(A.sim || ""))) d.android.sim = String(A.sim);
  if (typeof A.share === "string" && !A.share.includes("\0")) d.android.share = A.share.slice(0, 200);
  for (const k of ["adbPort","servePort"])
    if (Number.isFinite(Number(A[k]))) d.android[k] = Math.max(1024, Math.min(65535, Math.round(Number(A[k]))));
  return d;
}
let osSettings = (() => {
  try { return sanitizeOsSettings(JSON.parse(readFileSync(osSettingsFile, "utf8"))); }
  catch { return structuredClone(OS_DEFAULT); }
})();
async function saveOsSettings() {
  await ensureData();
  await writeFile(osSettingsFile, JSON.stringify(osSettings, null, 2), "utf8");
}
const zramTargetMiB = () => osSettings.linux.zramMiB > 0
  ? osSettings.linux.zramMiB : Math.round(guestRamMiB / 2);


const ROLES = {
  alpine: { peran: "OS Linux utama", paket: "apk" },
  "app-contoh": { peran: "container aplikasi contoh", paket: "apk" },
  openwrt: { peran: "jaringan minimal", paket: "opkg" },
  tinycore: { peran: "sistem ringan minimal", paket: "tce" },
};

async function dirSize(dir) {
  let total = 0, entries;
  try { entries = await readdir(dir, { withFileTypes: true }); } catch { return 0; }
  for (const e of entries) {
    const p = join(dir, e.name);
    if (e.isDirectory()) total += await dirSize(p);
    else if (e.isFile()) { try { total += (await stat(p)).size; } catch {} }
  }
  return total;
}
async function osRelease(dir) {
  const info = {};
  try {
    const text = await readFile(join(dir, "etc", "os-release"), "utf8");
    for (const line of text.split("\n")) {
      const m = line.match(/^([A-Z_]+)="?([^"]*)"?$/);
      if (m) info[m[1]] = m[2];
    }
  } catch {}
  return info;
}
let cache = null, cacheAt = 0;
async function containers() {
  if (cache && Date.now() - cacheAt < 60000) return cache; // ukuran dihitung ulang, tidak basi selamanya
  let names = [];
  try {
    names = (await readdir(optDir, { withFileTypes: true }))
      .filter(e => e.isDirectory()).map(e => e.name).sort();
  } catch {}
  const list = [];
  for (const name of names) {
    const dir = join(optDir, name);
    const [size, os] = await Promise.all([dirSize(dir), osRelease(dir)]);
    list.push({
      nama: name, path: "/opt/" + name, os: os.NAME || name,
      versi: os.VERSION_ID || os.VERSION || "",
      ukuranMB: Math.round(size / 104857.6) / 10,
      peran: (ROLES[name] || {}).peran || "container",
      manajerPaket: (ROLES[name] || {}).paket || "",
      host: name === "app-contoh" ? null : name,
      alamat: name === "app-contoh" ? null : "127.0.0.1",
    });
  }
  cache = list; cacheAt = Date.now();
  return list;
}
async function jaringanLokal() {
  try {
    const text = await readFile(asterNetFile, "utf8");
    return text.split("\n").filter(Boolean).map(line => {
      const [nama, alamat, peran] = line.trim().split(/\s+/);
      return { nama, alamat, peran: peran || "" };
    });
  } catch {
    return [
      { nama: "alpine", alamat: "127.0.0.1", peran: "utama" },
      { nama: "openwrt", alamat: "127.0.0.1", peran: "jaringan" },
      { nama: "tinycore", alamat: "127.0.0.1", peran: "ringan" },
      { nama: "android", alamat: "127.0.0.1", peran: "apk" },
    ];
  }
}

/* ---------- terminal asli: satu VM unkernel persisten ---------- */
let vm = null, vmBootMs = null, vmQueue = Promise.resolve(), vmNeedsSetup = true;
/* RAM adaptif: alokasi guest variabel (mulai 256 MiB), langkah tetap.
   Mode awal "manual" agar VM tidak restart sendiri tanpa persetujuan user;
   mode "auto" (POST /api/ram/adaptive {mode:"auto"}) mengaktifkan evaluasi
   berkala. Zram guest ditargetkan 50% alokasi dan diterapkan saat boot
   berikutnya di setupGuest (hasil aslinya dicatat di zramTerakhir). */
const RAM_STEPS = [128, 256, 384, 512, 768, 1024];
const RAM_INTERVAL_MS = Number(process.env.ASTER_RAM_INTERVAL_MS || 60000);
const RAM_COOLDOWN_MS = Number(process.env.ASTER_RAM_COOLDOWN_MS || 300000);
let guestRamMiB = osSettings.linux.ramMiB, ramMode = osSettings.linux.ramMode, ramLastChangeAt = 0, ramEvaluating = false;
let zramPending = true, zramTerakhir = null, overlayTerakhir = null, setupTerakhir = null;
const SETUP_TIMEOUT_MS = Number(process.env.ASTER_SETUP_TIMEOUT_MS || 600000);
let ramLastDecision = { waktu: new Date().toISOString(), sumber: "awal", aksi: "tetap",
  dariMiB: guestRamMiB, keMiB: guestRamMiB,
  alasan: `alokasi awal ${guestRamMiB} MiB dari data/os-settings.json, mode ${ramMode}` };
async function getVm() {
  if (vm) return vm;
  const t = Date.now();
  const mod = await import(pathToFileURL(join(linuxRoot, "unkernel-test", "package", "dist", "node.mjs")).href);
  // Jaringan guest: eth0 10.0.2.15/24, gateway 10.0.2.2, DNS 10.0.2.3.
  // Host hanya bisa keluar lewat proxy, jadi HTTP ke mirror Alpine dijawab
  // fetch host (fetchRoutes); apk tetap memverifikasi tanda tangan paket.
  let net;
  try {
    // registry.npmjs.org: guest memakai registry http:// (npm config) dan
    // host meneruskannya ke https, supaya `npm install` jalan walau guest
    // tidak bisa TLS langsung keluar. Paket npm tetap diverifikasi npm
    // lewat integrity hash di metadata registry.
    net = mod.fetchRoutes(mod.directBackend(),
      { "dl-cdn.alpinelinux.org": "https://dl-cdn.alpinelinux.org",
        "registry.npmjs.org": "https://registry.npmjs.org" });
  } catch { net = undefined; }
  await ensureData();
  const apkCacheDir = join(dataDir, ".apk-cache");
  await mkdir(apkCacheDir, { recursive: true });
  // Filesystem bersama ASLI: data/ host di-mount 9p ke dalam tiap container
  // (/mnt/aster di dalam chroot) + cache .apk Alpine persisten di host,
  // jadi pasang-ulang paket setelah VM restart tidak unduh ulang.
  const mounts = {};
  for (const c of ["alpine", "openwrt", "tinycore", "app-contoh"])
    mounts[`/opt/${c}/mnt/aster`] = mod.nodeFs(dataDir);
  mounts["/opt/alpine/var/cache/apk"] = mod.nodeFs(apkCacheDir);
  vm = await mod.createKernel({
    distro: join(linuxRoot, "linux", "aster-buildroot.ext4"),
    memoryMiB: guestRamMiB, cpus: osSettings.linux.cpus, mounts, ...(net ? { net } : {}),
  });
  vmBootMs = Date.now() - t;
  vmNeedsSetup = true;
  return vm;
}
async function readJsonFile(file, fallback) {
  try { return JSON.parse(await readFile(file, "utf8")); } catch { return fallback; }
}
async function savedPackages() {
  const d = await readJsonFile(savedPkgsFile, { packages: [] });
  return Array.isArray(d.packages) ? d.packages.filter(x => PKG_RE.test(x)) : [];
}
async function applyZram(guest) {
  // Sesuaikan zram guest ke 50% alokasi RAM. Resize zram wajib swapoff +
  // reset dulu; bila gagal di tengah, coba nyalakan lagi swap apa adanya
  // dan catat kegagalannya apa adanya (tidak diklaim berhasil).
  const targetMiB = zramTargetMiB();
  const bytes = targetMiB * 1048576;
  const script = [
    "Z=/dev/zram0; S=/sys/block/zram0",
    "echo sebelum:; cat /proc/swaps; cat $S/disksize 2>/dev/null",
    "swapoff $Z 2>/dev/null",
    "echo 1 > $S/reset 2>/dev/null",
    `echo ${osSettings.linux.zramAlgo} > $S/comp_algorithm 2>/dev/null`,
    `if echo ${bytes} > $S/disksize 2>/dev/null && mkswap $Z >/dev/null 2>&1 && swapon $Z 2>/dev/null; then echo ZRAM-OK; else echo ZRAM-GAGAL; mkswap $Z >/dev/null 2>&1; swapon $Z 2>/dev/null; fi`,
    "echo sesudah:; cat /proc/swaps; cat $S/disksize 2>/dev/null; cat $S/comp_algorithm 2>/dev/null",
  ].join("; ");
  try {
    const r = await guest.exec("/bin/sh", ["-c", script], { user: "root" });
    const out = String(r.stdout || "") + (r.stderr ? "\n" + r.stderr : "");
    const algoAktual = (out.match(/\[([^\]]+)\]/g) || []).pop()?.slice(1, -1) || null;
    zramTerakhir = { waktu: new Date().toISOString(), targetMiB,
      algoritmaTarget: osSettings.linux.zramAlgo, algoritmaAktual: algoAktual,
      ok: /ZRAM-OK/.test(out), output: out.slice(0, 1500) };
  } catch (e) {
    zramTerakhir = { waktu: new Date().toISOString(), targetMiB, ok: false,
      output: "exec zram gagal: " + String(e && e.message || e) };
  }
  zramPending = false;
  return zramTerakhir;
}
async function setupGuest(guest) {
  if (zramPending) await applyZram(guest);
  // Overlay upper guest adalah tmpfs ber-cap 50% RAM (120 MiB pada 256 MiB):
  // paket bawaan (flatpak+nodejs+npm+python3+git+curl = 183,7 MiB terpasang,
  // terukur) tidak muat dan apk gagal "No space left on device". Cap tmpfs
  // bukan alokasi: naikkan cap ke maks(512, 2x RAM) MiB, backing tetap
  // RAM+zram guest (mengisi melebihi backing tetap OOM di guest, bukan host).
  const capMiB = Math.max(512, guestRamMiB * 2);
  try {
    const r = await guest.exec("/bin/sh", ["-c",
      `mount -o remount,size=${capMiB}M /run/kw-lower/kw/tmp 2>/dev/null && echo OVERLAY-OK || echo OVERLAY-GAGAL; df -h / | tail -1`],
      { user: "root" });
    const out = String(r.stdout || "") + (r.stderr ? "\n" + r.stderr : "");
    overlayTerakhir = { waktu: new Date().toISOString(), capMiB,
      ok: /OVERLAY-OK/.test(out), output: out.slice(0, 500) };
  } catch (e) {
    overlayTerakhir = { waktu: new Date().toISOString(), capMiB, ok: false,
      output: "exec remount overlay gagal: " + String(e && e.message || e) };
  }
  // Sekali per boot VM: nyalakan eth0 di container alpine (netns sama untuk
  // semua container), resolv.conf, repo http (dijawab fetchRoutes), indeks
  // apk, lalu pasang ulang paket yang pernah dipasang user (persisten di
  // data/packages.json; disk guest sendiri overlay memori).
  const pkgs = await savedPackages();
  const netCfg = osSettings.linux.jaringan;
  const cmd = [
    netCfg.eth0 ? "ip link set eth0 up 2>/dev/null" : "ip link set eth0 down 2>/dev/null",
    "ip addr add 10.0.2.15/24 dev eth0 2>/dev/null",
    "ip route add default via 10.0.2.2 2>/dev/null",
    `echo 'nameserver ${netCfg.dns}' > /etc/resolv.conf`,
    `echo ${osSettings.linux.swappiness} > /proc/sys/vm/swappiness 2>/dev/null; echo swappiness=$(cat /proc/sys/vm/swappiness)`,
    "sed -i 's|https://dl-cdn|http://dl-cdn|g' /etc/apk/repositories",
    "ln -sfn /var/cache/apk /etc/apk/cache",
    "echo SETUP-APK-UPDATE; apk update 2>&1 | tail -2",
    pkgs.length ? `echo SETUP-APK-ADD ${pkgs.join(" ")}; apk add ${pkgs.join(" ")} 2>&1 | tail -5` : "true",
    "echo aster-setup-ok",
  ].join("; ");
  // Setup tidak boleh menggantung antrean selamanya: timeout membuang VM
  // agar perintah berikutnya boot bersih dan mencoba lagi, dan hasilnya
  // dicatat (setupTerakhir) + dilog, bukan ditelan diam-diam.
  const t0 = Date.now();
  console.log(`[setup] boot guest ${guestRamMiB} MiB, pasang ulang: ${pkgs.join(" ") || "-"}`);
  let timer;
  try {
    const r = await Promise.race([
      guest.exec("aster-run", ["alpine", cmd], { user: "root" }),
      new Promise((_, rej) => { timer = setTimeout(
        () => rej(new Error("setup guest melebihi " + SETUP_TIMEOUT_MS / 1000 + " detik")),
        SETUP_TIMEOUT_MS); }),
    ]);
    clearTimeout(timer);
    const out = String(r.stdout || "") + (r.stderr ? "\n" + r.stderr : "");
    setupTerakhir = { waktu: new Date().toISOString(), durasiMs: Date.now() - t0,
      alokasiMiB: guestRamMiB, paket: pkgs, ok: /aster-setup-ok/.test(out),
      output: out.slice(-2000) };
    console.log(`[setup] selesai ${setupTerakhir.durasiMs} ms ok=${setupTerakhir.ok}`);
  } catch (e) {
    clearTimeout(timer);
    setupTerakhir = { waktu: new Date().toISOString(), durasiMs: Date.now() - t0,
      alokasiMiB: guestRamMiB, paket: pkgs, ok: false,
      output: String(e && e.message || e) };
    console.log(`[setup] GAGAL ${setupTerakhir.durasiMs} ms: ${setupTerakhir.output}`);
    vm = null; vmNeedsSetup = true; zramPending = true;
    throw e;
  }
}
const cap = s => {
  s = String(s ?? "");
  return s.length > EXEC_OUT_MAX ? s.slice(0, EXEC_OUT_MAX) + "\n…(output dipotong)" : s;
};
function execGuest(container, command, timeoutMs = EXEC_TIMEOUT_MS) {
  const run = async () => {
    const t = Date.now();
    const guest = await getVm();
    if (vmNeedsSetup) { vmNeedsSetup = false; await setupGuest(guest); }
    const bootMs = vmBootMs; vmBootMs = null; // laporkan sekali saat boot
    const args = container === "host"
      ? ["/bin/sh", ["-c", command]]
      : ["aster-run", [container, command]];
    let timer;
    const timeout = new Promise((_, rej) => {
      timer = setTimeout(() => rej(new Error("timeout")), timeoutMs);
    });
    try {
      const r = await Promise.race([
        guest.exec(args[0], args[1], { user: "root" }), timeout,
      ]);
      clearTimeout(timer);
      return {
        ok: true, container, command,
        stdout: cap(r.stdout), stderr: cap(r.stderr),
        exitCode: r.exitCode ?? r.code ?? null,
        durationMs: Date.now() - t, ...(bootMs != null ? { bootMs } : {}),
      };
    } catch (err) {
      clearTimeout(timer);
      if (err && err.message === "timeout") {
        // Perintah guest tidak bisa dibatalkan dari API exec; buang VM agar
        // perintah berikutnya boot bersih (proses lama ikut mati bersama VM).
        vm = null;
        return { ok: false, container, command, stdout: "", stderr: "",
          error: `perintah melebihi ${timeoutMs / 1000} detik, VM di-restart`,
          durationMs: Date.now() - t };
      }
      throw err;
    }
  };
  const p = vmQueue.then(run, run);
  vmQueue = p.catch(() => {});
  return p;
}

/* ---------- RAM adaptif: ukur host+guest asli, terapkan lewat antrean ----------
   Restart VM selalu lewat vmQueue yang sama dengan execGuest, jadi tidak
   pernah memotong perintah guest yang sedang berjalan. Penerapan alokasi
   baru bersifat malas: VM dimatikan, boot berikutnya (perintah/terminal
   pertama) memakai memoryMiB baru + zram 50% + pasang ulang paket. */
const MiB = b => Math.round(b / 1048576);
function hostRam() {
  const total = os.totalmem(), bebas = os.freemem();
  return { totalMiB: MiB(total), bebasMiB: MiB(bebas), terpakaiMiB: MiB(total - bebas),
    persenBebas: Math.round(1000 * bebas / total) / 10 };
}
function parseGuestRam(stdout) {
  const [memPart, rest = ""] = String(stdout || "").split("===SWAPS===");
  const [swapPart, rest2 = ""] = rest.split("===ZRAM===");
  const [zramPart, dfPart = ""] = rest2.split("===DF===");
  const dfM = dfPart.match(/overlay\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)%/);
  const overlay = dfM ? { ukuranMiB: Math.round(Number(dfM[1]) / 1024),
    terpakaiMiB: Math.round(Number(dfM[2]) / 1024),
    tersediaMiB: Math.round(Number(dfM[3]) / 1024),
    persenTerpakai: Number(dfM[4]) } : null;
  const mem = {};
  for (const line of memPart.split("\n")) {
    const m = line.match(/^(\w+):\s+(\d+)\s*kB/);
    if (m) mem[m[1]] = Number(m[2]) / 1024; // MiB
  }
  const swaps = swapPart.split("\n").slice(1).filter(Boolean).map(line => {
    const [perangkat, jenis, ukuran, terpakai] = line.trim().split(/\s+/);
    return { perangkat, jenis, ukuranMiB: Math.round(Number(ukuran) / 1024),
      terpakaiMiB: Math.round(Number(terpakai) / 1024) };
  }).filter(s => s.perangkat && s.perangkat !== "Filename" && Number.isFinite(s.ukuranMiB));
  const zramSwap = swaps.find(s => /zram/.test(s.perangkat)) || null;
  const [diskLine = "", algoLine = ""] = zramPart.trim().split("\n");
  const totalMiB = Math.round(mem.MemTotal || 0);
  const tersediaMiB = Math.round(mem.MemAvailable ?? mem.MemFree ?? 0);
  const terpakaiMiB = Math.max(0, totalMiB - tersediaMiB);
  return { boot: true, totalMiB, bebasMiB: Math.round(mem.MemFree || 0),
    tersediaMiB, terpakaiMiB,
    persenTerpakai: totalMiB ? Math.round(1000 * terpakaiMiB / totalMiB) / 10 : null,
    buffersMiB: Math.round(mem.Buffers || 0), cachedMiB: Math.round(mem.Cached || 0),
    overlay, swap: swaps,
    zram: { perangkat: zramSwap ? zramSwap.perangkat : "/dev/zram0",
      aktif: !!zramSwap,
      ukuranMiB: zramSwap ? zramSwap.ukuranMiB
        : (Number(diskLine) ? MiB(Number(diskLine)) : null),
      terpakaiMiB: zramSwap ? zramSwap.terpakaiMiB : 0,
      algoritma: (algoLine.match(/\[([^\]]+)\]/) || [])[1] || algoLine.trim() || null } };
}
async function guestRam() {
  if (!vm) return { boot: false, totalMiB: null, bebasMiB: null, tersediaMiB: null,
    terpakaiMiB: null, persenTerpakai: null, overlay: null, swap: [],
    zram: { perangkat: "/dev/zram0", aktif: false, ukuranMiB: null, terpakaiMiB: 0, algoritma: null },
    catatan: "VM belum boot; status tidak mem-boot VM hanya untuk mengukur" };
  const r = await execGuest("host",
    "cat /proc/meminfo; echo ===SWAPS===; cat /proc/swaps; echo ===ZRAM===; " +
    "cat /sys/block/zram0/disksize 2>/dev/null; cat /sys/block/zram0/comp_algorithm 2>/dev/null; " +
    "echo ===DF===; df -k / 2>/dev/null | tail -1",
    15000);
  if (!r.ok) return { boot: true, error: r.error || "exec guest gagal",
    totalMiB: null, terpakaiMiB: null, persenTerpakai: null, swap: [], zram: null };
  return parseGuestRam(r.stdout);
}
const ramStepUp = cur => RAM_STEPS.find(s => s > cur) ?? cur;
const ramStepDown = cur => [...RAM_STEPS].reverse().find(s => s < cur) ?? cur;
function rekomendasiRam(host, guest) {
  const cur = guestRamMiB;
  if (guest.boot && guest.persenTerpakai != null && guest.persenTerpakai > 85) {
    const naik = ramStepUp(cur), tambah = naik - cur;
    if (naik === cur)
      return { rekomendasiMiB: cur, alasan: `guest terpakai ${guest.persenTerpakai}% tapi sudah di langkah maksimum ${cur} MiB` };
    if (host.bebasMiB > 2 * tambah)
      return { rekomendasiMiB: naik, alasan: `guest terpakai ${guest.persenTerpakai}% (>85%) dan host bebas ${host.bebasMiB} MiB > 2x tambahan ${tambah} MiB` };
    return { rekomendasiMiB: cur, alasan: `guest terpakai ${guest.persenTerpakai}% (>85%) tapi host bebas ${host.bebasMiB} MiB tidak > 2x tambahan ${tambah} MiB; tidak dinaikkan` };
  }
  if (host.persenBebas < 15 && cur > RAM_STEPS[0]) {
    const turun = ramStepDown(cur);
    // Jangan turunkan bila pemakaian guest saat ini diproyeksikan >75% di
    // langkah bawah: terukur boot+pasang ulang paket bawaan di 256 MiB
    // thrash >600 detik, sedangkan di 384 MiB selesai 52 detik.
    if (guest.boot && guest.terpakaiMiB != null && guest.terpakaiMiB > 0.75 * turun)
      return { rekomendasiMiB: cur,
        alasan: `host bebas ${host.persenBebas}% (<15%) tapi guest terpakai ${guest.terpakaiMiB} MiB = ${Math.round(100 * guest.terpakaiMiB / turun)}% dari langkah bawah ${turun} MiB; diturunkan akan thrash, alokasi dipertahankan` };
    return { rekomendasiMiB: turun,
      alasan: `host bebas ${host.persenBebas}% (<15%)` +
        (guest.boot ? `, guest terpakai ${guest.persenTerpakai}%` : ", guest belum boot (berdasar host saja)") };
  }
  return { rekomendasiMiB: cur,
    alasan: guest.boot
      ? `guest terpakai ${guest.persenTerpakai}%, host bebas ${host.persenBebas}%: alokasi ${cur} MiB cukup`
      : `guest belum boot, host bebas ${host.persenBebas}%: pertahankan ${cur} MiB` };
}
async function ramStatus() {
  const host = hostRam(), guest = await guestRam();
  const rek = rekomendasiRam(host, guest);
  return { waktu: new Date().toISOString(), mode: ramMode, alokasiMiB: guestRamMiB,
    langkahMiB: RAM_STEPS, vmHidup: !!vm, host, guest,
    zram: { targetMiB: zramTargetMiB(), algoritmaTarget: osSettings.linux.zramAlgo, menungguBoot: zramPending,
      penerapanTerakhir: zramTerakhir },
    overlay: { capTargetMiB: Math.max(512, guestRamMiB * 2),
      penerapanTerakhir: overlayTerakhir,
      catatan: "cap tmpfs overlay upper; backing RAM+zram guest" },
    setupTerakhir,
    rekomendasiMiB: rek.rekomendasiMiB, alasanRekomendasi: rek.alasan,
    keputusanTerakhir: ramLastDecision,
    intervalEvaluasiDetik: RAM_INTERVAL_MS / 1000, cooldownDetik: RAM_COOLDOWN_MS / 1000,
    catatan: "Host dari os.totalmem/freemem; guest dari /proc/meminfo + /proc/swaps. " +
      "Mode manual = tidak restart sendiri; mode auto dievaluasi berkala. " +
      "Perubahan alokasi me-restart VM (antrean serial, tidak memotong exec) dan boot malas pada perintah berikutnya." };
}
function enqueueVmRestart(alokasiBaruMiB, paksaRestart) {
  const run = async () => {
    const dariMiB = guestRamMiB, vmHidupSebelumnya = !!vm;
    if (alokasiBaruMiB != null && alokasiBaruMiB === guestRamMiB && !paksaRestart)
      return { berubah: false, dariMiB, keMiB: guestRamMiB, vmHidupSebelumnya };
    if (alokasiBaruMiB != null) guestRamMiB = alokasiBaruMiB;
    vm = null; vmBootMs = null; vmNeedsSetup = true; zramPending = true;
    // Sesi PTY lama menunjuk VM lama; tutup agar shell membuka sesi baru.
    try {
      for (const sess of ptySessions.values()) {
        sess.ended = true;
        try { await Promise.race([sess.pty.close(),
          new Promise(r => setTimeout(r, 2000))]); } catch {}
      }
      ptySessions.clear();
    } catch {}
    return { berubah: true, dariMiB, keMiB: guestRamMiB, vmHidupSebelumnya };
  };
  const p = vmQueue.then(run, run);
  vmQueue = p.catch(() => {});
  return p;
}
async function applyRamTarget(targetMiB, sumber, alasan) {
  const r = await enqueueVmRestart(targetMiB, false);
  const aksi = !r.berubah ? "tetap" : (r.keMiB > r.dariMiB ? "naik" : "turun");
  ramLastDecision = { waktu: new Date().toISOString(), sumber, aksi,
    dariMiB: r.dariMiB, keMiB: r.keMiB,
    alasan: alasan || (r.berubah ? "target manual" : "target sama dengan alokasi saat ini") };
  if (!r.berubah)
    return { ok: true, berubah: false, mode: ramMode, alokasiMiB: guestRamMiB,
      pemberitahuan: `RAM guest tetap ${guestRamMiB} MiB (target sama), VM tidak di-restart.` };
  ramLastChangeAt = Date.now();
  osSettings.linux.ramMiB = guestRamMiB; osSettings.linux.ramMode = ramMode;
  saveOsSettings().catch(() => {});
  const pemberitahuan = `RAM guest diubah ${r.dariMiB} -> ${r.keMiB} MiB; VM di-restart ` +
    `(boot pada perintah berikutnya, paket tersimpan dipasang ulang, zram target ${zramTargetMiB()} MiB).`;
  await addNotif(`RAM guest ${r.keMiB} MiB`, pemberitahuan, "system").catch(() => {});
  return { ok: true, berubah: true, mode: ramMode,
    alokasiSebelumnyaMiB: r.dariMiB, alokasiMiB: r.keMiB,
    vmHidupSebelumnya: r.vmHidupSebelumnya, zramTargetMiB: zramTargetMiB(),
    pemberitahuan, keputusanTerakhir: ramLastDecision };
}
async function evaluateRamAuto() {
  if (ramEvaluating) return ramLastDecision;
  ramEvaluating = true;
  try {
    const host = hostRam(), guest = await guestRam();
    const cur = guestRamMiB, rek = rekomendasiRam(host, guest);
    const catat = (aksi, keMiB, alasan) => (ramLastDecision = {
      waktu: new Date().toISOString(), sumber: "auto", aksi, dariMiB: cur, keMiB, alasan,
      hostBebasMiB: host.bebasMiB, hostPersenBebas: host.persenBebas,
      guestPersenTerpakai: guest.persenTerpakai });
    if (rek.rekomendasiMiB === cur) return catat("tetap", cur, rek.alasan);
    // Konflik: guest sesak tapi host juga sesak -> jangan turunkan (OOM guest),
    // jangan naikkan (host tidak sanggup). Rekomendasi turun hanya dari host.
    if (rek.rekomendasiMiB < cur && guest.boot && guest.persenTerpakai > 85)
      return catat("konflik", cur,
        `host bebas ${host.persenBebas}% (<15%) tapi guest terpakai ${guest.persenTerpakai}% (>85%); alokasi dipertahankan agar guest tidak OOM`);
    const sisaCooldown = RAM_COOLDOWN_MS - (Date.now() - ramLastChangeAt);
    if (ramLastChangeAt && sisaCooldown > 0)
      return catat("cooldown", cur,
        `${rek.alasan}; perubahan ditunda cooldown ${Math.ceil(sisaCooldown / 1000)} detik lagi`);
    const hasil = await applyRamTarget(rek.rekomendasiMiB, "auto", rek.alasan);
    return hasil.keputusanTerakhir || ramLastDecision;
  } finally { ramEvaluating = false; }
}

/* ---------- filesystem persisten bersama ---------- */
async function ensureData() {
  await mkdir(dataDir, { recursive: true });
  for (const d of ["Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video", "updates", "packages", "icons"])
    await mkdir(join(dataDir, d), { recursive: true });
}
function safePath(rel) {
  rel = String(rel ?? "").replace(/\\/g, "/");
  if (rel.includes("\0")) throw Object.assign(new Error("path tidak valid"), { code: 400 });
  const clean = rel.split("/").filter(p => p && p !== ".");
  if (clean.some(p => p === ".."))
    throw Object.assign(new Error("path traversal ditolak"), { code: 400 });
  const abs = resolve(dataDir, ...clean);
  if (abs !== dataDir && !abs.startsWith(dataDir + sep))
    throw Object.assign(new Error("di luar folder data"), { code: 400 });
  return { abs, rel: clean.join("/") };
}
async function safeExisting(rel) {
  const { abs, rel: clean } = safePath(rel);
  const real = await realpath(abs); // lempar ENOENT bila tidak ada
  const realData = await realpath(dataDir);
  if (real !== realData && !real.startsWith(realData + sep))
    throw Object.assign(new Error("symlink keluar folder data ditolak"), { code: 400 });
  return { abs: real, rel: clean };
}
async function listFiles(rel) {
  const { abs, rel: clean } = await safeExisting(rel || "");
  const entries = await readdir(abs, { withFileTypes: true });
  const items = [];
  for (const e of entries.sort((a, b) => a.name.localeCompare(b.name))) {
    const st = await stat(join(abs, e.name)).catch(() => null);
    items.push({
      nama: e.name, path: clean ? clean + "/" + e.name : e.name,
      folder: e.isDirectory(), ukuran: st ? st.size : 0,
      diubah: st ? st.mtime.toISOString() : null,
    });
  }
  return { path: clean, items };
}

/* ---------- notifikasi sistem persisten ---------- */
const notifFile = join(dataDir, "notifications.json");
async function readNotifs() {
  try { const d = JSON.parse(await readFile(notifFile, "utf8"));
    return Array.isArray(d.notifikasi) ? d.notifikasi : []; } catch { return []; }
}
async function writeNotifs(list) {
  await ensureData();
  await writeFile(notifFile, JSON.stringify({ notifikasi: list.slice(0, 100) }, null, 2), "utf8");
}
async function addNotif(judul, isi, app) {
  const list = await readNotifs();
  const now = Date.now();
  // dedupe kejadian sama dalam 60 detik (mis. backend mati terdeteksi berulang)
  if (list.some(n => n.judul === judul && now - Date.parse(n.waktu) < 60000)) return list;
  list.unshift({ id: now.toString(36) + Math.random().toString(36).slice(2, 7),
    judul: String(judul).slice(0, 120), isi: String(isi || "").slice(0, 300),
    app: String(app || ""), waktu: new Date(now).toISOString(), dibaca: false });
  await writeNotifs(list);
  return list;
}
async function fileInfo(rel) {
  const { abs, rel: clean } = await safeExisting(rel || "");
  const st = await stat(abs);
  const folder = st.isDirectory();
  let ukuran = st.size, berkas = 0;
  if (folder) {
    ukuran = await dirSize(abs);
    const walk = async d => {
      for (const e of await readdir(d, { withFileTypes: true }).catch(() => [])) {
        if (e.isDirectory()) await walk(join(d, e.name));
        else if (e.isFile()) berkas++;
      }
    };
    await walk(abs);
  }
  return { nama: clean.split("/").pop() || "data", path: clean, folder,
    ekstensi: folder ? "" : extname(clean).toLowerCase(), ukuran, berkas,
    diubah: st.mtime.toISOString(), dibuat: st.birthtime.toISOString() };
}
function validName(name) {
  name = String(name || "").trim();
  if (!name || name === "." || name === ".." || /[\\/\0]/.test(name))
    throw Object.assign(new Error("nama tidak valid"), { code: 400 });
  return name;
}
async function uniqueDest(dirAbs, nama) {
  const ext = extname(nama), base = ext ? nama.slice(0, -ext.length) : nama;
  let cand = nama, i = 1;
  for (;;) {
    try { await stat(join(dirAbs, cand)); } catch { return cand; }
    cand = `${base} (${i++})${ext}`;
  }
}

/* ---------- paket Alpine asli ---------- */
async function installedPackages() {
  const r = await execGuest("alpine", "cat /lib/apk/db/installed");
  const pkgs = [];
  for (const block of String(r.stdout || "").split(/\n\n+/)) {
    const get = k => (block.match(new RegExp("^" + k + ":(.*)$", "m")) || [])[1] || "";
    if (get("P")) pkgs.push({ nama: get("P"), versi: get("V"), deskripsi: get("T"),
      ukuran: Number(get("I")) || 0, inti: PKG_CORE.has(get("P")) });
  }
  return pkgs.sort((a, b) => a.nama.localeCompare(b.nama));
}
function validPkg(name) {
  name = String(name || "").trim().toLowerCase();
  if (!PKG_RE.test(name) || name.includes(".."))
    throw Object.assign(new Error("nama paket tidak valid"), { code: 400 });
  return name;
}
/* ---------- APK: parse zip + antrean install persisten ---------- */
function parseApk(buf) {
  const info = { zipValid: false, entri: 0, manifest: false, dex: [], abi: [],
    arsc: false, tandaTangan: [] };
  let eocd = -1;
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 65558); i--)
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break; }
  if (eocd < 0) return info;
  const count = buf.readUInt16LE(eocd + 10);
  let off = buf.readUInt32LE(eocd + 16);
  info.zipValid = true; info.entri = count;
  for (let n = 0; n < count && off + 46 <= buf.length; n++) {
    if (buf.readUInt32LE(off) !== 0x02014b50) break;
    const nameLen = buf.readUInt16LE(off + 28);
    const extraLen = buf.readUInt16LE(off + 30);
    const commentLen = buf.readUInt16LE(off + 32);
    const name = buf.toString("utf8", off + 46, off + 46 + nameLen);
    if (name === "AndroidManifest.xml") info.manifest = true;
    if (/^classes\d*\.dex$/.test(name)) info.dex.push(name);
    const abi = name.match(/^lib\/([^/]+)\//);
    if (abi && !info.abi.includes(abi[1])) info.abi.push(abi[1]);
    if (name === "resources.arsc") info.arsc = true;
    if (/^META-INF\/.+\.(RSA|DSA|EC|SF)$/i.test(name)) info.tandaTangan.push(name);
    off += 46 + nameLen + extraLen + commentLen;
  }
  // Label/package/versi asli dari AndroidManifest biner + resources.arsc.
  const meta = apkMetaBuf(buf);
  info.label = meta.label;
  info.packageId = meta.packageId || null;
  info.versi = meta.versi;
  info.versionCode = meta.versionCode;
  info.ikonPath = meta.ikonPath;
  return info;
}

/* ---------- metadata APK asli (AXML + resources.arsc) ----------
   Paritas backend-rust/src/apkmeta.rs: label literal & label resource
   (@string/app_name), ikon raster densitas tertinggi, package/versi.
   Berkas di disk dibaca per rentang (tail+central dir+entri), APK
   100 MB tidak dimuat utuh hanya untuk labelnya. */
function zipEntriesDariCentral(cd, jumlah) {
  const out = [];
  let off = 0;
  for (let n = 0; n < jumlah && off + 46 <= cd.length; n++) {
    if (cd.readUInt32LE(off) !== 0x02014b50) break;
    const nl = cd.readUInt16LE(off + 28), el = cd.readUInt16LE(off + 30),
      cl = cd.readUInt16LE(off + 32);
    out.push({ nama: cd.toString("utf8", off + 46, off + 46 + nl),
      metode: cd.readUInt16LE(off + 10),
      kompres: cd.readUInt32LE(off + 20), ukuran: cd.readUInt32LE(off + 24),
      mode: cd.readUInt32LE(off + 38) >>> 16,
      lokal: cd.readUInt32LE(off + 42) });
    off += 46 + nl + el + cl;
  }
  return out;
}
function cariEocd(tail) {
  for (let i = tail.length - 22; i >= 0; i--)
    if (tail.readUInt32LE(i) === 0x06054b50)
      return { jumlah: tail.readUInt16LE(i + 10),
        cdUkuran: tail.readUInt32LE(i + 12), cdOffset: tail.readUInt32LE(i + 16) };
  return null;
}
function ekstrakEntriDariBuf(buf, e, maks) {
  if (!e || e.ukuran > maks || e.lokal + 30 > buf.length) return null;
  if (buf.readUInt32LE(e.lokal) !== 0x04034b50) return null;
  const mulai = e.lokal + 30 + buf.readUInt16LE(e.lokal + 26)
    + buf.readUInt16LE(e.lokal + 28);
  const mentah = buf.subarray(mulai, mulai + e.kompres);
  try {
    if (e.metode === 0) return Buffer.from(mentah);
    if (e.metode === 8) return inflateRawSync(mentah, { maxOutputLength: maks });
  } catch {}
  return null;
}
function stringPool(b, o) {
  const out = [];
  if (o + 28 > b.length) return out;
  const hs = b.readUInt16LE(o + 2), jumlah = b.readUInt32LE(o + 8),
    flags = b.readUInt32LE(o + 16), mulai = b.readUInt32LE(o + 20);
  const utf8 = !!(flags & 0x100);
  for (let i = 0; i < jumlah; i++) {
    const rel = b.readUInt32LE(o + hs + i * 4);
    let p = o + mulai + rel;
    if (utf8) {
      const bacaLen = () => {
        let v = b[p++];
        if (v & 0x80) v = ((v & 0x7f) << 8) | b[p++];
        return v;
      };
      bacaLen();
      const len = bacaLen();
      out.push(b.toString("utf8", p, p + len));
    } else {
      let len = b.readUInt16LE(p); p += 2;
      if (len & 0x8000) { len = ((len & 0x7fff) << 16) | b.readUInt16LE(p); p += 2; }
      out.push(b.toString("utf16le", p, p + len * 2));
    }
  }
  return out;
}
function parseAxml(b) {
  const elemen = [];
  let strings = [], resmap = [];
  let o = b.length >= 4 ? b.readUInt16LE(2) : 8;
  while (o + 8 <= b.length) {
    const tipe = b.readUInt16LE(o), ukuran = b.readUInt32LE(o + 4);
    if (ukuran < 8) break;
    if (tipe === 0x0001) strings = stringPool(b, o);
    else if (tipe === 0x0180) {
      resmap = [];
      for (let i = 0; i < (ukuran - 8) / 4; i++)
        resmap.push(b.readUInt32LE(o + 8 + i * 4));
    } else if (tipe === 0x0102) {
      const nama = strings[b.readUInt32LE(o + 20)] || "";
      const astart = b.readUInt16LE(o + 24),
        asize = Math.max(20, b.readUInt16LE(o + 26)),
        acount = b.readUInt16LE(o + 28);
      const attrs = [];
      for (let i = 0; i < acount; i++) {
        const a = o + 16 + astart + i * asize;
        if (a + 20 > b.length) break;
        const an = b.readUInt32LE(a + 4), raw = b.readUInt32LE(a + 8);
        attrs.push({ nama: strings[an] || "", resId: resmap[an] || 0,
          raw: raw === 0xffffffff ? null : (strings[raw] ?? null),
          tipe: b[a + 15], data: b.readUInt32LE(a + 16) });
      }
      elemen.push({ nama, attrs });
    }
    o += ukuran;
  }
  return elemen;
}
function parseArsc(b) {
  const arsc = { global: [], nilai: new Map() };
  let o = b.length >= 4 ? b.readUInt16LE(2) : 12;
  while (o + 8 <= b.length) {
    const tipe = b.readUInt16LE(o), hs = b.readUInt16LE(o + 2),
      ukuran = b.readUInt32LE(o + 4);
    if (ukuran < 8) break;
    if (tipe === 0x0001) arsc.global = stringPool(b, o);
    else if (tipe === 0x0200) {
      const pid = b.readUInt32LE(o + 8);
      let p = o + hs;
      const akhir = Math.min(o + ukuran, b.length);
      while (p + 8 <= akhir) {
        const t = b.readUInt16LE(p), ths = b.readUInt16LE(p + 2),
          tsz = b.readUInt32LE(p + 4);
        if (tsz < 8) break;
        if (t === 0x0201) { // ResTable_type (spec = 0x0202)
          const tid = b[p + 8], flags = b[p + 9],
            ec = b.readUInt32LE(p + 12), es = b.readUInt32LE(p + 16),
            cfg = p + 20;
          const bahasa = b.toString("ascii", cfg + 8, cfg + 10)
            .replace(/\0/g, "");
          const densitas = cfg + 16 <= b.length ? b.readUInt16LE(cfg + 14) : 0;
          const entri = [];
          if (flags & 0x01) { // sparse
            for (let i = 0; i < ec; i++) {
              const q = p + ths + i * 4;
              entri.push([b.readUInt16LE(q), b.readUInt16LE(q + 2) * 4]);
            }
          } else if (flags & 0x02) { // offset16
            for (let i = 0; i < ec; i++) {
              const off = b.readUInt16LE(p + ths + i * 2);
              if (off !== 0xffff) entri.push([i, off * 4]);
            }
          } else {
            for (let i = 0; i < ec; i++) {
              const off = b.readUInt32LE(p + ths + i * 4);
              if (off !== 0xffffffff) entri.push([i, off]);
            }
          }
          for (const [idx, off] of entri) {
            const e = p + es + off;
            if (e + 16 > b.length) continue;
            if (b.readUInt16LE(e + 2) & 0x0001) continue; // complex/map
            const kunci = pid + "/" + tid + "/" + idx;
            if (!arsc.nilai.has(kunci)) arsc.nilai.set(kunci, []);
            arsc.nilai.get(kunci).push({ bahasa, densitas,
              tipe: b[e + 11], data: b.readUInt32LE(e + 12) });
          }
        }
        p += tsz;
      }
    }
    o += ukuran;
  }
  return arsc;
}
function arscResolusi(arsc, resId, kedalaman = 0) {
  if (kedalaman > 5) return [];
  const kunci = (resId >>> 24) + "/" + ((resId >>> 16) & 0xff) + "/" + (resId & 0xffff);
  const out = [];
  for (const n of arsc.nilai.get(kunci) || []) {
    if (n.tipe === 0x03)
      out.push({ bahasa: n.bahasa, densitas: n.densitas,
        nilai: arsc.global[n.data] || "" });
    else if (n.tipe === 0x01)
      for (const r of arscResolusi(arsc, n.data, kedalaman + 1))
        out.push({ bahasa: r.bahasa || n.bahasa,
          densitas: r.densitas || n.densitas, nilai: r.nilai });
  }
  return out;
}
function metaDariManifestArsc(manifest, arscBuf) {
  const meta = { packageId: "", label: "", versi: "", versionCode: 0,
    ikonPath: "", ikonBytes: null, ikonMime: "" };
  if (!manifest) return meta;
  let labelRes = 0, ikonRes = 0;
  for (const { nama, attrs } of parseAxml(manifest)) {
    for (const a of attrs) {
      if (nama === "manifest" && a.nama === "package") meta.packageId = a.raw || "";
      else if (nama === "manifest" && a.nama === "versionName") meta.versi = a.raw || "";
      else if (nama === "manifest" && a.nama === "versionCode") meta.versionCode = a.data;
      else if (nama === "application" && a.nama === "label") {
        if (a.tipe === 0x01) labelRes = a.data;
        else if (a.raw) meta.label = a.raw.trim();
      } else if (nama === "application" && (a.nama === "icon" || a.nama === "roundIcon")) {
        if (a.tipe === 0x01 && (!ikonRes || a.nama === "icon")) ikonRes = a.data;
        else if (a.raw && !meta.ikonPath) meta.ikonPath = a.raw;
      }
      if (nama === "application" && a.resId === 0x01010001 && a.tipe === 0x01)
        labelRes = a.data;
      if (nama === "application" && a.resId === 0x01010002 && a.tipe === 0x01)
        ikonRes = a.data;
    }
  }
  if (arscBuf) {
    const arsc = parseArsc(arscBuf);
    if (!meta.label && labelRes) {
      const skor = bahasa => bahasa === "id" || bahasa === "in" ? 0
        : bahasa === "" ? 1 : bahasa === "en" ? 2 : 3;
      const kandidat = arscResolusi(arsc, labelRes)
        .filter(k => k.nilai.trim())
        .sort((x, y) => skor(x.bahasa) - skor(y.bahasa));
      if (kandidat.length) meta.label = kandidat[0].nilai.trim();
    }
    if (ikonRes) {
      const kandidat = arscResolusi(arsc, ikonRes)
        .filter(k => /\.(png|webp|jpe?g)$/i.test(k.nilai))
        .sort((x, y) => (y.densitas || 160) - (x.densitas || 160));
      if (kandidat.length) meta.ikonPath = kandidat[0].nilai;
    }
  }
  return meta;
}
function lengkapiIkonMeta(meta, bytes) {
  if (bytes && bytes.length) {
    meta.ikonBytes = bytes;
    meta.ikonMime = /\.webp$/i.test(meta.ikonPath) ? "image/webp"
      : /\.jpe?g$/i.test(meta.ikonPath) ? "image/jpeg" : "image/png";
  }
  return meta;
}
function apkMetaBuf(buf) {
  const kosong = { packageId: "", label: "", versi: "", versionCode: 0,
    ikonPath: "", ikonBytes: null, ikonMime: "" };
  if (!buf || buf.length < 22) return kosong;
  const eocd = cariEocd(buf.subarray(Math.max(0, buf.length - 65558)));
  if (!eocd) return kosong;
  const entries = zipEntriesDariCentral(
    buf.subarray(eocd.cdOffset, eocd.cdOffset + eocd.cdUkuran), eocd.jumlah);
  const cari = nama => entries.find(e => e.nama === nama);
  const meta = metaDariManifestArsc(
    ekstrakEntriDariBuf(buf, cari("AndroidManifest.xml"), 8 * 1024 * 1024),
    ekstrakEntriDariBuf(buf, cari("resources.arsc"), 64 * 1024 * 1024));
  if (meta.ikonPath)
    lengkapiIkonMeta(meta,
      ekstrakEntriDariBuf(buf, cari(meta.ikonPath), 4 * 1024 * 1024));
  return meta;
}
async function apkMetaFile(path) {
  const kosong = { packageId: "", label: "", versi: "", versionCode: 0,
    ikonPath: "", ikonBytes: null, ikonMime: "" };
  let handle;
  try {
    handle = await open(path, "r");
    const total = (await handle.stat()).size;
    const tailLen = Math.min(total, 65558);
    const tail = Buffer.alloc(tailLen);
    await handle.read(tail, 0, tailLen, total - tailLen);
    const eocd = cariEocd(tail);
    if (!eocd || eocd.cdUkuran > 32 * 1024 * 1024) return kosong;
    const cd = Buffer.alloc(eocd.cdUkuran);
    await handle.read(cd, 0, eocd.cdUkuran, eocd.cdOffset);
    const entries = zipEntriesDariCentral(cd, eocd.jumlah);
    const ambil = async (e, maks) => {
      if (!e || e.ukuran > maks) return null;
      const kepala = Buffer.alloc(30);
      await handle.read(kepala, 0, 30, e.lokal);
      if (kepala.readUInt32LE(0) !== 0x04034b50) return null;
      const mulai = e.lokal + 30 + kepala.readUInt16LE(26)
        + kepala.readUInt16LE(28);
      const mentah = Buffer.alloc(e.kompres);
      await handle.read(mentah, 0, e.kompres, mulai);
      try {
        if (e.metode === 0) return mentah;
        if (e.metode === 8)
          return inflateRawSync(mentah, { maxOutputLength: maks });
      } catch {}
      return null;
    };
    const cari = nama => entries.find(e => e.nama === nama);
    const meta = metaDariManifestArsc(
      await ambil(cari("AndroidManifest.xml"), 8 * 1024 * 1024),
      await ambil(cari("resources.arsc"), 64 * 1024 * 1024));
    if (meta.ikonPath)
      lengkapiIkonMeta(meta, await ambil(cari(meta.ikonPath), 4 * 1024 * 1024));
    return meta;
  } catch { return kosong; }
  finally { await handle?.close().catch(() => {}); }
}
const NAMA_DIKENAL = {
  "org.fdroid.fdroid": "F-Droid", "com.aurora.store": "Aurora Store",
  "org.schabi.newpipe": "NewPipe",
  "com.google.android.gms": "microG Services",
  "com.google.android.gsf": "microG Services Framework Proxy",
  "com.android.vending": "microG Companion",
};
function labelTerbaik(meta, tampil, packageId, namaFile) {
  if (meta?.label?.trim()) return meta.label.trim();
  const t = String(tampil || "").trim();
  if (t && !/\.apk$/i.test(t)
      && !/^[a-zA-Z][\w]*(\.[a-zA-Z][\w]*)+$/.test(t)
      && t !== stemBerkas(namaFile)) return t;
  return NAMA_DIKENAL[packageId] || packageId || stemBerkas(namaFile);
}
async function simpanIkonApk(id, meta) {
  if (!meta?.ikonBytes?.length || !id) return "";
  const aman = String(id).replace(/[^A-Za-z0-9._-]/g, "_");
  const ext = meta.ikonMime === "image/webp" ? "webp"
    : meta.ikonMime === "image/jpeg" ? "jpg" : "png";
  try {
    await mkdir(join(dataDir, "icons"), { recursive: true });
    await writeFile(join(dataDir, "icons", aman + "." + ext), meta.ikonBytes);
    return "/api/apps/icon?id=" + aman;
  } catch { return ""; }
}
async function readQueue() {
  const d = await readJsonFile(queueFile, { antrean: [] });
  return Array.isArray(d.antrean) ? d.antrean : [];
}
async function writeQueue(antrean) {
  await ensureData();
  await writeFile(queueFile, JSON.stringify({ antrean }, null, 2), "utf8");
}
async function queueAdd(entry) {
  const q = await readQueue();
  const i = q.findIndex(x => x.nama === entry.nama);
  if (i >= 0) q[i] = { ...q[i], ...entry }; else q.push(entry);
  await writeQueue(q);
  return q;
}

/* ---------- Tinydroid: jembatan asli ke subsistem Android ----------
   Bundel AsterOS = Tinydroid 0.11.1 (Apache 2.0); 0.11.4+ PolyForm
   Noncommercial (tidak ada 0.11.2/0.11.3), jadi install mengambil
   paket bundel asteros-tinydroid-v0.1.2.tar.gz (ELF Linux + PE Windows
   + image + LICENSE.txt/NOTICE.txt + ASTEROS-BUNDEL.txt dari aset
   resmi zhinea v0.11.1), bukan 0.11.5/paket lama. Dijalankan sebagai
   proses anak backend: --serve PORT --net --no-stats --app APK.
   Satu device per komputer adalah cek anti-abuse bawaan Tinydroid;
   backend TIDAK mengakalinya — penolakan diteruskan apa adanya.
   Di Android (HP) Tinydroid tidak bisa jalan native: status jujur,
   install ditolak tanpa unduh sia-sia. Paritas backend Rust. */
const TD_VERSI = "0.11.1", TD_LISENSI = "Apache-2.0";
const TD_RILIS = "https://github.com/zhinea/tinydroid/releases/download/v0.11.1";
const TD_PAKET_BUNDEL = { berkas: "asteros-tinydroid-v0.1.2.tar.gz",
  ukuran: 58188785,
  sha256: "0eb237ddf7e6e5222f4a1c31b915587db39040ecea744da6563b55ac5efe4280",
  url: "https://github.com/Ruselmi/asteros/releases/download/v0.1.2/asteros-tinydroid-v0.1.2.tar.gz" };
const TD_ASSET = {
  windows: { berkas: "tinydroid-v0.11.1.zip", ukuran: 50438555,
    sha256: "2a6ef778321d822c03f8b4d494c85fa14d9ff1b1b44298524c5bdd0c2a58ce23" },
  windowsExe: { berkas: "tinydroid-v0.11.1.exe", ukuran: 17202688,
    sha256: "31bb9e4f3cc13810a9045bbb51dba6b2e4513b113ed34e9321959ef703595682" },
  linux: { berkas: "tinydroid-v0.11.1-linux-x86_64.tar.xz", ukuran: 37159720,
    sha256: "5992849816d796eb83c7177674d06cd50eda7677cad707b0b0c2a509f7609105" },
};
const TD_LICENSE = { berkas: "LICENSE.txt", ukuran: 11358,
  sha256: "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30" };
const TD_NOTICE = { berkas: "NOTICE.txt", ukuran: 188851,
  sha256: "5953510250715434c7e41fce7d601ecc40a7c40472252ce4840a378ed13f88c9" };
function platformHost() {
  const p = String(process.env.ASTER_PLATFORM || "").trim().toLowerCase();
  if (p) return p === "win32" || p === "win" ? "windows"
    : p === "darwin" ? "macos" : p;
  return process.platform === "win32" ? "windows"
    : process.platform === "darwin" ? "macos"
    : process.platform === "android" ? "android" : "linux";
}
const tinydroidDidukung = () => platformHost() !== "android";
function tdAsetPlatform() {
  return ["windows", "linux"].includes(platformHost())
    ? { ...TD_PAKET_BUNDEL } : null;
}
const tdAsetJson = a => ({ ...a, url: TD_RILIS + "/" + a.berkas });
function tdPaketInfo() {
  const terpilih = tdAsetPlatform();
  return { id: "tinydroid", versi: TD_VERSI, lisensi: TD_LISENSI,
    paketBundel: { ...TD_PAKET_BUNDEL,
      isi: "tinydroid/tinydroid (ELF) + tinydroid/tinydroid.exe (PE) + image/ + LICENSE.txt+NOTICE.txt + ASTEROS-BUNDEL.txt" },
    sumber: "Paket bundel AsterOS v0.1.2 dari aset resmi zhinea/tinydroid v0.11.1 (SHA256SUMS upstream di dalam paket)",
    asetTerpilih: terpilih ? { ...terpilih, platform: platformHost() } : null,
    aset: { windows: tdAsetJson(TD_ASSET.windows),
      windowsExe: tdAsetJson(TD_ASSET.windowsExe),
      linux: tdAsetJson(TD_ASSET.linux) },
    berkasLisensi: [tdAsetJson(TD_LICENSE), tdAsetJson(TD_NOTICE)] };
}
const tinydroidPort = () => Number(process.env.ASTER_TINYDROID_PORT || osSettings.android.servePort);
let tdProc = null, tdLog = [], tdLast = null; // {ok, alasan, waktu, apk}
let tdExtractPromise = null;
function tdBases() {
  const bases = [];
  const tambah = p => { if (p && !bases.includes(p)) bases.push(p); };
  tambah(process.env.ASTER_HOME);
  tambah(process.env.ASTER_PACKAGES_DIR);
  tambah(dataDir);
  tambah(dirname(dataDir));
  tambah(root);
  tambah(dirname(root));
  const exeDir = dirname(process.execPath);
  tambah(exeDir); // samping EXE (portable)
  tambah(join(exeDir, "AsterOS-data"));
  tambah(dirname(exeDir));
  tambah(process.cwd());
  if (process.env.LOCALAPPDATA) {
    tambah(join(process.env.LOCALAPPDATA, "AsterOS"));
    tambah(process.env.LOCALAPPDATA);
  }
  if (process.env.APPDATA) tambah(join(process.env.APPDATA, "AsterOS"));
  if (process.env.HOME) {
    tambah(join(process.env.HOME, ".local", "share", "AsterOS"));
    tambah(join(process.env.HOME, "AsterOS-data"));
    tambah(process.env.HOME);
  }
  return bases;
}
function tdNamaBinerUrut() {
  // Sadar platform: bundel berisi ELF+PE berdampingan; Windows memilih
  // tinydroid.exe dulu, Linux memilih ELF dulu.
  return platformHost() === "windows"
    ? ["tinydroid.exe", "tinydroid-v0.11.1.exe",
       "tinydroid-windows-x86_64/tinydroid.exe", "tinydroid",
       "tinydroid-linux-x86_64/tinydroid"]
    : ["tinydroid", "tinydroid-linux-x86_64/tinydroid",
       "tinydroid.exe", "tinydroid-v0.11.1.exe",
       "tinydroid-windows-x86_64/tinydroid.exe"];
}
async function berkasAda(p) {
  try { const st = await stat(p); return st.isFile() && st.size > 0; }
  catch { return false; }
}
async function findTinydroidRaw() {
  if (process.env.ASTER_TINYDROID) {
    const p = process.env.ASTER_TINYDROID.trim();
    if (await berkasAda(p)) return p;
    for (const sisa of tdNamaBinerUrut()) {
      const c = join(p, ...sisa.split("/"));
      if (await berkasAda(c)) return c;
    }
  }
  const sisaUrut = platformHost() === "windows"
    ? ["tinydroid/tinydroid.exe", "tinydroid/tinydroid-v0.11.1.exe",
       "tinydroid/tinydroid-windows-x86_64/tinydroid.exe",
       "tinydroid/tinydroid", "tinydroid/tinydroid-linux-x86_64/tinydroid",
       "tinydroid-linux-x86_64/tinydroid"]
    : ["tinydroid/tinydroid", "tinydroid/tinydroid-linux-x86_64/tinydroid",
       "tinydroid-linux-x86_64/tinydroid", "tinydroid/tinydroid.exe",
       "tinydroid/tinydroid-v0.11.1.exe",
       "tinydroid/tinydroid-windows-x86_64/tinydroid.exe"];
  for (const base of tdBases()) {
    for (const awalan of ["", "packages/", "runtime/", "runtime/packages/",
        "data/", "data/packages/", "AsterOS-data/", "AsterOS-data/data/",
        "AsterOS-data/data/packages/"]) {
      for (const sisa of sisaUrut) {
        const c = join(base, ...(awalan + sisa).split("/"));
        if (await berkasAda(c)) return c;
      }
    }
    for (const sisa of platformHost() === "windows"
        ? ["tinydroid.exe", "tinydroid-v0.11.1.exe", "tinydroid"]
        : ["tinydroid", "tinydroid.exe"]) {
      const c = join(base, sisa);
      if (await berkasAda(c)) return c;
    }
  }
  const dirs = [join(dataDir, "packages"), dataDir, join(root, "packages"), root,
    join(dirname(process.execPath), "AsterOS-data", "data", "packages"),
    dirname(process.execPath)];
  for (const dir of dirs) {
    let entries = [];
    try { entries = await readdir(dir, { withFileTypes: true }); } catch {}
    for (const e of entries.slice(0, 200)) {
      if (!e.name.toLowerCase().includes("tinydroid") || !e.isDirectory()) continue;
      for (const sisa of tdNamaBinerUrut()) {
        const c = join(dir, e.name, ...sisa.split("/"));
        if (await berkasAda(c)) return c;
      }
      let sub = [];
      try { sub = await readdir(join(dir, e.name), { withFileTypes: true }); } catch {}
      for (const e2 of sub.slice(0, 100)) {
        if (!e2.isDirectory()) continue;
        for (const sisa of tdNamaBinerUrut()) {
          const c = join(dir, e.name, e2.name, ...sisa.split("/"));
          if (await berkasAda(c)) return c;
        }
      }
    }
  }
  return null;
}
async function tdTarballCandidates() {
  const out = [], dirs = [];
  for (const base of tdBases())
    for (const sub of ["", "packages", "data/packages", "updates",
        "data/updates", "Unduhan", "data/Unduhan", "installer/dist",
        "runtime/packages", "AsterOS-data/data/packages"]) {
      const d = sub ? join(base, ...sub.split("/")) : base;
      if (!dirs.includes(d)) dirs.push(d);
    }
  for (const dir of dirs) {
    let entries = [];
    try { entries = await readdir(dir, { withFileTypes: true }); } catch {}
    for (const e of entries.slice(0, 300)) {
      const nama = e.name.toLowerCase();
      // Hanya bundel v0.1.2 / paket 0.11.1 / manual tanpa versi jelas;
      // bundel lama (0.11.5 PolyForm) tidak dipasang otomatis.
      const versiLama = nama.includes("0.11.4") || nama.includes("0.11.5")
        || (nama.startsWith("asteros-tinydroid") && !nama.includes("v0.1.2"));
      if (nama.includes("tinydroid") && !versiLama && e.isFile()
          && /\.(tar\.gz|tgz|tar\.xz|zip)$/.test(nama)) {
        const p = join(dir, e.name);
        if (!out.includes(p)) out.push(p);
      }
    }
  }
  const info = [];
  for (const p of out) {
    const st = await stat(p).catch(() => null);
    info.push({ p, resmi: /asteros-tinydroid-v0\.1\.2|tinydroid-v0\.11\.1/.test(p),
      mtime: st ? st.mtimeMs : 0 });
  }
  info.sort((a, b) => (b.resmi - a.resmi) || (b.mtime - a.mtime));
  return info.map(x => x.p);
}
const tdNamaAman = nama => {
  const n = String(nama).replace(/\\/g, "/");
  return !n.startsWith("/") && !n.includes(":")
    && !n.split("/").includes("..");
};
function tdSymlinkAman(induk, target) {
  if (target.startsWith("/") || target.includes(":")) return false;
  const bagian = [];
  for (const c of (induk + "/" + target.replace(/\\/g, "/")).split("/")) {
    if (!c || c === ".") continue;
    if (c === "..") { if (!bagian.pop()) return false; }
    else bagian.push(c);
  }
  return true;
}
function jalankanTar(args) {
  return new Promise((resolve, reject) => {
    const proc = spawn("tar", args, { stdio: ["ignore", "pipe", "pipe"] });
    let out = "", err = "";
    proc.stdout.on("data", d => { out += d; });
    proc.stderr.on("data", d => { err += d; });
    proc.on("error", e => reject(new Error("tar tidak bisa jalan: " + e.message)));
    proc.on("close", code => resolve({ code, out, err }));
  });
}
async function tdEkstrakZip(paket, temp) {
  const buf = await readFile(paket);
  const eocd = cariEocd(buf.subarray(Math.max(0, buf.length - 65558)));
  if (!eocd) throw new Error("zip tidak valid (EOCD tidak ditemukan)");
  const entries = zipEntriesDariCentral(
    buf.subarray(eocd.cdOffset, eocd.cdOffset + eocd.cdUkuran), eocd.jumlah);
  if (entries.length > 20000)
    throw new Error(`isi zip tidak wajar (${entries.length} entri)`);
  for (const e of entries) {
    const nama = e.nama.replace(/\\/g, "/");
    if (!nama) continue;
    if (!tdNamaAman(nama))
      throw new Error("entri zip tidak aman ditolak: " + nama);
    const tujuan = join(temp, ...nama.split("/"));
    if (nama.endsWith("/")) { await mkdir(tujuan, { recursive: true }); continue; }
    if (e.ukuran > 512 * 1024 * 1024)
      throw new Error("entri zip terlalu besar: " + nama);
    const isi = ekstrakEntriDariBuf(buf, e, 512 * 1024 * 1024);
    if (!isi) throw new Error("ekstrak entri zip gagal: " + nama);
    await mkdir(dirname(tujuan), { recursive: true });
    if ((e.mode & 0o170000) === 0o120000) {
      const target = isi.toString("utf8");
      const induk = nama.includes("/") ? nama.slice(0, nama.lastIndexOf("/")) : "";
      if (!tdSymlinkAman(induk, target))
        throw new Error(`symlink zip keluar folder tujuan ditolak: ${nama} -> ${target}`);
      if (process.platform !== "win32") await symlink(target, tujuan);
      else await writeFile(tujuan, isi);
    } else {
      await writeFile(tujuan, isi);
      if (process.platform !== "win32" && (e.mode & 0o777))
        await chmod(tujuan, e.mode & 0o777).catch(() => {});
    }
  }
}
async function tdCariBinerDi(dir, kedalaman = 0, hasil = []) {
  if (kedalaman > 3 || hasil.length > 50) return hasil;
  let entries = [];
  try { entries = await readdir(dir, { withFileTypes: true }); } catch {}
  for (const e of entries) {
    const nama = e.name.toLowerCase();
    if (e.isFile() && (nama === "tinydroid" || nama === "tinydroid.exe"
        || (nama.startsWith("tinydroid-v") && nama.endsWith(".exe"))))
      hasil.push(join(dir, e.name));
    else if (e.isDirectory())
      await tdCariBinerDi(join(dir, e.name), kedalaman + 1, hasil);
  }
  if (kedalaman === 0) {
    const windows = platformHost() === "windows";
    hasil.sort((a, b) => {
      const na = a.split(sep).pop().toLowerCase(),
        nb = b.split(sep).pop().toLowerCase();
      const salahA = windows ? !na.endsWith(".exe") : na.endsWith(".exe");
      const salahB = windows ? !nb.endsWith(".exe") : nb.endsWith(".exe");
      return (salahA - salahB)
        || (nb.includes("0.11.1") - na.includes("0.11.1"))
        || (a.split(sep).length - b.split(sep).length);
    });
    return hasil[0] || null;
  }
  return hasil;
}
async function tdEkstrakTar(paket, temp) {
  const daftar = await jalankanTar(["-tf", paket]);
  if (daftar.code !== 0)
    throw new Error("tar -tf gagal: " + daftar.err.trim().slice(0, 200));
  const namaEntri = daftar.out.split("\n").map(l => l.trim()).filter(Boolean);
  if (!namaEntri.length || namaEntri.length > 20000)
    throw new Error(`isi paket tidak wajar (${namaEntri.length} entri)`);
  for (const nama of namaEntri)
    if (!tdNamaAman(nama))
      throw new Error("entri paket tidak aman ditolak: " + nama);
  const verbose = await jalankanTar(["-tvf", paket]).catch(() => null);
  if (verbose && verbose.code === 0) {
    const lines = verbose.out.split("\n");
    for (let i = 0; i < lines.length; i++) {
      const tipe = lines[i][0];
      if (tipe === "h") throw new Error("paket berisi hardlink, ditolak");
      if (tipe === "l") {
        const target = (lines[i].split(" -> ")[1] || "").trim();
        const induk = namaEntri[i]?.includes("/")
          ? namaEntri[i].slice(0, namaEntri[i].lastIndexOf("/")) : "";
        if (!tdSymlinkAman(induk, target))
          throw new Error(`symlink paket keluar folder tujuan ditolak: ${namaEntri[i]} -> ${target}`);
      }
    }
  }
  const hasil = await jalankanTar(["-xf", paket, "-C", temp]);
  if (hasil.code !== 0) {
    // Ekstrak parsial (disk penuh dsb) tidak diterima; pengecualian
    // hanya kegagalan symlink Windows dengan biner utuh.
    const hanyaSymlink = platformHost() === "windows"
      && hasil.err.split("\n").filter(l => l.trim())
        .every(l => /symlink|link/i.test(l));
    const bin = await tdCariBinerDi(temp);
    const binerUtuh = bin
      && (await stat(bin).then(st => st.size > 1024 * 1024).catch(() => false));
    if (!(hanyaSymlink && binerUtuh))
      throw new Error("tar ekstrak gagal (parsial tidak diterima): "
        + hasil.err.trim().slice(0, 300));
  }
}
async function tdPastikanLisensi(dir) {
  for (const aset of [TD_LICENSE, TD_NOTICE]) {
    const tujuan = join(dir, aset.berkas);
    const ada = await sha256File(tujuan).catch(() => "");
    if (ada.toLowerCase() === aset.sha256) continue;
    const r = await fetch(TD_RILIS + "/" + aset.berkas,
      { signal: AbortSignal.timeout(30000) });
    if (!r.ok) throw new Error(`unduh ${aset.berkas} resmi gagal: HTTP ${r.status}`);
    await writeFile(tujuan, Buffer.from(await r.arrayBuffer()));
    const h = await sha256File(tujuan).catch(() => "");
    if (h.toLowerCase() !== aset.sha256) {
      await rm(tujuan, { force: true });
      throw new Error(`sha256 ${aset.berkas} resmi tidak cocok, berkas dibuang`);
    }
  }
}
async function ekstrakTinydroidPaket(paket) {
  const packages = join(dataDir, "packages");
  await mkdir(packages, { recursive: true });
  const temp = join(packages, ".tinydroid-extract-" + process.pid);
  await rm(temp, { recursive: true, force: true });
  await mkdir(temp, { recursive: true });
  try {
    const namaPaket = paket.split(sep).pop().toLowerCase();
    if (namaPaket.endsWith(".zip")) await tdEkstrakZip(paket, temp);
    else if (namaPaket.endsWith(".exe"))
      await cp(paket, join(temp, "tinydroid-v0.11.1.exe"));
    else await tdEkstrakTar(paket, temp);
    const binTemp = await tdCariBinerDi(temp);
    if (!binTemp)
      throw new Error("biner tinydroid tidak ada di hasil ekstrak " + paket);
    const sumber = dirname(binTemp), namaBiner = binTemp.split(sep).pop();
    const tujuan = join(packages, "tinydroid");
    await rm(tujuan, { recursive: true, force: true });
    if (sumber === temp) {
      await mkdir(tujuan, { recursive: true });
      for (const e of await readdir(temp))
        await rename(join(temp, e), join(tujuan, e));
    } else await rename(sumber, tujuan);
    const bin = join(tujuan, namaBiner);
    if (process.platform !== "win32") await chmod(bin, 0o755).catch(() => {});
    await tdPastikanLisensi(tujuan);
    const aset = tdAsetPlatform();
    await writeFile(join(tujuan, ".asteros-tinydroid.json"), JSON.stringify({
      versi: TD_VERSI, lisensi: TD_LISENSI,
      aset: aset ? aset.berkas : null,
      sha256Aset: aset ? aset.sha256 : null,
      paketSumber: paket, terpasangPada: new Date().toISOString(),
    }, null, 2), "utf8");
    return bin;
  } finally {
    await rm(temp, { recursive: true, force: true }).catch(() => {});
  }
}
async function findTinydroid() {
  const raw = await findTinydroidRaw();
  if (raw) return raw;
  if (!tinydroidDidukung()) return null;
  // Paket bundel lokal sudah ada tapi belum terekstrak: pasang otomatis
  // sekali. Kegagalan dicatat di penanda agar tidak diulang terus.
  const tarballs = await tdTarballCandidates();
  if (!tarballs.length) return null;
  const tarball = tarballs[0];
  const penanda = join(dataDir, "packages", ".tinydroid-extract-gagal");
  const st = await stat(tarball).catch(() => null);
  const sidik = `${tarball}|${st ? st.size : 0}|${st ? Math.floor(st.mtimeMs / 1000) : 0}`;
  try {
    if ((await readFile(penanda, "utf8")).trim() === sidik) return null;
  } catch {}
  if (!tdExtractPromise) {
    tdExtractPromise = (async () => {
      const lagi = await findTinydroidRaw();
      if (lagi) return lagi;
      try {
        const bin = await ekstrakTinydroidPaket(tarball);
        await rm(penanda, { force: true });
        return bin;
      } catch (e) {
        console.error("AsterOS: ekstrak otomatis Tinydroid gagal:", e.message);
        await mkdir(join(dataDir, "packages"), { recursive: true }).catch(() => {});
        await writeFile(penanda, sidik, "utf8").catch(() => {});
        return null;
      } finally { tdExtractPromise = null; }
    })();
  }
  return tdExtractPromise;
}
async function tinydroidVersion(bin) {
  // ASTEROS-BUNDEL.txt (nama berkas bundel tanpa versi), penanda
  // install, nama biner tinydroid-vX, lalu berkas sibling.
  let dir = dirname(bin);
  for (let i = 0; i < 2; i++) {
    try {
      const teks = await readFile(join(dir, "ASTEROS-BUNDEL.txt"), "utf8");
      for (const line of teks.split("\n")) {
        if (line.toLowerCase().startsWith("versi tinydroid")) {
          const v = (line.split(":")[1] || "").trim()
            .match(/^[\d.]+/)?.[0]?.replace(/\.$/, "");
          if (v) return v;
        }
      }
    } catch {}
    dir = dirname(dir);
  }
  try {
    const penanda = JSON.parse(await readFile(
      join(dirname(bin), ".asteros-tinydroid.json"), "utf8"));
    if (penanda.versi) return String(penanda.versi);
  } catch {}
  const nama = bin.split(sep).pop();
  const m = nama.match(/tinydroid-v([\d.]+)/);
  if (m) return m[1].replace(/\.$/, "");
  dir = dirname(bin);
  for (let i = 0; i < 3; i++) {
    try {
      for (const n of await readdir(dir)) {
        const mm = n.match(/tinydroid-v([\d.]+)/);
        if (mm) return mm[1].replace(/\.$/, "");
      }
    } catch {}
    dir = dirname(dir);
  }
  return "";
}
function tdVersiLebihBaruDariBundel(versi) {
  if (!versi) return false;
  const a = versi.split(".").map(x => parseInt(x, 10) || 0);
  const b = TD_VERSI.split(".").map(x => parseInt(x, 10) || 0);
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    if ((a[i] || 0) !== (b[i] || 0)) return (a[i] || 0) > (b[i] || 0);
  }
  return false;
}
async function tdFormatBiner(bin) {
  try {
    const h = await open(bin, "r");
    const buf = Buffer.alloc(4);
    await h.read(buf, 0, 4, 0);
    await h.close();
    if (buf[0] === 0x7f && buf.toString("ascii", 1, 4) === "ELF") return "elf";
    if (buf.toString("ascii", 0, 2) === "MZ") return "pe";
    if (buf.equals(Buffer.from([0xcf, 0xfa, 0xed, 0xfe]))
        || buf.equals(Buffer.from([0xfe, 0xed, 0xfa, 0xcf]))) return "mach-o";
  } catch {}
  return "tidak dikenal";
}
async function tdBisaJalan(bin) {
  const platform = platformHost();
  if (platform === "android")
    return { bisa: false, alasan:
      "Tinydroid tidak bisa berjalan native di HP Android; APK di HP dipasang lewat installer Android, bukan Tinydroid." };
  if (!bin) return { bisa: false, alasan: null };
  const format = await tdFormatBiner(bin);
  if ((platform === "linux" && format === "elf")
      || (platform === "windows" && format === "pe")
      || (platform === "macos" && format === "mach-o"))
    return { bisa: true, alasan: null, format };
  if (platform === "windows" && format === "elf")
    return { bisa: false, format, alasan:
      "Biner Tinydroid terdeteksi adalah biner Linux (ELF), tidak bisa dijalankan native di Windows; pasang paket bundel v0.1.2 lewat POST /api/android/tinydroid/install." };
  if (platform === "linux" && format === "pe")
    return { bisa: false, format, alasan:
      "Biner Tinydroid terdeteksi adalah executable Windows (PE), tidak bisa dijalankan native di Linux." };
  return { bisa: false, format, alasan:
    `Format biner Tinydroid (${format}) tidak cocok dengan platform ${platform}.` };
}
function tdJobTerakhir() {
  const jobs = [...dlJobs.values()].filter(j => j.jenis === "tinydroid");
  return jobs.length ? jobJson(jobs[jobs.length - 1]) : null;
}
async function tinydroidStatus() {
  const bin = await findTinydroid();
  const platform = platformHost();
  const didukung = platform !== "android";
  const { bisa, alasan, format } = await tdBisaJalan(bin);
  const berjalan = !!(tdProc && tdProc.exitCode === null);
  const versi = bin ? await tinydroidVersion(bin) : "";
  const perluGantiBundel = !!bin && tdVersiLebihBaruDariBundel(versi);
  const adaAset = !!tdAsetPlatform();
  const bisaInstall = didukung && adaAset && (!bin || perluGantiBundel);
  const jobInstall = tdJobTerakhir();
  const sedangInstall = jobInstall?.status === "mengunduh";
  const tarball = !bin ? (await tdTarballCandidates())[0] || null : null;
  return {
    terintegrasi: true, terdeteksi: !!bin, api: 30,
    platform, didukungPlatform: didukung,
    bisaInstall, perluInstall: bisaInstall, perluGantiBundel,
    versiBundel: TD_VERSI, lisensiBundel: TD_LISENSI,
    lisensi: perluGantiBundel
      ? "PolyForm-Noncommercial (terdeteksi); bundel AsterOS Apache-2.0"
      : TD_LISENSI,
    bisaDijalankan: bisa, alasanTidakBisa: alasan || null,
    formatBiner: bin ? format : null,
    paket: tdPaketInfo(), jobInstall,
    endpointInstall: "/api/android/tinydroid/install",
    tarballDitemukan: tarball,
    versi, biner: bin || null, berjalan,
    pid: berjalan ? tdProc.pid : null,
    port: tinydroidPort(),
    urlLayar: berjalan ? `http://127.0.0.1:${tinydroidPort()}/` : null,
    percobaanTerakhir: tdLast,
    pengaturan: { ...osSettings.android },
    diterapkanSaatStart: ["--serve (servePort)", "--adb (adbPort)", "--sim",
      "--locale", "--share", "--net"],
    hanyaSaran: { resolusi: osSettings.android.resolusi,
      dpi: osSettings.android.dpi,
      ramSaranMiB: osSettings.android.ramSaranMiB,
      catatan: "flag resolusi/DPI/RAM Tinydroid tidak terdokumentasi yang kami ketahui — tersimpan sebagai saran, TIDAK diklaim diterapkan" },
    log: tdLog.slice(-12),
    catatan: !didukung
      ? "Tinydroid tidak bisa berjalan native di HP Android, jadi paketnya tidak diunduh di sini. APK dipasang lewat installer Android HP; Tinydroid dipakai di AsterOS desktop (Linux/Windows)."
      : sedangInstall
        ? "Paket Tinydroid 0.11.1 sedang diunduh; progress asli ada di jobInstall (dan GET /api/downloads)."
        : perluGantiBundel
          ? `Tinydroid ${versi} terdeteksi, tetapi bundel AsterOS adalah 0.11.1 (Apache 2.0) karena 0.11.4+ berlisensi PolyForm Noncommercial (tidak ada 0.11.2/0.11.3). Tombol Pasang Tinydroid (POST /api/android/tinydroid/install) mengunduh paket bundel v0.1.2 dan memasangnya di data/packages/tinydroid.`
          : !bin && !adaAset
            ? `Belum ada paket bundel Tinydroid 0.11.1 untuk platform ${platform}; biner manual bisa ditunjuk lewat ASTER_TINYDROID.`
            : !bin
              ? "Biner Tinydroid belum terpasang. Tombol Pasang Tinydroid (POST /api/android/tinydroid/install) mengunduh paket bundel AsterOS v0.1.2 (Tinydroid 0.11.1 Apache 2.0, biner Linux+Windows), memverifikasi sha256, mengekstrak ke data/packages/tinydroid beserta LICENSE.txt+NOTICE.txt, lalu terdeteksi otomatis."
              : !bisa
                ? alasan
                : berjalan
                  ? "Tinydroid berjalan; layar Android di urlLayar, adb di 127.0.0.1:5555."
                  : tdLast && !tdLast.ok
                    ? "Tinydroid terdeteksi tapi start terakhir ditolak/gagal — lihat alasan asli di percobaanTerakhir."
                    : "Tinydroid terdeteksi, belum dijalankan. Tombol Pasang & jalankan memanggilnya sungguhan.",
  };
}
/* Kontrak POST /api/android/tinydroid/install sama dengan Rust:
   Android 409 tanpa unduh; sudah 0.11.1 -> 200 sudahTerpasang;
   job jalan/baru -> 202 {ok,job,tinydroid}; progress GET /api/downloads
   + status.jobInstall; selesai = sha256 cocok + terekstrak +
   terdeteksi; gagal = job.error, .part untuk resume. */
async function installTinydroid() {
  if (!tinydroidDidukung())
    return { code: 409, body: { ok: false,
      error: "Tinydroid tidak bisa berjalan native di HP Android; paket tidak diunduh di sini.",
      job: null, ...(await tinydroidStatus()) } };
  const aset = tdAsetPlatform();
  if (!aset)
    return { code: 409, body: { ok: false,
      error: `belum ada paket bundel Tinydroid ${TD_VERSI} untuk platform ${platformHost()}`,
      job: null, ...(await tinydroidStatus()) } };
  const bin = await findTinydroid();
  if (bin && !tdVersiLebihBaruDariBundel(await tinydroidVersion(bin)))
    return { code: 200, body: { ok: true, sudahTerpasang: true,
      versi: (await tinydroidVersion(bin)) || TD_VERSI, lisensi: TD_LISENSI,
      biner: bin, job: null, tinydroid: await tinydroidStatus() } };
  const jobJalan = [...dlJobs.values()]
    .filter(j => j.jenis === "tinydroid" && j.status === "mengunduh").pop();
  if (jobJalan)
    return { code: 202, body: { ok: true, job: jobJson(jobJalan),
      tinydroid: await tinydroidStatus() } };
  await rm(join(dataDir, "packages", ".tinydroid-extract-gagal"),
    { force: true }).catch(() => {});
  const bin2 = await findTinydroid();
  if (bin2 && !tdVersiLebihBaruDariBundel(await tinydroidVersion(bin2)))
    return { code: 200, body: { ok: true, sudahTerpasang: true,
      dariPaketLokal: true, versi: TD_VERSI, lisensi: TD_LISENSI,
      biner: bin2, job: null, tinydroid: await tinydroidStatus() } };
  for (const tarball of await tdTarballCandidates()) {
    try {
      const binLokal = await ekstrakTinydroidPaket(tarball);
      return { code: 200, body: { ok: true, sudahTerpasang: true,
        dariPaketLokal: true, paketLokal: tarball,
        versi: TD_VERSI, lisensi: TD_LISENSI, biner: binLokal,
        job: null, tinydroid: await tinydroidStatus() } };
    } catch (e) {
      console.error(`AsterOS: ekstrak paket Tinydroid lokal ${tarball} gagal:`,
        e.message);
    }
  }
  let { berkas: berkasAset, url, ukuran: total, sha256: sha } = aset;
  let sumberManifest = "checksum paket bundel v0.1.2 (tertanam)";
  if (!process.env.ASTER_TINYDROID_URL) {
    try {
      const r = await fetch(
        "https://api.github.com/repos/Ruselmi/asteros/releases/tags/v0.1.2",
        { headers: { "user-agent": "AsterOS/0.1.2",
            accept: "application/vnd.github+json" },
          signal: AbortSignal.timeout(8000) });
      if (r.ok) {
        const d = await r.json().catch(() => null);
        const a = (d?.assets || []).find(x => x.name === berkasAset);
        if (a) {
          if (a.browser_download_url) url = a.browser_download_url;
          if (a.size > 0) total = a.size;
          const digest = String(a.digest || "").replace(/^sha256:/, "");
          if (/^[0-9a-fA-F]{64}$/.test(digest)) sha = digest.toLowerCase();
          sumberManifest = "GitHub API Ruselmi/asteros v0.1.2 (digest aset bundel)";
        }
      }
    } catch {}
  }
  if (/^https?:\/\//.test(process.env.ASTER_TINYDROID_URL || "")) {
    url = process.env.ASTER_TINYDROID_URL;
    sumberManifest = "ASTER_TINYDROID_URL (mirror lokal)";
  }
  if (/^[0-9a-fA-F]{64}$/.test(process.env.ASTER_TINYDROID_SHA256 || ""))
    sha = process.env.ASTER_TINYDROID_SHA256.toLowerCase();
  if (Number(process.env.ASTER_TINYDROID_UKURAN) > 0)
    total = Number(process.env.ASTER_TINYDROID_UKURAN);
  const job = buatJob({ tampil: `Tinydroid ${TD_VERSI} (Android API 30)`,
    jenis: "tinydroid", url, total, sha256: sha, packageId: null,
    versi: TD_VERSI, ...specDasar("tinydroid", berkasAset),
    sumber: "Paket bundel AsterOS v0.1.2 (Tinydroid 0.11.1 Apache 2.0 dari zhinea/tinydroid)",
    ikon: "",
    catatan: `lisensi ${TD_LISENSI}; sha256 diverifikasi (${sumberManifest}); selesai unduh langsung diekstrak aman ke data/packages/tinydroid beserta LICENSE.txt+NOTICE.txt resmi` });
  return { code: 202, body: { ok: true, job,
    tinydroid: await tinydroidStatus() } };
}
async function startTinydroid(apkPath) {
  if (tdProc && tdProc.exitCode === null)
    return { ok: true, sudahBerjalan: true, ...(await tinydroidStatus()) };
  const bin = await findTinydroid();
  if (!bin) {
    tdLast = { ok: false, waktu: new Date().toISOString(), apk: apkPath || null,
      alasan: tinydroidDidukung()
        ? "biner Tinydroid belum terpasang — pasang dulu lewat POST /api/android/tinydroid/install"
        : "Tinydroid tidak bisa berjalan native di HP Android" };
    return { ok: false, error: tdLast.alasan, ...(await tinydroidStatus()) };
  }
  const { bisa, alasan } = await tdBisaJalan(bin);
  if (!bisa) {
    tdLast = { ok: false, waktu: new Date().toISOString(),
      apk: apkPath || null, alasan };
    return { ok: false, error: alasan, ...(await tinydroidStatus()) };
  }
  const A = osSettings.android;
  const shareDir = A.share ? resolve(dataDir, A.share.replace(/^\/+/, "")) : dataDir;
  // Catatan: --no-stats TIDAK ada di 0.11.1 (biner menolak "unknown
  // option --no-stats", terverifikasi di VM). Jangan ditambahkan.
  const args = ["--serve", String(tinydroidPort()), "--net",
    "--adb", String(A.adbPort),
    "--sim", A.sim, "--locale", A.locale, "--share", shareDir];
  if (apkPath) args.push("--app", apkPath);
  tdLog = [`$ tinydroid ${args.join(" ")}`];
  tdProc = spawn(bin, args, { cwd: dirname(bin), stdio: ["ignore", "pipe", "pipe"] });
  const cap = d => { for (const l of String(d).split(/\r?\n/)) if (l.trim()) tdLog.push(l.trim().slice(0, 300)); tdLog = tdLog.slice(-60); };
  tdProc.stdout.on("data", cap); tdProc.stderr.on("data", cap);
  const proc = tdProc;
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) break;
    try {
      const r = await fetch(`http://127.0.0.1:${tinydroidPort()}/`,
        { signal: AbortSignal.timeout(800) });
      if (r.ok || r.status < 500) {
        tdLast = { ok: true, waktu: new Date().toISOString(), apk: apkPath || null,
          alasan: "layar Tinydroid menjawab di port " + tinydroidPort() };
        return { ok: true, ...(await tinydroidStatus()) };
      }
    } catch {}
    await new Promise(r => setTimeout(r, 400));
  }
  const alasanGagal = tdLog.slice(1).join(" | ") ||
    (proc.exitCode !== null ? `proses keluar kode ${proc.exitCode} tanpa pesan`
      : "layar tidak menjawab dalam 10 detik");
  tdLast = { ok: false, waktu: new Date().toISOString(), apk: apkPath || null,
    alasan: alasanGagal };
  if (proc.exitCode === null) proc.kill();
  if (tdProc === proc) tdProc = null;
  return { ok: false, error: alasanGagal, ...(await tinydroidStatus()) };
}

/* ---------- terminal PTY interaktif (sesi shell persisten) ----------
   vm.spawn() unkernel = PTY asli di guest: satu proses /bin/sh hidup
   terus, jadi cd/variabel/riwayat bertahan antar perintah. Backend
   menampung output; shell mengambil lewat send/poll. */
const ptySessions = new Map();
let ptySeq = 0;
function ptyStart(container) {
  // Boot+setup lewat antrean yang sama dengan exec/restart RAM agar tidak
  // balapan dengan restart VM; spawn PTY-nya sendiri di dalam antrean.
  const run = async () => {
  const guest = await getVm();
  if (vmNeedsSetup) { vmNeedsSetup = false; await setupGuest(guest); }
  const args = container === "host" ? ["/bin/sh", []] : ["aster-run", [container, "/bin/sh"]];
  const pty = await guest.spawn(args[0], args[1], { user: "root", cols: 100, rows: 30 });
  const id = "pty" + (++ptySeq);
  const sess = { id, container, pty, buf: "", ended: false };
  const dec = new TextDecoder();
  (async () => {
    try {
      const reader = pty.output.getReader();
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        sess.buf = (sess.buf + dec.decode(value)).slice(-65536);
      }
    } catch {}
    sess.ended = true;
  })();
  ptySessions.set(id, sess);
  await new Promise(r => setTimeout(r, 600));
  return sess;
  };
  const p = vmQueue.then(run, run);
  vmQueue = p.catch(() => {});
  return p;
}
const stripAnsi = t => String(t).replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "").replace(/\x1b\][^\x07]*\x07/g, "").replace(/\r/g, "");

/* ---------- Browser Servo asli (host) ----------
   servoshell resmi x86_64 dijalankan backend headless, render halaman
   jadi PNG yang ditampilkan shell. Bukan di dalam unkernel (binary
   glibc + GStreamer; Alpine musl aarch64 tidak bisa). Proses Servo
   tidak keluar sendiri setelah render, jadi backend menunggu berkas
   PNG stabil lalu mematikannya. */
const servoBin = process.env.ASTER_SERVO || join(root, "servo", "servoshell");
async function servoStatus() {
  let ada = false;
  try { await access(servoBin, fsConstants.X_OK); ada = true; } catch {}
  return { terdeteksi: ada, biner: ada ? servoBin : null,
    catatan: ada
      ? "Servo asli (servoshell headless di host) render halaman jadi gambar; klik/ketik belum diteruskan, mode proxy tetap untuk interaksi."
      : "Biner Servo tidak ditemukan di asteros/servo/servoshell (set ASTER_SERVO). Mode proxy tetap jalan." };
}
function urlAman(target) {
  let u;
  try { u = new URL(target); } catch { return null; }
  if (!/^https?:$/.test(u.protocol)) return null;
  const hn = u.hostname.toLowerCase();
  if (hn === "localhost" || hn.endsWith(".local") || /^127\./.test(hn) ||
      /^10\./.test(hn) || /^192\.168\./.test(hn) || /^172\.(1[6-9]|2\d|3[01])\./.test(hn) ||
      hn === "::1" || hn === "0.0.0.0") return null;
  return u;
}
async function servoRender(target, w, h) {
  const u = urlAman(target);
  if (!u) throw Object.assign(new Error("URL tidak valid / alamat lokal ditolak"), { code: 400 });
  const st = await servoStatus();
  if (!st.terdeteksi) throw Object.assign(new Error(st.catatan), { code: 503 });
  const out = join(dataDir, ".servo-" + Date.now() + ".png");
  const proc = spawn(servoBin, ["--headless", `--window-size=${w}x${h}`, "-o", out, u.href],
    { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, XDG_RUNTIME_DIR: "/tmp" } });
  let err = "";
  proc.stderr.on("data", d => { err = (err + d).slice(-2000); });
  const deadline = Date.now() + 45000;
  const mulai = Date.now();
  let lastSize = -1, stable = 0;
  try {
    while (Date.now() < deadline) {
      await new Promise(r => setTimeout(r, 700));
      let size = -1;
      try { size = (await stat(out)).size; } catch {}
      // Halaman berat (YouTube) menggambar header dulu lalu berhenti
      // berubah sebentar; jangan putus sebelum 6 detik agar konten
      // JS sempat muncul.
      if (size > 1000 && size === lastSize && Date.now() - mulai > 6000) { if (++stable >= 2) break; }
      else stable = 0;
      lastSize = size;
      if (proc.exitCode !== null && size <= 1000) break;
    }
    const buf = await readFile(out).catch(() => null);
    if (!buf || buf.length <= 1000)
      throw Object.assign(new Error("Servo gagal render: " + (err.trim().slice(-300) || "tidak ada gambar")), { code: 502 });
    return buf;
  } finally {
    try { proc.kill("SIGKILL"); } catch {}
    rm(out, { force: true }).catch(() => {});
  }
}


/* ---------- Browser Chromium headless asli (host, via CDP) ----------
   Alternatif Servo: chrome-headless-shell (Blink+V8) dijalankan backend,
   halaman dirender lewat DevTools Protocol jadi PNG. JS modern penuh
   (YouTube ter-render), tapi klik/ketik belum diteruskan dan tidak ada
   audio — sama seperti Servo. Biner dicari dari ASTER_CHROMIUM atau
   asteros/chromium/chrome-headless-shell-linux64/chrome-headless-shell.
   Bila lingkungan punya proxy egress ber-auth (env https_proxy),
   backend membuat proxy lokal 127.0.0.1 yang menambahkan kredensial
   upstream; kredensial tidak pernah dikirim ke shell/log. */
import net from "node:net";
const chromiumBin = process.env.ASTER_CHROMIUM ||
  join(root, "chromium", "chrome-headless-shell-linux64", "chrome-headless-shell");
async function chromiumStatus() {
  let ada = false;
  try { await access(chromiumBin, fsConstants.X_OK); ada = true; } catch {}
  return { terdeteksi: ada, biner: ada ? "asteros/chromium/chrome-headless-shell" : null,
    catatan: ada
      ? "Chromium headless asli (Blink+V8) render halaman jadi gambar via CDP; JS modern penuh, klik/ketik + audio belum diteruskan."
      : "Biner Chromium tidak ditemukan (set ASTER_CHROMIUM / unduh chrome-headless-shell ke asteros/chromium/). Mode Host/Proxy/Servo tetap jalan." };
}
function localForwardProxy() {
  const raw = process.env.https_proxy || process.env.HTTPS_PROXY || "";
  if (!raw) return Promise.resolve(null);
  let up; try { up = new URL(raw); } catch { return Promise.resolve(null); }
  if (!up.username) return Promise.resolve(null);
  const auth = "Basic " + Buffer.from(
    decodeURIComponent(up.username) + ":" + decodeURIComponent(up.password)).toString("base64");
  const srv = createServer((req, res) => {
    let u; try { u = new URL(req.url); } catch { res.writeHead(400); return res.end(); }
    const pr = httpRequest({ host: up.hostname, port: up.port, path: req.url, method: req.method,
        headers: { ...req.headers, "proxy-authorization": auth, host: u.host } },
        resp => { res.writeHead(resp.statusCode, resp.headers); resp.pipe(res); });
      pr.on("error", () => { try { res.writeHead(502); res.end(); } catch {} });
    req.pipe(pr);
  });
  srv.on("connect", (req, cli) => {
    const s = net.connect(Number(up.port) || 3128, up.hostname, () => {
      s.write(`CONNECT ${req.url} HTTP/1.1\r\nHost: ${req.url}\r\nProxy-Authorization: ${auth}\r\nProxy-Connection: keep-alive\r\n\r\n`);
    });
    let buf = Buffer.alloc(0);
    s.on("data", function h(d) {
      buf = Buffer.concat([buf, d]);
      const i = buf.indexOf("\r\n\r\n"); if (i < 0) return;
      s.off("data", h);
      if (/ 200 /.test(buf.slice(0, i).toString())) {
        cli.write("HTTP/1.1 200 Connection Established\r\n\r\n");
        const rest = buf.slice(i + 4); if (rest.length) cli.write(rest);
        s.pipe(cli); cli.pipe(s);
      } else { cli.end("HTTP/1.1 502 Bad Gateway\r\n\r\n"); s.destroy(); }
    });
    s.on("error", () => cli.destroy()); cli.on("error", () => s.destroy());
  });
  return new Promise(res => srv.listen(0, "127.0.0.1", () =>
    res({ port: srv.address().port, close: () => srv.close() })));
}
async function chromiumRender(target, w, h) {
  const u = urlAman(target);
  if (!u) throw Object.assign(new Error("URL tidak valid / alamat lokal ditolak"), { code: 400 });
  const st = await chromiumStatus();
  if (!st.terdeteksi) throw Object.assign(new Error(st.catatan), { code: 503 });
  const fwd = await localForwardProxy();
  const args = ["--no-sandbox", "--disable-gpu", "--hide-scrollbars",
    "--disable-dev-shm-usage", "--remote-debugging-port=0",
    `--window-size=${w},${h}`];
  if (fwd) args.push("--ignore-certificate-errors", `--proxy-server=http://127.0.0.1:${fwd.port}`);
  args.push("about:blank");
  const proc = spawn(chromiumBin, args, { stdio: ["ignore", "pipe", "pipe"] });
  try {
    let err = "";
    const wsUrl = await new Promise((res, rej) => {
      const to = setTimeout(() => rej(new Error("Chromium tidak siap (timeout)")), 20000);
      proc.stderr.on("data", d => { err = (err + d).slice(-2000);
        const m = err.match(/DevTools listening on (ws:\/\/\S+)/);
        if (m) { clearTimeout(to); res(m[1]); } });
      proc.on("exit", () => { clearTimeout(to); rej(new Error("Chromium keluar sebelum siap")); });
    });
    const cdpPort = new URL(wsUrl).port;
    const targets = await (await fetch(`http://127.0.0.1:${cdpPort}/json/list`)).json();
    const ws = new WebSocket(targets[0].webSocketDebuggerUrl);
    await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
    let id = 0; const pend = new Map();
    ws.onmessage = e => { const m = JSON.parse(e.data);
      if (m.id && pend.has(m.id)) { pend.get(m.id)(m); pend.delete(m.id); } };
    const send = (method, params = {}) => new Promise(r => {
      const i = ++id; pend.set(i, r);
      ws.send(JSON.stringify({ id: i, method, params })); });
    await send("Page.enable");
    await send("Emulation.setDeviceMetricsOverride",
      { width: w, height: h, deviceScaleFactor: 1, mobile: false });
    const nav = await send("Page.navigate", { url: u.href });
    if (nav.result && nav.result.errorText)
      throw Object.assign(new Error("Chromium gagal memuat: " + nav.result.errorText), { code: 502 });
    await new Promise(r => setTimeout(r, 7000));
    const shot = await send("Page.captureScreenshot", { format: "png" });
    ws.close();
    if (!shot.result || !shot.result.data)
      throw Object.assign(new Error("Chromium gagal screenshot"), { code: 502 });
    return Buffer.from(shot.result.data, "base64");
  } finally {
    try { proc.kill("SIGKILL"); } catch {}
    if (fwd) fwd.close();
  }
}

const MIME = { ".txt":"text/plain; charset=utf-8", ".md":"text/markdown; charset=utf-8",
  ".json":"application/json", ".png":"image/png", ".jpg":"image/jpeg", ".jpeg":"image/jpeg",
  ".gif":"image/gif", ".webp":"image/webp", ".svg":"image/svg+xml", ".mp3":"audio/mpeg",
  ".wav":"audio/wav", ".ogg":"audio/ogg", ".webm":"audio/webm", ".mp4":"video/mp4",
  ".apk":"application/vnd.android.package-archive", ".pdf":"application/pdf",
  ".docx":"application/vnd.openxmlformats-officedocument.wordprocessingml.document" };
const extOf = n => { const m = String(n).toLowerCase().match(/\.[a-z0-9]+$/); return m ? m[0] : ""; };
async function walkFiles(rel, out, depth = 0) {
  if (depth > 4 || out.length > 500) return out;
  let items;
  try { items = (await listFiles(rel)).items; } catch { return out; }
  for (const i of items) {
    out.push(i);
    if (i.folder) await walkFiles(i.path, out, depth + 1);
  }
  return out;
}
async function status() {
  return {
    nama: "AsterOS", versi: "0.1", build: "asteros-0.1-webos",
    backend: "terhubung",
    kernel: { nama: "unkernel", versi: "0.3.0", linux: "7.3.8+", arsitektur: "aarch64", format: "WASM" },
    host: { nama: "Buildroot", peran: "host/container runtime kosongan", init: "kw-init", loopback: "aktif sejak boot" },
    linuxUtama: { nama: "Alpine Linux", versi: "3.24.4", manajerPaket: "apk", container: "alpine" },
    android: { nama: "Tinydroid", api: 30, ...(await tinydroidStatus()) },
    zram: { aktif: vm ? null : false, targetMB: zramTargetMiB(),
      ukuranMB: zramTargetMiB(), algoritma: osSettings.linux.zramAlgo, perangkat: "/dev/zram0",
      catatan: "target 50% alokasi RAM guest; aktif/ukuran asli hanya dari /api/ram/adaptive setelah VM boot" },
    ram: { alokasiMiB: guestRamMiB, mode: ramMode, langkahMiB: RAM_STEPS, endpoint: "/api/ram/adaptive" },
    bootMs: vmBootMs, ramGuestMB: null,
    catatanMetrik: "bootMs hanya terisi sesaat setelah boot VM di proses ini; RAM guest asli di /api/monitor?guest=1, bukan angka historis",
    terminal: { asli: true, pty: true, vmHidup: !!vm, container: CONTAINERS, timeoutDetik: EXEC_TIMEOUT_MS / 1000, catatan: "Sesi PTY persisten per container: cd/variabel bertahan." },
    filesystem: { persisten: true, folder: "data/", maksBerkasKB: FILE_MAX / 1024, mountGuest: "/mnt/aster (di tiap container Linux), /sdcard/Computer (Tinydroid)", cacheApk: "data/.apk-cache persisten" },
    containers: await containers(),
    jaringanLokal: await jaringanLokal(),
    jaringanCatatan: "Container Linux saling sapa lewat loopback aster-net (alpine/openwrt/tinycore -> 127.0.0.1). APK di Tinydroid menjangkau host sebagai 10.0.2.2, jadi jalur APK<->Alpine adalah http://10.0.2.2:8787/api/* (backend meneruskan ke /api/exec dan /api/files); socket langsung ke container unkernel tidak tersedia.",
  };
}


/* ---------- Game Mode: library + performa + optimasi jujur ----------
   Tidak ada overclock/governor dari browser/backend: yang nyata adalah
   prioritas proses backend (os.setPriority, bisa ditolak OS), profil
   performa tersimpan, dan daftar game asli dari antrean APK + paket
   Linux tersimpan + game web. Tinydroid v0.11.1 tidak mendokumentasikan
   flag resolusi/DPI yang kami ketahui, jadi profil Android hanya saran
   tersimpan, BUKAN flag yang diklaim diterapkan. */
const gameProfileFile = join(dataDir, "game-profile.json");
const WEB_GAMES = [
  { nama: "2048", url: "https://gabrielecirulli.github.io/2048/", sumber: "web (GitHub Pages)" },
  { nama: "Hextris", url: "https://hextris.io/", sumber: "web" },
  { nama: "Tetris resmi", url: "https://tetris.com/play-tetris", sumber: "web (mungkin menolak iframe)" },
];
async function gameLibrary() {
  const antrean = await readQueue();
  const android = [];
  const seen = new Set();
  for (const a of antrean) {
    seen.add(a.nama);
    let ukuran = a.ukuran || 0, ada = false;
    try { ukuran = (await stat(join(dataDir, "APK", a.nama))).size; ada = true; } catch {}
    android.push({ jenis: "android", nama: a.packageId || a.nama.replace(/\.apk$/i, ""),
      berkas: a.nama, versi: a.versi || "", ukuran, berkasAda: ada,
      status: a.status || "antre", sumber: a.sumber || "antrean APK" });
  }
  try {
    for (const e of await readdir(join(dataDir, "APK"), { withFileTypes: true })) {
      if (!e.isFile() || !/\.apk$/i.test(e.name) || seen.has(e.name)) continue;
      let ukuran = 0; try { ukuran = (await stat(join(dataDir, "APK", e.name))).size; } catch {}
      android.push({ jenis: "android", nama: e.name.replace(/\.apk$/i, ""), berkas: e.name,
        versi: "", ukuran, berkasAda: true, status: "berkas di data/APK, belum antre",
        sumber: "data/APK" });
    }
  } catch {}
  const linux = (await savedPackages()).map(nama => ({ jenis: "linux", nama,
    berkas: nama, status: "paket Alpine tersimpan, dipasang ulang tiap boot",
    sumber: "apk (Alpine)", perintah: "nice -n -5 " + nama }));
  let flatpak = [];
  try { flatpak = (await readFlatpakQueue()).map(x => ({ jenis: "linux",
    nama: x.nama || x.id, berkas: x.id, status: "antrean Flatpak — runtime belum bisa jalan di unkernel",
    sumber: "Flathub (antrean)", bisaJalan: false })); } catch {}
  const web = WEB_GAMES.map(g => ({ jenis: "web", ...g, status: "game web, jalan di engine host" }));
  return { android, linux: [...linux, ...flatpak], web,
    tinydroid: await tinydroidStatus(),
    catatan: "APK jalan lewat Tinydroid API 30; di VM container Tinydroid menolak start (cek /dev/full) dan itu tidak diakali. Paket Linux CLI jalan di terminal Alpine; GUI Linux belum punya display server di guest." };
}
function backendInfo() {
  const mem = process.memoryUsage();
  let prioritas = null; try { prioritas = os.getPriority(0); } catch {}
  return { pid: process.pid, rssMB: Math.round(mem.rss / 1048576),
    heapMB: Math.round(mem.heapUsed / 1048576), prioritas,
    uptimeDetik: Math.round(process.uptime()) };
}
async function monitorLive() {
  const live = await hostLive({ dataDir, dirSize, backend: backendInfo() });
  return { ...live, sumberBackend: "node",
    vm: { hidup: !!vm, alokasiMiB: guestRamMiB,
      catatan: vm ? "VM unkernel hidup di proses backend ini" : "VM belum boot; monitor live tidak mem-boot VM" },
    guest: { boot: !!vm, catatan: "angka guest terstruktur di /api/monitor?guest=1" },
    android: { antrean: (await readQueue()).map(a => ({ nama: a.nama,
      packageId: a.packageId || null, versi: a.versi || "", status: a.status || "",
      sumber: a.sumber || "", terakhirDicoba: a.terakhirDicoba || null })) },
    tinydroid: await tinydroidStatus() };
}
async function gamePerf() {
  const live = await monitorLive();
  const mem = process.memoryUsage();
  let prioritas = null; try { prioritas = os.getPriority(0); } catch {}
  return { waktu: new Date().toISOString(),
    host: { platform: os.platform(), arch: os.arch(), cpu: os.cpus().length,
      loadavg: os.loadavg().map(x => Math.round(x * 100) / 100),
      ramTotalMB: Math.round(os.totalmem() / 1048576),
      ramBebasMB: Math.round(os.freemem() / 1048576),
      cpuPersen: live.host.cpuPersen,
      ramPersenTerpakai: live.host.ram.persenTerpakai,
      jaringan: { totalRxPerDetik: live.host.jaringan.totalRxPerDetik,
        totalTxPerDetik: live.host.jaringan.totalTxPerDetik },
      uptimeDetik: Math.round(os.uptime()) },
    backend: backendInfo(),
    vmLinuxHidup: !!vm, tinydroidBerjalan: !!(tdProc && tdProc.exitCode === null),
    catatan: "CPU/RAM host backend, bukan guest unkernel. Governor/overclock tidak bisa diubah dari sini." };
}
async function gameOptimize(on, target, nama) {
  const aksi = [];
  if (on) {
    try { os.setPriority(0, -5); aksi.push("prioritas proses backend dinaikkan (nice -5)"); }
    catch (e) { aksi.push("prioritas backend TIDAK bisa dinaikkan: " + (e.code || e.message) + " (butuh hak OS)"); }
    const profil = { aktif: true, target: target || null, nama: nama || null,
      waktu: new Date().toISOString(),
      linux: { nice: -5, perintah: nama && target === "linux" ? "nice -n -5 " + nama : null,
        catatan: "nice diterapkan di perintah terminal guest; GUI Linux belum ada display server" },
      tinydroid: { resolusiSaran: "1280x720", dpiSaran: 240,
        catatan: "SARAN tersimpan saja: flag resolusi/DPI Tinydroid v0.11.1 tidak terdokumentasi yang kami ketahui, tidak diklaim diterapkan" },
      jujur: "Tidak ada overclock, governor CPU, atau tweak kernel dari browser/backend." };
    await ensureData();
    await writeFile(gameProfileFile, JSON.stringify(profil, null, 2), "utf8");
    aksi.push("profil performa tersimpan ke data/game-profile.json");
  } else {
    try { os.setPriority(0, 0); aksi.push("prioritas proses backend dikembalikan (nice 0)"); }
    catch (e) { aksi.push("prioritas backend tidak bisa dikembalikan: " + (e.code || e.message)); }
    try {
      const profil = await readJsonFile(gameProfileFile, {});
      await writeFile(gameProfileFile, JSON.stringify({ ...profil, aktif: false }, null, 2), "utf8");
    } catch {}
    aksi.push("profil performa dinonaktifkan");
  }
  let prioritasBackend = null; try { prioritasBackend = os.getPriority(0); } catch {}
  return { ok: true, aktif: !!on, target: target || null, nama: nama || null, aksi, prioritasBackend };
}


/* ---------- Pengaturan OS: status asli + terapkan ---------- */
async function osSettingsStatus() {
  const ram = await ramStatus();
  let aktual = null;
  if (vm) {
    const r = await execGuest("host",
      "echo swappiness=$(cat /proc/sys/vm/swappiness 2>/dev/null); " +
      "echo nproc=$(nproc 2>/dev/null); " +
      "echo zramDisksize=$(cat /sys/block/zram0/disksize 2>/dev/null); " +
      "echo zramAlgo=$(cat /sys/block/zram0/comp_algorithm 2>/dev/null); " +
      "echo eth0=$(ip -o addr show eth0 2>/dev/null | head -1); " +
      "echo route=$(ip route show default 2>/dev/null | head -1); " +
      "echo resolv=$(cat /etc/resolv.conf 2>/dev/null | head -1); " +
      "echo kernel=$(uname -r) $(uname -m)",
      20000).catch(e => ({ ok: false, stdout: "", error: String(e.message || e) }));
    aktual = { output: cap(r.stdout || ""), error: r.error || null };
    for (const line of String(r.stdout || "").split("\n")) {
      const m = line.match(/^(\w+)=(.*)$/); if (m) aktual[m[1]] = m[2].trim();
    }
    if (aktual.swappiness != null) aktual.swappiness = Number(aktual.swappiness);
    if (aktual.nproc != null) aktual.nproc = Number(aktual.nproc);
    if (aktual.zramDisksize) aktual.zramMiB = Math.round(Number(aktual.zramDisksize) / 1048576);
  }
  const antrean = await readQueue();
  return {
    waktu: new Date().toISOString(), berkas: "data/os-settings.json",
    linux: {
      pengaturan: { ...osSettings.linux, jaringan: { ...osSettings.linux.jaringan } },
      vmHidup: !!vm, alokasiMiB: guestRamMiB, ramMode,
      langkahRamMiB: RAM_STEPS, zramTargetMiB: zramTargetMiB(),
      host: ram.host, guest: ram.guest, zram: ram.zram, overlay: ram.overlay,
      rekomendasiMiB: ram.rekomendasiMiB, alasanRekomendasi: ram.alasanRekomendasi,
      aktual, containers: await containers(), jaringanLokal: await jaringanLokal(),
      paketTersimpan: await savedPackages(),
      catatan: vm ? "nilai aktual dibaca dari guest (/proc, /sys, ip)"
        : "VM belum boot: pengaturan tersimpan diterapkan saat boot; status ini tidak mem-boot VM",
    },
    android: {
      pengaturan: { ...osSettings.android },
      tinydroid: await tinydroidStatus(),
      antrean: antrean.map(a => ({ nama: a.nama, packageId: a.packageId || null,
        versi: a.versi || "", ukuran: a.ukuran || null, sumber: a.sumber || "",
        status: a.status || "", terakhirDicoba: a.terakhirDicoba || null })),
      jaringan: { hostDariApk: "10.0.2.2", backendDariApk: "http://10.0.2.2:8787",
        adb: `127.0.0.1:${osSettings.android.adbPort}`, folderBersama: "/sdcard/Computer" },
      catatan: "locale/sim/share/adbPort/servePort diterapkan sebagai flag saat Tinydroid start berikutnya; resolusi/DPI/RAM hanya saran tersimpan",
    },
  };
}
async function applyLinuxSettings(body) {
  const before = structuredClone(osSettings.linux);
  osSettings = sanitizeOsSettings({ linux: { ...before, ...body,
    jaringan: { ...before.jaringan, ...(body.jaringan || {}) } },
    android: osSettings.android });
  const L = osSettings.linux, aksi = [];
  await saveOsSettings(); aksi.push("tersimpan ke data/os-settings.json");
  const ramBerubah = L.ramMiB !== guestRamMiB || L.ramMode !== ramMode;
  const cpuBerubah = L.cpus !== before.cpus;
  ramMode = L.ramMode;
  if (ramBerubah) {
    const r = await applyRamTarget(L.ramMiB, "manual", "Pengaturan OS Linux");
    aksi.push(r.pemberitahuan || "RAM diterapkan");
  } else if (cpuBerubah && vm) {
    await enqueueVmRestart(null, true);
    aksi.push(`CPU guest diubah ke ${L.cpus}: VM restart, boot pada perintah berikutnya`);
  } else if (cpuBerubah) aksi.push(`CPU guest ${L.cpus} berlaku saat boot berikutnya`);
  if (vm && !ramBerubah && !cpuBerubah) {
    // Terapkan langsung ke guest hidup: swappiness, jaringan, zram.
    const net = L.jaringan;
    const r = await execGuest("host",
      `echo ${L.swappiness} > /proc/sys/vm/swappiness; ` +
      (net.eth0 ? "ip link set eth0 up 2>/dev/null; ip addr add 10.0.2.15/24 dev eth0 2>/dev/null; ip route add default via 10.0.2.2 2>/dev/null; "
                : "ip link set eth0 down 2>/dev/null; ") +
      `echo 'nameserver ${net.dns}' > /etc/resolv.conf; ` +
      `aster-run alpine "echo 'nameserver ${net.dns}' > /etc/resolv.conf" 2>/dev/null; ` +
      "echo swappiness=$(cat /proc/sys/vm/swappiness)",
      30000).catch(e => ({ ok: false, stdout: "", error: String(e.message || e) }));
    aksi.push(r.ok ? `swappiness=${L.swappiness} + jaringan diterapkan ke guest hidup (${cap(r.stdout).trim().split("\n").pop()})`
                   : "terapkan langsung gagal: " + (r.error || "exec gagal"));
    if (L.zramMiB !== before.zramMiB || L.zramAlgo !== before.zramAlgo) {
      const guest = await getVm();
      const z = await applyZram(guest);
      aksi.push(z.ok ? `zram di-resize asli: ${z.targetMiB} MiB, algoritma aktual ${z.algoritmaAktual || "?"}${z.algoritmaAktual && z.algoritmaAktual !== L.zramAlgo ? ` (target ${L.zramAlgo} tidak didukung kernel guest ini)` : ""}`
                     : "resize zram gagal (dicatat apa adanya): " + String(z.output || "").slice(0, 200));
    }
  } else if (!vm) {
    aksi.push("VM belum boot: zram/swappiness/jaringan/CPU diterapkan saat boot berikutnya");
  }
  return { ok: true, aksi, status: await osSettingsStatus() };
}
async function applyAndroidSettings(body) {
  osSettings = sanitizeOsSettings({ linux: osSettings.linux,
    android: { ...osSettings.android, ...body } });
  await saveOsSettings();
  const berjalan = !!(tdProc && tdProc.exitCode === null);
  return { ok: true,
    aksi: ["tersimpan ke data/os-settings.json",
      berjalan ? "Tinydroid sedang jalan: flag baru berlaku setelah stop + start lagi"
               : "flag locale/sim/share/adb/serve berlaku saat Tinydroid start berikutnya",
      "resolusi/DPI/RAM hanya saran tersimpan, tidak diklaim diterapkan"],
    status: await osSettingsStatus() };
}

const headers = {
  "Cross-Origin-Opener-Policy": "same-origin",
  "Cross-Origin-Embedder-Policy": "require-corp",
  "Cross-Origin-Resource-Policy": "same-origin",
  "X-Content-Type-Options": "nosniff",
  "Cache-Control": "no-store",
};

function readBody(req) {
  return new Promise((resolveBody, reject) => {
    let size = 0; const chunks = [];
    req.on("data", c => {
      size += c.length;
      if (size > BODY_MAX) { reject(Object.assign(new Error("body terlalu besar"), { code: 413 })); req.destroy(); }
      else chunks.push(c);
    });
    req.on("end", () => resolveBody(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}
function readBodyRaw(req, limit = UPLOAD_MAX) {
  return new Promise((resolveBody, reject) => {
    let size = 0; const chunks = [];
    req.on("data", c => {
      size += c.length;
      if (size > limit) { reject(Object.assign(new Error("berkas terlalu besar"), { code: 413 })); req.destroy(); }
      else chunks.push(c);
    });
    req.on("end", () => resolveBody(Buffer.concat(chunks)));
    req.on("error", reject);
  });
}
async function readJson(req) {
  const text = await readBody(req);
  try { return JSON.parse(text || "{}"); }
  catch { throw Object.assign(new Error("JSON tidak valid"), { code: 400 }); }
}


/* ---------- Flatpak / Flathub: katalog asli + antrean persisten ----------
   Biner flatpak terpasang asli di Alpine guest (apk, persisten lewat
   packages.json), tetapi runtime-nya belum bisa menjalankan aplikasi di
   unkernel: bubblewrap gagal "Failed to make / slave", user namespace
   ditolak (Operation not permitted), tidak ada dbus, dan jaringan guest
   hanya menjangkau mirror Alpine (remote Flathub SSL gagal). Karena itu
   tombol pasang = antrean/daftar keinginan persisten, bukan pura-pura. */
const flatpakQueueFile = join(dataDir, "flatpak-queue.json");
const FLATPAK_ID_RE = /^[A-Za-z][\w-]*(\.[A-Za-z][\w-]*)+$/;
async function readFlatpakQueue() {
  const d = await readJsonFile(flatpakQueueFile, { antrean: [] });
  return Array.isArray(d.antrean) ? d.antrean : [];
}
async function writeFlatpakQueue(antrean) {
  await ensureData();
  await writeFile(flatpakQueueFile, JSON.stringify({ antrean }, null, 2), "utf8");
}
async function flathubJson(path, opts) {
  const ctl = new AbortController();
  const t = setTimeout(() => ctl.abort(), 20000);
  try {
    const r = await fetch("https://flathub.org/api/v2" + path, {
      ...opts, signal: ctl.signal,
      headers: { "content-type": "application/json", ...(opts?.headers || {}) },
    });
    if (!r.ok) throw Object.assign(new Error("Flathub HTTP " + r.status), { code: 502 });
    return await r.json();
  } finally { clearTimeout(t); }
}
async function flatpakInfo(id) {
  const [app, sum] = await Promise.all([
    flathubJson("/appstream/" + encodeURIComponent(id)),
    flathubJson("/summary/" + encodeURIComponent(id)).catch(() => null),
  ]);
  const rel = (app.releases || [])[0] || {};
  return {
    id: app.id || id, nama: app.name || id, ringkasan: app.summary || "",
    pengembang: app.developer_name || "", ikon: app.icon || "",
    lisensi: app.project_license || "", versi: rel.version || "",
    runtime: sum?.metadata?.runtime || app.bundle?.runtime || "",
    arsitektur: sum?.arches || [],
    ukuranUnduh: sum?.download_size || 0, ukuranTerpasang: sum?.installed_size || 0,
    beranda: app.urls?.homepage || "",
    deskripsi: String(app.description || "").replace(/<[^>]+>/g, " ")
      .replace(/\s+/g, " ").trim().slice(0, 600),
  };
}

/* ---------- Web app / PWA persisten (data/webapps.json) ----------
   POST {url}: fetch halaman (SSRF ditolak: localhost/IP privat/reserved,
   termasuk hasil DNS dan tiap redirect), parse <link rel=manifest>,
   ambil name/start_url/icons/theme_color manifest; fallback title+favicon.
   Catatan DNS: 198.18.0.0/15 TIDAK diblokir karena itu range fake-IP proxy
   (benchmarking RFC2544, bukan LAN); memblokirnya menolak semua situs
   publik di jaringan berproxy fake-IP. */
const webappsFile = join(dataDir, "webapps.json");
async function readWebapps() {
  const d = await readJsonFile(webappsFile, { webapps: [] });
  return Array.isArray(d.webapps) ? d.webapps : [];
}
async function writeWebapps(webapps) {
  await ensureData();
  await writeFile(webappsFile, JSON.stringify({ webapps }, null, 2), "utf8");
}
function ipPrivat(ip) {
  ip = String(ip).toLowerCase().replace(/^\[|\]$/g, "");
  if (ip.startsWith("::ffff:")) ip = ip.slice(7);
  if (isIP(ip) === 4) {
    const [a, b] = ip.split(".").map(Number);
    return a === 0 || a === 10 || a === 127 || (a === 169 && b === 254) ||
      (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) ||
      (a === 100 && b >= 64 && b <= 127) || a >= 240 ||
      (a === 192 && b === 0) || (a === 198 && b === 51) || (a === 203 && b === 0);
  }
  if (isIP(ip) === 6)
    return ip === "::1" || ip === "::" || /^fe[89ab]/.test(ip) ||
      /^f[cd]/.test(ip) || ip.startsWith("ff");
  return true; // bukan IP valid = tolak
}
async function assertUrlPublik(u) {
  if (!/^https?:$/.test(u.protocol))
    throw Object.assign(new Error("hanya URL http/https"), { code: 400 });
  const hn = u.hostname.toLowerCase().replace(/\.$/, "");
  if (hn === "localhost" || hn.endsWith(".localhost") || hn.endsWith(".local") ||
      hn.endsWith(".internal") || hn.endsWith(".home.arpa"))
    throw Object.assign(new Error("alamat lokal ditolak: " + hn), { code: 403 });
  if (isIP(hn)) {
    if (ipPrivat(hn))
      throw Object.assign(new Error("IP privat/reserved ditolak: " + hn), { code: 403 });
    return;
  }
  let hasil;
  try { hasil = await dnsLookup(hn, { all: true }); }
  catch { throw Object.assign(new Error("DNS tidak menemukan: " + hn), { code: 502 }); }
  for (const h of hasil) {
    const ip = h.address;
    const fakeIpProxy = /^198\.1[89]\./.test(ip); // lihat catatan di atas
    if (!fakeIpProxy && ipPrivat(ip))
      throw Object.assign(new Error(`DNS ${hn} mengarah ke IP privat ${ip}, ditolak`), { code: 403 });
  }
}
async function fetchPublik(urlAwal, maxBytes) {
  let u = new URL(urlAwal);
  for (let hop = 0; hop <= 5; hop++) {
    await assertUrlPublik(u);
    let r;
    try {
      r = await fetch(u, { redirect: "manual", signal: AbortSignal.timeout(10000),
        headers: { "user-agent": "AsterOS-WebApp/0.1", accept: "text/html,application/json,*/*" } });
    } catch (e) {
      throw Object.assign(new Error("fetch gagal: " + (e.cause?.code || e.message)), { code: 502 });
    }
    if ([301, 302, 303, 307, 308].includes(r.status)) {
      const loc = r.headers.get("location");
      if (!loc) throw Object.assign(new Error("redirect tanpa Location"), { code: 502 });
      u = new URL(loc, u);
      continue;
    }
    if (!r.ok) throw Object.assign(new Error("HTTP " + r.status + " dari " + u.hostname), { code: 502 });
    const chunks = []; let total = 0;
    for await (const c of r.body) {
      total += c.length;
      if (total > maxBytes)
        throw Object.assign(new Error("respons terlalu besar"), { code: 413 });
      chunks.push(c);
    }
    const buf = Buffer.concat(chunks);
    return { urlAkhir: u.href, type: r.headers.get("content-type") || "",
      buf, teks: buf.toString("utf8") };
  }
  throw Object.assign(new Error("redirect terlalu banyak"), { code: 502 });
}
const decodeEntitas = s => String(s || "")
  .replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">")
  .replace(/&quot;/g, '"').replace(/&#0?39;|&apos;/g, "'")
  .replace(/&#(\d+);/g, (_, n) => String.fromCodePoint(Number(n))).trim();
function attrsTag(tag) {
  const out = {};
  for (const m of tag.matchAll(/([\w-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/g))
    out[m[1].toLowerCase()] = decodeEntitas(m[2] ?? m[3] ?? m[4] ?? "");
  return out;
}
const ukuranIkon = sizes => {
  if (!sizes) return 0;
  if (/\bany\b/i.test(sizes)) return 4096;
  return Math.max(0, ...[...String(sizes).matchAll(/(\d+)x(\d+)/gi)]
    .map(m => Math.max(Number(m[1]), Number(m[2]))));
};
const warnaValid = w => /^#[0-9a-f]{3,8}$/i.test(String(w || "").trim())
  ? String(w).trim().toLowerCase() : null;
async function resolveWebapp(urlInput) {
  let u;
  try { u = new URL(String(urlInput || "").trim()); }
  catch { throw Object.assign(new Error("URL tidak valid"), { code: 400 }); }
  const page = await fetchPublik(u.href, 2 * 1024 * 1024);
  const html = page.teks, base = page.urlAkhir;
  const title = decodeEntitas((html.match(/<title[^>]*>([^<]*)<\/title>/i) || [])[1] || "");
  let manifestHref = null, themeMeta = null;
  const ikonLink = [];
  for (const m of html.matchAll(/<link\b[^>]*>/gi)) {
    const a = attrsTag(m[0]), rel = String(a.rel || "").toLowerCase().split(/\s+/);
    if (rel.includes("manifest") && a.href) manifestHref = a.href;
    if ((rel.includes("icon") || rel.includes("apple-touch-icon")) && a.href &&
        !/^data:/i.test(a.href))
      ikonLink.push({ href: a.href, ukuran: ukuranIkon(a.sizes) });
  }
  for (const m of html.matchAll(/<meta\b[^>]*>/gi)) {
    const a = attrsTag(m[0]);
    if (String(a.name || "").toLowerCase() === "theme-color" && a.content) themeMeta = a.content;
  }
  let nama = title, url = base, ikon = null, warna = warnaValid(themeMeta), manifestUrl = null;
  if (manifestHref) {
    manifestUrl = new URL(manifestHref, base).href;
    try {
      const mf = await fetchPublik(manifestUrl, 512 * 1024);
      const man = JSON.parse(mf.teks);
      nama = String(man.name || man.short_name || nama || "").trim() || nama;
      if (man.start_url) url = new URL(man.start_url, mf.urlAkhir).href;
      warna = warnaValid(man.theme_color) || warnaValid(man.background_color) || warna;
      const icons = (Array.isArray(man.icons) ? man.icons : [])
        .filter(i => i && i.src && !/^data:/i.test(i.src))
        .map(i => ({ src: new URL(i.src, mf.urlAkhir).href,
          ukuran: ukuranIkon(i.sizes),
          maskable: /\bmaskable\b/i.test(String(i.purpose || "")) }))
        .sort((x, y) => (y.ukuran - x.ukuran) || (x.maskable - y.maskable));
      if (icons.length) ikon = icons[0].src;
    } catch (e) {
      // Manifest rusak/tidak terjangkau: fallback title+favicon, catat alasannya.
      manifestUrl = manifestUrl + " (gagal dibaca: " + String(e.message || e) + ")";
    }
  }
  if (!ikon) {
    ikonLink.sort((x, y) => y.ukuran - x.ukuran);
    ikon = ikonLink.length ? new URL(ikonLink[0].href, base).href
      : new URL("/favicon.ico", base).href;
  }
  nama = (nama || new URL(base).hostname).slice(0, 80);
  const slug = nama.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 32) || "webapp";
  const id = slug + "-" + createHash("sha256").update(url).digest("hex").slice(0, 8);
  return { id, nama, url, ikon, warna, diunduh: new Date().toISOString(),
    manifest: manifestUrl, sumberUrl: base };
}

/* ---------- versi / health / download manager / registry / update OS ----------
   Paritas backend Rust: POST unduhan membuat job async (dulu sinkron
   memblokir sampai 180 dtk), progress asli dari byte berkas .part,
   resume lewat Range, selesai: verifikasi sha256 (crypto), rename,
   parse APK, antrean Tinydroid + registry terinstall + notifikasi. */
const versiSaatIni = () => process.env.ASTER_VERSION?.trim() || "0.1.2";
const sha256Valid = s => /^[0-9a-fA-F]{64}$/.test(String(s || ""));
async function sha256File(file) {
  const h = createHash("sha256");
  for await (const chunk of createReadStream(file)) h.update(chunk);
  return h.digest("hex");
}
async function headUkuran(url) {
  try {
    const r = await fetch(url, { method: "HEAD", redirect: "follow",
      headers: { "user-agent": "AsterOS/0.1.2" },
      signal: AbortSignal.timeout(15000) });
    const n = Number(r.headers.get("content-length")) || 0;
    await r.body?.cancel().catch(() => {});
    return n;
  } catch { return 0; }
}
function namaBerkasAman(nama) {
  const dasar = String(nama || "").split(/[\\/]/).pop().trim();
  const bersih = dasar.replace(/[^A-Za-z0-9._\-+ ]/g, "_").trim().replace(/^\.+|\.+$/g, "");
  return bersih || "unduhan";
}
const stemBerkas = nama => {
  const dasar = String(nama || "").split(/[\\/]/).pop();
  const i = dasar.lastIndexOf(".");
  return i > 0 ? dasar.slice(0, i) : dasar;
};
const validPackageId = id => /^[a-zA-Z][\w]*(\.[a-zA-Z][\w]*)+$/.test(String(id || ""));
const errKode = (code, msg) => Object.assign(new Error(msg), { code });
const dlJobs = new Map();
function jobTerunduh(job) {
  if (job.status === "selesai") {
    try { return statSync(job.dest).size; } catch { return job.total; }
  }
  let part = 0;
  try { part = statSync(job.part).size; } catch {}
  if (!part && job.total > 0) {
    // .part sudah di-rename ke tujuan, job verifikasi/ekstrak: tetap 100%.
    try { if (statSync(job.dest).size === job.total) return job.total; } catch {}
  }
  return part;
}
function sampleJob(job) {
  const bytes = jobTerunduh(job);
  const dt = (Date.now() - job.lastAt) / 1000;
  if (job.status === "mengunduh" && dt >= 0.25) {
    const inst = bytes >= job.lastBytes ? Math.floor((bytes - job.lastBytes) / dt) : 0;
    job.kecepatan = job.kecepatan === 0 ? inst
      : Math.floor((job.kecepatan * 2 + inst) / 3);
    job.lastBytes = bytes; job.lastAt = Date.now();
  }
}
function jobJson(job) {
  sampleJob(job);
  const terunduh = jobTerunduh(job), total = job.total;
  const persen = total > 0
    ? Math.min(100, Math.round(Math.min(terunduh, total) * 1000 / total) / 10)
    : (job.status === "selesai" ? 100 : 0);
  return { id: job.id, nama: job.tampil, jenis: job.jenis, status: job.status,
    terunduh, total, persen,
    kecepatanBps: job.status === "mengunduh" ? job.kecepatan : 0,
    etaDetik: job.status === "selesai" ? 0
      : (job.kecepatan > 0 && total > terunduh
        ? Math.floor((total - terunduh) / job.kecepatan) : null),
    error: job.error || null, berkas: job.berkas,
    packageId: job.packageId || null, versi: job.versi,
    url: job.url, sumber: job.sumber, catatan: job.catatan || "",
    sha256: job.sha256 || null };
}
async function jobGagal(job, gen, pesan) {
  if (job.generasi !== gen) return;
  job.status = "gagal"; job.error = pesan; job.kecepatan = 0;
  await addNotif(`Unduhan gagal: ${job.tampil}`, pesan, "unduhan").catch(() => {});
}
async function jobSelesai(job, gen) {
  if (job.generasi !== gen || job.dibatalkan) return;
  const ukuran = await stat(job.dest).then(st => st.size).catch(() => 0);
  const namaFile = job.dest.split(sep).pop();
  if (job.jenis === "tinydroid") {
    try {
      const bin = await ekstrakTinydroidPaket(job.dest);
      await addNotif("Tinydroid terpasang",
        `Paket bundel terekstrak, biner terdeteksi di ${bin}. APK sekarang bisa dijalankan dari jendela Android.`,
        "android").catch(() => {});
    } catch (e) {
      await jobGagal(job, gen,
        "paket Tinydroid terunduh tetapi ekstrak gagal: " + e.message);
      return;
    }
    if (job.generasi !== gen) return;
    if (!job.total) job.total = ukuran;
    job.status = "selesai"; job.error = null; job.kecepatan = 0;
    return;
  }
  const isApk = /\.apk$/i.test(namaFile);
  if (isApk && job.jenis !== "update") {
    const buf = await readFile(job.dest).catch(() => Buffer.alloc(0));
    const infoApk = parseApk(buf);
    if (!infoApk.zipValid || !infoApk.manifest) {
      await rm(job.dest, { force: true });
      await jobGagal(job, gen,
        "APK terunduh tidak valid (bukan zip/AndroidManifest); berkas dihapus, unduh ulang untuk mencoba lagi");
      return;
    }
    const meta = await apkMetaFile(job.dest);
    const packageId = meta.packageId || job.packageId || "";
    const label = labelTerbaik(meta, job.tampil, packageId, namaFile);
    const versi = meta.versi || job.versi;
    const idApp = packageId || stemBerkas(namaFile);
    const ikon = (await simpanIkonApk(idApp, meta)) || job.ikon || "";
    await queueAdd({ nama: namaFile, label, ukuran, sumber: job.sumber,
      ...(packageId ? { packageId } : {}),
      versi, status: "antre — siap dipasang ke Tinydroid",
      info: infoApk, catatan: job.catatan || "", ditambah: new Date().toISOString() });
    await registerApp({ id: idApp,
      nama: label, label, jenis: "android", packageId: packageId || null,
      versi, ukuran, ikon,
      status: "antre — siap dipasang ke Tinydroid", sumber: job.sumber,
      berkas: job.berkas, url: job.url, catatan: job.catatan || "",
      labelDicek: true, metaApkUkuran: ukuran,
      ditambah: new Date().toISOString() });
    await addNotif(`Unduhan selesai: ${job.tampil}`,
      "APK asli terunduh, masuk antrean Tinydroid dan registry aplikasi.",
      "unduhan").catch(() => {});
  } else if (job.jenis === "update") {
    await addNotif(`Update AsterOS terunduh: ${namaFile}`,
      "Berkas update siap dipasang dari Pengaturan > Update OS.",
      "update").catch(() => {});
  } else {
    await addNotif(`Unduhan selesai: ${job.tampil}`,
      `Tersimpan di data/${job.berkas}`, "unduhan").catch(() => {});
  }
  if (job.generasi !== gen) return;
  if (!job.total) job.total = ukuran;
  job.status = "selesai"; job.error = null; job.kecepatan = 0;
}
async function finalisasiPart(job, gen) {
  if (job.sha256) {
    const h = await sha256File(job.part).catch(() => null);
    if (!h || h.toLowerCase() !== job.sha256.toLowerCase()) {
      await rm(job.part, { force: true });
      await jobGagal(job, gen,
        `sha256 tidak cocok (diharapkan ${job.sha256.slice(0, 12)}, dapat ${String(h).slice(0, 12)}); .part dihapus agar unduh ulang bersih`);
      return false;
    }
  }
  await mkdir(dirname(job.dest), { recursive: true });
  await rename(job.part, job.dest);
  await jobSelesai(job, gen);
  return true;
}
function bukaStream(job, gen, url, headers, redirectKe) {
  return new Promise((resolve, reject) => {
    let u;
    try { u = new URL(url); } catch { reject(new Error("url tidak valid")); return; }
    const buat = u.protocol === "https:" ? httpsRequest : httpRequest;
    const req = buat(u, { headers }, res => {
      if ([301, 302, 303, 307, 308].includes(res.statusCode)
          && res.headers.location && redirectKe < 5) {
        res.resume();
        resolve(bukaStream(job, gen,
          new URL(res.headers.location, u).href, headers, redirectKe + 1));
        return;
      }
      resolve({ status: res.statusCode, headers: res.headers, stream: res });
    });
    if (job.generasi === gen) job.req = req; // cancel = req.destroy()
    req.on("error", reject);
    req.end();
  });
}
async function runDownload(job, gen) {
  try {
    await ensureData();
    await mkdir(dirname(job.dest), { recursive: true });
    const destSize = await stat(job.dest).then(st => st.size).catch(() => 0);
    if (job.total > 0 && destSize === job.total) {
      const shaOk = !job.sha256
        || (await sha256File(job.dest).catch(() => "")) === job.sha256.toLowerCase();
      if (shaOk) { await jobSelesai(job, gen); return; }
    }
    let offset = await stat(job.part).then(st => st.size).catch(() => 0);
    if (job.total > 0 && offset === job.total) { await finalisasiPart(job, gen); return; }
    if (job.total > 0 && offset > job.total) {
      await rm(job.part, { force: true }); offset = 0;
    }
    if (job.generasi !== gen) return;
    const headers = { "user-agent": "AsterOS/0.1.2" };
    if (offset > 0) headers.range = `bytes=${offset}-`;
    // Streaming http/https langsung (bukan fetch/undici): abort undici
    // pernah men-crash proses (assert parser paused) saat cancel.
    const r = await bukaStream(job, gen, job.url, headers, 0);
    if (job.generasi !== gen) { r.stream.destroy(); return; }
    if (r.status === 416 && job.total > 0 && offset === job.total) {
      r.stream.resume();
      await finalisasiPart(job, gen); return;
    }
    if (r.status < 200 || r.status >= 300) {
      r.stream.resume();
      throw new Error(`HTTP ${r.status} dari server unduhan`);
    }
    const append = offset > 0 && r.status === 206;
    if (!append) offset = 0;
    const cl = Number(r.headers["content-length"]) || 0;
    if (cl > 0) job.total = append ? offset + cl : cl;
    const handle = await open(job.part, append ? "a" : "w");
    try {
      for await (const chunk of r.stream) {
        if (job.generasi !== gen) throw errKode(0, "dibatalkan");
        await handle.write(chunk);
      }
    } finally { await handle.close().catch(() => {}); }
    if (job.generasi !== gen) return;
    const partSize = await stat(job.part).then(st => st.size).catch(() => 0);
    if (job.total > 0 && partSize < job.total)
      throw new Error(`unduhan terputus di ${partSize}/${job.total} byte`);
    await finalisasiPart(job, gen);
  } catch (e) {
    if (job.generasi !== gen || job.dibatalkan) return;
    await jobGagal(job, gen,
      `${String(e.message || e).slice(0, 300)} (.part dipertahankan, resume untuk melanjutkan)`);
  }
}
function buatJob(spec) {
  const job = { ...spec, status: "mengunduh", error: null, kecepatan: 0,
    lastBytes: 0, lastAt: Date.now(), req: null, dibatalkan: false,
    generasi: 1,
    id: "dl-" + Date.now().toString(16) + "-" + Math.random().toString(36).slice(2, 8) };
  try { // .part dibuat sejak job lahir: cancel sangat awal pun mempertahankannya
    mkdirSync(dirname(job.part), { recursive: true });
    writeFileSync(job.part, "", { flag: "a" });
    job.lastBytes = statSync(job.part).size;
  } catch {}
  dlJobs.set(job.id, job);
  runDownload(job, 1).catch(() => {});
  return jobJson(job);
}
function specDasar(jenis, namaFile) {
  const sub = ["fdroid", "microg", "aurora", "fdroid-app"].includes(jenis) ? "APK"
    : jenis === "tinydroid" ? "packages"
    : jenis === "update" ? "updates"
    : (/\.apk$/i.test(namaFile) ? "APK" : "Unduhan");
  return { dest: join(dataDir, sub, namaFile),
    part: join(dataDir, sub, namaFile + ".part"), berkas: `${sub}/${namaFile}` };
}
async function fdroidMeta(id) {
  const r = await fetch(`https://f-droid.org/api/v1/packages/${id}`);
  if (!r.ok) throw errKode(404, "paket tidak ditemukan di F-Droid");
  const d = await r.json().catch(() => null);
  const svc = d?.suggestedVersionCode || 0;
  if (!svc) throw errKode(404, "paket tidak ditemukan di F-Droid");
  const v = (d.packages || []).find(x => x.versionCode === svc) || (d.packages || [])[0];
  const url = `https://f-droid.org/repo/${id}_${svc}.apk`;
  return { versi: v?.versionName || "", versionCode: svc, url,
    ukuran: await headUkuran(url) };
}
async function jobFdroid(jenis, id, tampil) {
  const meta = await fdroidMeta(id);
  const namaFile = `${id}_${meta.versionCode}.apk`;
  return buatJob({ tampil: tampil || id, jenis, url: meta.url,
    total: meta.ukuran, sha256: null, packageId: id, versi: meta.versi,
    ...specDasar(jenis, namaFile),
    sumber: jenis === "aurora" ? "Aurora Store (F-Droid)"
      : jenis === "fdroid-app" ? "F-Droid resmi (f-droid.org)" : "F-Droid",
    ikon: `https://f-droid.org/repo/${id}/en-US/icon.png`,
    catatan: "sha256 tidak disediakan API F-Droid v1 untuk paket ini (index repo penuh ~84 MB tidak diunduh hanya untuk hash); ukuran diverifikasi dari Content-Length dan APK diparse (zip/AndroidManifest) setelah unduh" });
}
async function jobsMicrog() {
  const idx = await (await fetch("https://microg.org/fdroid/repo/index-v1.json"))
    .json().catch(() => null);
  if (!idx?.packages) throw errKode(502, "indeks repo microG tidak terjangkau");
  const tampilMap = [["com.google.android.gms", "microG GmsCore"],
    ["com.google.android.gsf", "microG GsfProxy"],
    ["com.android.vending", "microG FakeStore"]];
  const jobs = [];
  for (const [id, tampil] of tampilMap) {
    const v = (idx.packages[id] || [])[0];
    if (!v?.apkName) continue;
    const namaFile = namaBerkasAman(v.apkName);
    jobs.push(buatJob({ tampil, jenis: "microg",
      url: "https://microg.org/fdroid/repo/" + namaFile,
      total: Number(v.size) || 0,
      sha256: sha256Valid(v.hash) ? v.hash.toLowerCase() : null,
      packageId: id, versi: v.versionName || "",
      ...specDasar("microg", namaFile),
      sumber: "microG (repo resmi microg.org)", ikon: "",
      catatan: "sha256 dari index microG diverifikasi setelah unduh" }));
  }
  if (!jobs.length) throw errKode(502, "indeks microG tidak memuat paket yang dikenal");
  return jobs;
}
async function buatUnduhan(b) {
  const jenis = String(b?.jenis || "");
  const namaIn = String(b?.nama || "").trim();
  if (jenis === "tinydroid") return (await installTinydroid()).body;
  if (jenis === "microg") {
    const jobs = await jobsMicrog();
    return { ok: true, job: jobs[0], jobs };
  }
  if (jenis === "fdroid" || jenis === "aurora" || jenis === "fdroid-app") {
    const id = jenis === "fdroid-app" ? "org.fdroid.fdroid"
      : jenis === "aurora" && !b?.packageId
      ? "com.aurora.store" : String(b?.packageId || "");
    if (!validPackageId(id)) throw errKode(400, "packageId tidak valid");
    const tampil = namaIn && !/\.apk$/i.test(namaIn) ? namaIn
      : jenis === "fdroid-app" ? "F-Droid" : null;
    return { ok: true, job: await jobFdroid(jenis, id, tampil) };
  }
  if (jenis === "url" || jenis === "update") {
    let url = String(b?.url || "").trim();
    let total = Number(b?.ukuran) || 0;
    let sha = String(b?.sha256 || "").trim().toLowerCase() || null;
    let versi = String(b?.versi || "");
    if (jenis === "update" && !url) {
      if (!namaIn) throw errKode(400, "isi nama aset update atau url");
      const aset = await cariAsetUpdate(namaIn);
      url = aset.url; total = Number(aset.ukuran) || 0;
      sha = aset.sha256 || null; versi = aset.versi || "";
    }
    if (!/^https?:\/\//.test(url)) throw errKode(400, "url harus http/https");
    if (sha && !sha256Valid(sha)) throw errKode(400, "sha256 harus 64 hex");
    const dariUrl = url.split(/[?#]/)[0].split("/").pop() || "unduhan";
    let namaFile;
    if (namaIn && (namaIn.includes(".") || jenis === "update"))
      namaFile = namaBerkasAman(namaIn);
    else { try { namaFile = namaBerkasAman(decodeURIComponent(dariUrl)); }
      catch { namaFile = namaBerkasAman(dariUrl); } }
    if (!total) total = await headUkuran(url);
    const job = buatJob({
      tampil: namaIn && !namaIn.includes(".") ? namaIn : namaFile,
      jenis, url, total, sha256: sha,
      packageId: validPackageId(b?.packageId) ? b.packageId : null,
      versi, ...specDasar(jenis, namaFile),
      sumber: jenis === "update" ? "Update OS (GitHub Releases)" : "unduhan URL",
      ikon: "",
      catatan: sha ? "sha256 diverifikasi setelah unduh"
        : "tanpa sha256: hanya ukuran Content-Length yang diverifikasi" });
    return { ok: true, job };
  }
  throw errKode(400, "jenis harus fdroid|fdroid-app|microg|aurora|tinydroid|update|url");
}
/* ---------- registry aplikasi terinstall ---------- */
const registryFile = join(dataDir, "installed-apps.json");
let registryChain = Promise.resolve();
function withRegistry(fn) {
  const run = registryChain.then(fn, fn);
  registryChain = run.catch(() => {});
  return run;
}
async function readRegistry() {
  const d = await readJsonFile(registryFile, { apps: [] });
  return Array.isArray(d.apps) ? d.apps : [];
}
async function writeRegistry(apps) {
  await ensureData();
  await writeFile(registryFile, JSON.stringify({ apps }, null, 2), "utf8");
}
function normalisasiApp(a) {
  const nama = a.nama || a.label || String(a.id || "");
  return { id: String(a.id || ""), nama,
    label: a.label || nama,
    jenis: a.jenis || "android", packageId: a.packageId ?? null,
    versi: a.versi || "", ukuran: Number(a.ukuran) || 0, ikon: a.ikon || "",
    status: a.status || "terpasang", sumber: a.sumber || "",
    berkas: a.berkas || "", url: a.url || "",
    ...(a.labelDicek ? { labelDicek: true } : {}),
    ...(a.metaApkUkuran ? { metaApkUkuran: Number(a.metaApkUkuran) } : {}),
    ...(a.ditambah ? { ditambah: a.ditambah } : {}),
    ...(a.catatan ? { catatan: a.catatan } : {}) };
}
function registerApp(entry) {
  return withRegistry(async () => {
    const e = normalisasiApp(entry);
    const apps = await readRegistry();
    const i = apps.findIndex(x => x.id === e.id);
    if (i >= 0) apps[i] = e; else apps.push(e);
    await writeRegistry(apps);
  });
}
function installedApps() {
  return withRegistry(async () => {
    let registry = await readRegistry();
    let berubah = false;
    for (const q of await readQueue()) {
      if (!q.nama) continue;
      const id = q.packageId || stemBerkas(q.nama);
      const berkas = "APK/" + q.nama;
      const ukuran = await stat(join(dataDir, "APK", q.nama))
        .then(st => st.size).catch(() => Number(q.ukuran) || 0);
      const entry = normalisasiApp({ id,
        nama: q.label || NAMA_DIKENAL[q.packageId] || q.packageId || stemBerkas(q.nama),
        jenis: "android", packageId: q.packageId || null, versi: q.versi || "",
        ukuran,
        ikon: String(q.sumber || "").includes("F-Droid") && q.packageId
          ? `https://f-droid.org/repo/${q.packageId}/en-US/icon.png` : "",
        status: q.status || "antre — siap dipasang ke Tinydroid",
        sumber: q.sumber || "", berkas, url: "", ditambah: q.ditambah });
      const i = registry.findIndex(x => x.id === id);
      if (i >= 0) {
        if (registry[i].berkas !== berkas) {
          const namaLama = registry[i].nama;
          registry[i] = { ...entry, nama: namaLama || entry.nama };
          berubah = true;
        }
      } else { registry.push(entry); berubah = true; }
    }
    // Perbaiki registry lama yang namanya masih package/stem: parse
    // ulang APK di data/APK (label+ikon+package+versi asli), ditandai
    // labelDicek+metaApkUkuran agar tidak diparse ulang terus.
    const antrean = await readQueue();
    let antreanBerubah = false;
    for (const entry of registry) {
      const namaFile = String(entry.berkas || "").split("/").pop();
      if (!/\.apk$/i.test(namaFile)) continue;
      const apkPath = join(dataDir, "APK", namaFile);
      const st = await stat(apkPath).catch(() => null);
      if (!st) continue;
      const namaBuruk = !entry.nama || entry.nama === entry.id
        || entry.nama === entry.packageId
        || entry.nama === stemBerkas(namaFile)
        || /^[a-zA-Z][\w]*(\.[a-zA-Z][\w]*)+$/.test(entry.nama || "");
      const sudahDicek = entry.labelDicek && entry.metaApkUkuran === st.size;
      if (sudahDicek && !namaBuruk) continue;
      if (!namaBuruk && entry.ikon && entry.packageId && sudahDicek) continue;
      const meta = await apkMetaFile(apkPath);
      const packageId = meta.packageId || entry.packageId || "";
      const label = labelTerbaik(meta, entry.nama, packageId, namaFile);
      if (entry.nama !== label) { entry.nama = label; berubah = true; }
      entry.label = label;
      if (packageId && entry.packageId !== packageId) {
        entry.packageId = packageId; berubah = true;
      }
      if (meta.versi && entry.versi !== meta.versi) {
        entry.versi = meta.versi; berubah = true;
      }
      const ikon = await simpanIkonApk(packageId || entry.id, meta);
      if (ikon && entry.ikon !== ikon) { entry.ikon = ikon; berubah = true; }
      if (entry.ukuran !== st.size) { entry.ukuran = st.size; berubah = true; }
      if (!sudahDicek) {
        entry.labelDicek = true; entry.metaApkUkuran = st.size; berubah = true;
      }
      for (const q of antrean) {
        if (q.nama === namaFile && q.label !== label) {
          q.label = label;
          if (packageId) q.packageId = packageId;
          antreanBerubah = true;
        }
      }
    }
    // APK di data/APK yang belum terdaftar: daftarkan label aslinya.
    {
      const berkasAda = new Set(registry.map(x => x.berkas));
      let namaBerkas = [];
      try { namaBerkas = (await readdir(join(dataDir, "APK"))).sort(); } catch {}
      for (const namaFile of namaBerkas) {
        if (!/\.apk$/i.test(namaFile)) continue;
        const berkas = "APK/" + namaFile;
        if (berkasAda.has(berkas)) continue;
        const apkPath = join(dataDir, "APK", namaFile);
        const meta = await apkMetaFile(apkPath);
        const packageId = meta.packageId || "";
        const id = packageId || stemBerkas(namaFile);
        if (registry.some(x => x.id === id)) continue;
        const label = labelTerbaik(meta, "", packageId, namaFile);
        const ukuran = await stat(apkPath).then(st => st.size).catch(() => 0);
        registry.push(normalisasiApp({ id, nama: label, label,
          jenis: "android", packageId: packageId || null,
          versi: meta.versi, ukuran,
          ikon: await simpanIkonApk(id, meta),
          status: "antre — siap dipasang ke Tinydroid",
          sumber: "data/APK", berkas, url: "",
          labelDicek: true, metaApkUkuran: ukuran }));
        berubah = true;
      }
    }
    if (antreanBerubah) await writeQueue(antrean);
    if (berubah) await writeRegistry(registry);
    const out = registry.map(normalisasiApp);
    const ada = id => out.some(x => x.id === id);
    for (const w of await readWebapps()) {
      if (!w.id || ada(w.id)) continue;
      const jenis = String(w.url || "").startsWith("/artcraft/")
        || String(w.id).endsWith("-artcraft") ? "artcraft" : "web";
      out.push(normalisasiApp({ id: w.id, nama: w.nama || "", jenis,
        packageId: null, versi: "", ukuran: 0, ikon: w.ikon || "",
        status: "terpasang", sumber: w.sumberUrl || "web",
        berkas: "", url: w.url || "" }));
    }
    for (const [slug, tampil] of [["wordcraft", "WordCraft (ArtCraft)"],
        ["gridcraft", "GridCraft (ArtCraft)"], ["deckcraft", "DeckCraft (ArtCraft)"]]) {
      const dasar = join(root, "artcraft", slug + "-web");
      let sub = null;
      try { sub = (await readdir(dasar)).find(n => n.startsWith(slug + "-web-")); }
      catch {}
      if (!sub) continue;
      const versi = sub.slice((slug + "-web-").length);
      const id = slug + "-artcraft";
      const berkas = `artcraft/${slug}-web/${sub}`;
      const ukuran = await dirSize(join(dasar, sub)).catch(() => 0);
      const i = out.findIndex(x => x.id === id);
      if (i >= 0) {
        if (!out[i].versi) out[i].versi = versi;
        if (!out[i].ukuran) out[i].ukuran = ukuran;
        if (!out[i].berkas) out[i].berkas = berkas;
      } else out.push(normalisasiApp({ id, nama: tampil, jenis: "artcraft",
        packageId: null, versi, ukuran, ikon: "", status: "terpasang",
        sumber: "ArtCraft (paket lokal)", berkas, url: `/artcraft/${slug}/` }));
    }
    for (const pkg of await savedPackages()) {
      const id = "linux:" + pkg;
      if (ada(id)) continue;
      out.push(normalisasiApp({ id, nama: pkg, jenis: "linux",
        packageId: null, versi: "", ukuran: 0, ikon: "",
        status: "tersimpan — dipasang ulang tiap boot",
        sumber: "Alpine (packages.json)", berkas: "", url: "" }));
    }
    return out;
  });
}
async function hapusInstalled(id) {
  const apps = await installedApps();
  const target = apps.find(x => x.id === id);
  if (!target) throw errKode(404, "aplikasi tidak ditemukan: " + id);
  let catatan = "";
  await withRegistry(async () => {
    await writeRegistry((await readRegistry()).filter(x => x.id !== id));
    if (target.jenis === "android") {
      const namaFile = String(target.berkas || "").split("/").pop();
      if (namaFile) {
        await rm(join(dataDir, "APK", namaFile), { force: true });
        for (const ext of ["png", "webp", "jpg"])
          await rm(join(dataDir, "icons", id + "." + ext), { force: true });
        await writeQueue((await readQueue()).filter(x => x.nama !== namaFile));
      }
    } else if (target.jenis === "web" || target.jenis === "artcraft") {
      await writeWebapps((await readWebapps()).filter(x => x.id !== id));
      if (target.jenis === "artcraft")
        catatan = "entri webapp/registry dihapus; folder paket ArtCraft lokal tetap ada sehingga aplikasi bawaan ini muncul lagi di daftar";
    } else if (target.jenis === "linux") {
      const pkg = id.replace(/^linux:/, "");
      await ensureData();
      await writeFile(savedPkgsFile, JSON.stringify(
        { packages: (await savedPackages()).filter(x => x !== pkg) }, null, 2), "utf8");
      catatan = "paket dikeluarkan dari packages.json; guest yang sedang jalan baru berubah setelah boot ulang";
    }
  });
  return { ok: true, dihapus: id, apps: await installedApps(),
    ...(catatan ? { catatan } : {}) };
}
/* ---------- update OS (GitHub Releases) ---------- */
const semverBagian = v => String(v || "").trim().replace(/^v/, "")
  .split(/[-+]/)[0].split(".").map(x => parseInt(x, 10) || 0);
function adaUpdateDari(terbaru) {
  const a = semverBagian(terbaru), b = semverBagian(versiSaatIni());
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    if ((a[i] || 0) !== (b[i] || 0)) return (a[i] || 0) > (b[i] || 0);
  }
  return false;
}
function hasilUpdateJson(hasil, dariCache, error) {
  return { versiSaatIni: versiSaatIni(),
    versiTerbaru: hasil.versiTerbaru || null,
    adaUpdate: !!hasil.versiTerbaru && adaUpdateDari(hasil.versiTerbaru),
    catatan: hasil.catatan || "", aset: hasil.aset || [],
    dicekPada: hasil.dicekPada || null, sumber: hasil.sumber || null,
    dariCache, error: error || null };
}
const stripTags = s => String(s || "").replace(/<[^>]*>/g, " ")
  .replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">")
  .replace(/&quot;/g, '"').replace(/&#39;|&apos;/g, "'")
  .replace(/\s+/g, " ").trim();
function parseAtom(body) {
  const entry = (String(body).match(/<entry>([\s\S]*?)<\/entry>/) || [])[1];
  if (!entry) return null;
  const link = (entry.match(/href="([^"]+)"/) || [])[1] || "";
  const tag = link.split("/tag/").pop() || "";
  const judul = stripTags((entry.match(/<title>([\s\S]*?)<\/title>/) || [])[1] || "");
  const versi = (tag && tag !== link ? tag : judul).replace(/^v/, "").trim();
  if (!versi) return null;
  const isi = (entry.match(/<content[^>]*>([\s\S]*?)<\/content>/) || [])[1] || "";
  return { versiTerbaru: versi, catatan: stripTags(isi).slice(0, 4000),
    aset: [], sumber: "atom", dicekPada: new Date().toISOString() };
}
async function updateCheck(force) {
  await ensureData();
  const api = process.env.ASTER_UPDATE_API?.trim()
    || "https://api.github.com/repos/Ruselmi/asteros/releases/latest";
  const cacheFile = join(dataDir, "update-cache.json");
  const cache = await readJsonFile(cacheFile, {});
  const cacheHasil = cache.apiUrl === api && cache.hasil?.versiTerbaru
    ? cache.hasil : null;
  const umur = Math.floor(Date.now() / 1000) - (Number(cache.dicekPadaUnix) || 0);
  if (!force && cacheHasil && umur < 6 * 3600)
    return hasilUpdateJson(cacheHasil, true, null);
  let errorApi = "";
  try {
    const headers = { "user-agent": "AsterOS/0.1.2",
      accept: "application/vnd.github+json" };
    if (cache.apiUrl === api && cache.etag) headers["if-none-match"] = cache.etag;
    const r = await fetch(api, { headers, signal: AbortSignal.timeout(20000) });
    if (r.status === 304 && cacheHasil) {
      const hasil = { ...cacheHasil, dicekPada: new Date().toISOString() };
      await writeFile(cacheFile, JSON.stringify({ etag: cache.etag, apiUrl: api,
        dicekPadaUnix: Math.floor(Date.now() / 1000), hasil }, null, 2), "utf8");
      return hasilUpdateJson(hasil, true, null);
    }
    if (r.ok) {
      const d = await r.json().catch(() => null);
      if (d?.tag_name) {
        const hasil = { versiTerbaru: String(d.tag_name).replace(/^v/, ""),
          catatan: String(d.body || "").slice(0, 4000),
          aset: (d.assets || []).map(a => ({
            nama: a.name || "", ukuran: Number(a.size) || 0,
            url: a.browser_download_url || "",
            sha256: /^sha256:[0-9a-fA-F]{64}$/.test(a.digest || "")
              ? a.digest.slice(7).toLowerCase() : null })),
          sumber: "github-api", dicekPada: new Date().toISOString() };
        await writeFile(cacheFile, JSON.stringify(
          { etag: r.headers.get("etag"), apiUrl: api,
            dicekPadaUnix: Math.floor(Date.now() / 1000), hasil }, null, 2), "utf8");
        return hasilUpdateJson(hasil, false, null);
      }
      errorApi = "respons API update tanpa tag_name";
    } else errorApi = "API update HTTP " + r.status;
  } catch (e) { errorApi = "fetch gagal: " + String(e.message || e).slice(0, 200); }
  const m = api.match(/^https:\/\/api\.github\.com\/repos\/([^/]+)\/([^/]+)\//);
  if (m) {
    try {
      const r = await fetch(`https://github.com/${m[1]}/${m[2]}/releases.atom`,
        { headers: { "user-agent": "AsterOS/0.1.2" },
          signal: AbortSignal.timeout(20000) });
      if (r.ok) {
        const hasil = parseAtom(await r.text());
        if (hasil) {
          await writeFile(cacheFile, JSON.stringify({ etag: null, apiUrl: api,
            dicekPadaUnix: Math.floor(Date.now() / 1000), hasil }, null, 2), "utf8");
          return hasilUpdateJson(hasil, false,
            `${errorApi}; memakai atom feed (aset tidak tersedia di atom)`);
        }
      }
    } catch {}
  }
  if (cacheHasil)
    return hasilUpdateJson(cacheHasil, true,
      `cek update gagal (${errorApi}); menampilkan cache terakhir`);
  return { versiSaatIni: versiSaatIni(), versiTerbaru: null, adaUpdate: false,
    catatan: "", aset: [], dicekPada: new Date().toISOString(),
    sumber: null, dariCache: false, error: errorApi };
}
async function cariAsetUpdate(nama) {
  for (const force of [false, true]) {
    const hasil = await updateCheck(force);
    const a = (hasil.aset || []).find(x => x.nama === nama);
    if (a) return { ...a, versi: hasil.versiTerbaru || "" };
  }
  throw errKode(404, "aset update tidak ditemukan di rilis terbaru: " + nama);
}
async function updateInstall(jobId) {
  const job = dlJobs.get(jobId);
  if (!job) throw errKode(404, "job update tidak ditemukan (backend restart?)");
  const ada = await stat(job.dest).then(() => true).catch(() => false);
  if (job.status !== "selesai" || !ada)
    throw errKode(409, `berkas update belum selesai diunduh (status ${job.status})`);
  const nama = job.dest.split(sep).pop(), rendah = nama.toLowerCase();
  if (rendah.endsWith(".apk"))
    return { ok: true, aksi: "apk", berkas: job.berkas,
      catatan: "Buka berkas ini dengan installer Android untuk memasang update AsterOS; backend tidak memasang APK host secara diam-diam." };
  if (rendah.endsWith(".exe") && rendah.includes("setup")) {
    if (process.platform !== "win32")
      return { ok: false, aksi: "manual", berkas: job.berkas,
        catatan: "Ini installer Windows (Setup.exe) dan backend ini tidak berjalan di Windows, jadi tidak dijalankan di sini. Jalankan berkas ini di Windows untuk update." };
    spawn(job.dest, [], { detached: true, stdio: "ignore" }).unref();
    return { ok: true, aksi: "setup", berkas: job.berkas,
      catatan: "Installer Windows dijalankan; ikuti jendela installer untuk menyelesaikan update." };
  }
  if (rendah.endsWith(".exe") && rendah.includes("portable")) {
    const exe = process.execPath;
    const bat = join(dirname(job.dest), "pasang-update-portable.bat");
    await writeFile(bat,
      "@echo off\r\nrem Update portable AsterOS: tunggu backend berhenti, ganti, jalankan ulang.\r\n"
      + "timeout /t 3 /nobreak >nul\r\n"
      + `copy /Y "${job.dest}" "${exe}"\r\nstart "" "${exe}"\r\ndel "%~f0"\r\n`, "utf8");
    if (process.platform !== "win32")
      return { ok: false, aksi: "manual", berkas: job.berkas,
        catatan: "Skrip pasang-update-portable.bat sudah ditulis di folder updates, tetapi backend ini tidak berjalan di Windows sehingga .bat tidak dijalankan di sini. Di Windows skrip itu menunggu, mengganti berkas portable, lalu menjalankan ulang." };
    spawn("cmd", ["/C", bat], { detached: true, stdio: "ignore" }).unref();
    return { ok: true, aksi: "portable-bat", berkas: job.berkas,
      catatan: "Skrip pasang-update-portable.bat dijalankan: menunggu backend berhenti, mengganti berkas portable, lalu menjalankan ulang. Tutup AsterOS agar penggantian berjalan." };
  }
  return { ok: true, aksi: "manual", berkas: job.berkas,
    catatan: "Format berkas update ini tidak dipasang otomatis oleh backend; pasang manual dari berkas yang sudah terunduh." };
}

const escAttr = s => String(s).replace(/"/g, "&quot;");
const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://localhost");
  const send = (code, type, body) => {
    res.writeHead(code, { ...headers, "Content-Type": type });
    res.end(req.method === "HEAD" ? undefined : body);
  };
  const json = (code, obj) => send(code, "application/json; charset=utf-8", JSON.stringify(obj, null, 2));
  try {
    if (req.method === "GET" || req.method === "HEAD") {
      if (url.pathname === "/" || url.pathname === "/index.html")
        return send(200, "text/html; charset=utf-8", await readFile(shellFile));
      // ArtCraft office (WASM resmi storytold, paket artcraft-office):
      // /artcraft/<wordcraft|gridcraft|deckcraft>/... dari artcraft/<app>-web/<app>-web-<versi>/
      if (url.pathname.startsWith("/artcraft/")) {
        const bagian = url.pathname.split("/").filter(Boolean).map(decodeURIComponent);
        const app = bagian[1];
        if (!["wordcraft", "gridcraft", "deckcraft"].includes(app))
          return json(404, { error: "aplikasi ArtCraft tidak dikenal" });
        const dasar = join(root, "artcraft", app + "-web");
        let sub = null;
        try { sub = (await readdir(dasar)).find(n => n.startsWith(app + "-web-")); } catch {}
        if (!sub) return json(404, { error: "paket artcraft-office belum terpasang" });
        const rel = bagian.slice(2).join("/") || "index.html";
        const abs = resolve(dasar, sub, rel);
        if (!abs.startsWith(resolve(dasar, sub) + sep)) return json(400, { error: "path tidak valid" });
        const mime = { ".html": "text/html; charset=utf-8", ".js": "text/javascript",
          ".wasm": "application/wasm", ".css": "text/css", ".json": "application/json",
          ".ico": "image/x-icon", ".png": "image/png", ".svg": "image/svg+xml" }[extname(abs)] || "application/octet-stream";
        try { return send(200, mime, await readFile(abs)); }
        catch { return json(404, { error: "berkas ArtCraft tidak ada" }); }
      }
      if (url.pathname === "/api/game/library") return json(200, await gameLibrary());
      if (url.pathname === "/api/game/perf") return json(200, await gamePerf());
      if (url.pathname === "/api/monitor/live") return json(200, await monitorLive());
      if (url.pathname === "/api/os/settings") return json(200, await osSettingsStatus());
      if (url.pathname === "/api/ram/adaptive") return json(200, await ramStatus());
      if (url.pathname === "/api/health")
        return json(200, { ok: true, app: "asteros-backend",
          versi: versiSaatIni(), platform: platformHost(),
          port: portAktif, pid: process.pid,
          sidecar: process.env.ASTER_SIDECAR === "1",
          tinydroidVersiBundel: TD_VERSI, tinydroidLisensi: TD_LISENSI });
      if (url.pathname === "/api/downloads")
        return json(200, { jobs: [...dlJobs.values()].map(jobJson) });
      if (url.pathname === "/api/apps/installed")
        return json(200, { apps: await installedApps() });
      if (url.pathname === "/api/apps/icon") {
        const id = String(url.searchParams.get("id") || "");
        if (!id || !/^[A-Za-z0-9._-]+$/.test(id) || id.includes(".."))
          return json(400, { error: "id ikon tidak valid" });
        for (const [ext, mime] of [["png", "image/png"],
            ["webp", "image/webp"], ["jpg", "image/jpeg"]]) {
          try {
            const buf = await readFile(join(dataDir, "icons", id + "." + ext));
            res.writeHead(200, { ...headers, "Content-Type": mime,
              "Cache-Control": "public, max-age=86400" });
            return res.end(req.method === "HEAD" ? undefined : buf);
          } catch {}
        }
        return json(404, { error: "ikon tidak ditemukan" });
      }
      if (url.pathname === "/api/update/check")
        return json(200, await updateCheck(url.searchParams.get("force") === "1"));
      if (url.pathname === "/api/webapps") return json(200, { webapps: await readWebapps() });
      if (url.pathname === "/api/status") return json(200, await status());
      if (url.pathname === "/api/containers")
        return json(200, { containers: await containers(), jaringanLokal: await jaringanLokal() });
      if (url.pathname === "/api/storage") {
        await ensureData();
        const info = await storageInfo(dataDir, dirSize);
        for (const f of info.folder) {
          let berkas = 0;
          try {
            const hitung = async d => {
              for (const e of await readdir(d, { withFileTypes: true })) {
                if (e.isDirectory()) await hitung(join(d, e.name));
                else if (e.isFile()) berkas++;
              }
            };
            await hitung(join(dataDir, f.nama));
          } catch {}
          f.berkas = berkas;
        }
        return json(200, info);
      }
      if (url.pathname === "/api/packages/installed") {
        const [terpasang, tersimpan] = await Promise.all([installedPackages(), savedPackages()]);
        return json(200, { terpasang, tersimpan, catatan: "paket tersimpan dipasang ulang otomatis tiap VM boot" });
      }
      if (url.pathname === "/api/packages/search") {
        const q = String(url.searchParams.get("q") || "").trim().toLowerCase();
        if (!/^[a-z0-9+_.-]{1,40}$/.test(q)) return json(400, { error: "kata cari tidak valid" });
        const r = await execGuest("alpine", `apk search -v '*${q}*' 2>/dev/null | head -60`, 60000);
        const hasil = String(r.stdout || "").split("\n").filter(Boolean).map(line => {
          const m = line.match(/^(.+)-([0-9][^ ]*) - (.*)$/);
          return m ? { nama: m[1], versi: m[2], deskripsi: m[3] } : { nama: line, versi: "", deskripsi: "" };
        });
        const terpasang = new Set((await installedPackages()).map(x => x.nama));
        for (const h of hasil) h.terpasang = terpasang.has(h.nama);
        return json(200, { q, hasil, exitCode: r.exitCode, error: r.error || null });
      }
      if (url.pathname === "/api/packages/info") {
        const name = validPkg(url.searchParams.get("name"));
        const r = await execGuest("alpine", `apk info -a ${name} 2>&1 | head -40`, 60000);
        return json(200, { nama: name, info: r.stdout, exitCode: r.exitCode });
      }
      if (url.pathname === "/api/monitor") {
        const procScript = "for p in /proc/[0-9]*; do set -- $(cat $p/stat 2>/dev/null); " +
          "[ -n \"$1\" ] && echo \"$1|$(( ${14:-0} + ${15:-0} ))|$3|$2\"; done";
        const procRss = "for p in /proc/[0-9]*; do echo \"$(basename $p)|$(awk '/VmRSS/{print \$2}' $p/status 2>/dev/null)\"; done";
        const script = "echo ===STAT===; cat /proc/stat; echo ===NETDEV===; cat /proc/net/dev; " +
          "echo ===DISKSTATS===; cat /proc/diskstats; echo ===UPTIME1===; cat /proc/uptime; echo ===PROCS===; " + procScript + "; " +
          "sleep 1; echo ===INTERVAL===; echo 1; " +
          "echo ===STAT2===; cat /proc/stat; echo ===NETDEV2===; cat /proc/net/dev; " +
          "echo ===DISKSTATS2===; cat /proc/diskstats; echo ===UPTIME2===; cat /proc/uptime; echo ===PROCS2===; " + procScript + "; " +
          "echo ===PROCRSS===; " + procRss + "; " +
          "echo ===UPTIME===; uptime; echo ===UPTIMESEC===; cat /proc/uptime; " +
          "echo ===LOAD===; cat /proc/loadavg; " +
          "echo ===FREE===; free -m; echo ===SWAP===; cat /proc/swaps; " +
          "echo ===DF===; df -h / /opt/alpine 2>/dev/null; echo ===DFK===; df -k / /opt/alpine 2>/dev/null | tail -n +2; " +
          "echo ===PS===; ps; " +
          "echo ===NET===; aster-net list; echo ===MEM===; head -5 /proc/meminfo; " +
          "echo ===MEMINFO===; cat /proc/meminfo";
        const r = await execGuest("host", script, 30000);
        const sections = {};
        let cur = null;
        for (const line of String(r.stdout || "").split("\n")) {
          const m = line.match(/^===(\w+)===$/);
          if (m) { cur = m[1].toLowerCase(); sections[cur] = ""; }
          else if (cur) sections[cur] += line + "\n";
        }
        for (const k in sections) sections[k] = sections[k].trim();
        const live = await monitorLive();
        return json(200, { vmHidup: !!vm, bootMs: r.bootMs ?? null, sections,
          host: live.host, backend: live.backend, penyimpanan: live.penyimpanan,
          guest: r.ok ? parseGuestMonitor(sections)
            : { boot: !!vm, error: r.error || "exec guest gagal" },
          tinydroid: live.tinydroid,
          containers: await containers(), jaringanLokal: await jaringanLokal(),
          error: r.error || null });
      }
if (url.pathname === "/api/flatpak/search") {
        const q = String(url.searchParams.get("q") || "").trim();
        if (!/^[\w .+-]{1,60}$/.test(q)) return json(400, { error: "kata cari tidak valid" });
        const d = await flathubJson("/search", { method: "POST", body: JSON.stringify({ query: q }) });
        const antrean = new Set((await readFlatpakQueue()).map(x => x.id));
        const hasil = (d.hits || []).slice(0, 24).map(h => ({
          id: h.app_id || String(h.id || "").replace(/_/g, "."),
          nama: h.name || "", ringkasan: h.summary || "", ikon: h.icon || "",
          pengembang: h.developer_name || "", lisensi: h.project_license || "",
          arsitektur: h.arches || [], terverifikasi: !!h.verification_verified,
          unduhanSebulan: h.installs_last_month || 0,
          antre: antrean.has(h.app_id || String(h.id || "").replace(/_/g, ".")),
        })).filter(h => FLATPAK_ID_RE.test(h.id));
        return json(200, { q, hasil, sumber: "Flathub (flathub.org/api/v2)" });
      }
      if (url.pathname === "/api/flatpak/info") {
        const id = String(url.searchParams.get("id") || "");
        if (!FLATPAK_ID_RE.test(id)) return json(400, { error: "id Flatpak tidak valid" });
        return json(200, await flatpakInfo(id));
      }
if (url.pathname === "/api/flatpak/icon") {
        const target = String(url.searchParams.get("u") || "");
        let u;
        try { u = new URL(target); } catch { return json(400, { error: "url ikon tidak valid" }); }
        if (u.protocol !== "https:" || u.hostname !== "dl.flathub.org")
          return json(400, { error: "ikon hanya dari dl.flathub.org" });
        const r = await fetch(u);
        if (!r.ok) return json(502, { error: "ikon Flathub HTTP " + r.status });
        const buf = Buffer.from(await r.arrayBuffer());
        if (buf.length > 512 * 1024) return json(413, { error: "ikon terlalu besar" });
        res.writeHead(200, { ...headers,
          "Content-Type": r.headers.get("content-type") || "image/png",
          "Cache-Control": "public, max-age=86400" });
        return res.end(req.method === "HEAD" ? undefined : buf);
      }
      if (url.pathname === "/api/webapps/icon") {
        const target = String(url.searchParams.get("u") || "");
        try {
          const r = await fetchPublik(target, 512 * 1024);
          if (r.type && !r.type.startsWith("image/"))
            return json(502, { error: "ikon webapp bukan gambar" });
          res.writeHead(200, { ...headers,
            "Content-Type": r.type || "image/png",
            "Cache-Control": "public, max-age=86400" });
          return res.end(req.method === "HEAD" ? undefined : r.buf);
        } catch (e) { return json(e.code || 502, { error: e.message }); }
      }
      if (url.pathname === "/api/flatpak/queue")
        return json(200, { antrean: await readFlatpakQueue() });
      if (url.pathname === "/api/flatpak/status") {
        const tersimpan = await savedPackages();
        let uji = null;
        if (vm) {
          const r = await execGuest("alpine",
            "flatpak --version 2>&1; bwrap --ro-bind / / --dev /dev echo bwrap-ok 2>&1; unshare -Urm echo userns-ok 2>&1", 30000)
            .catch(e => ({ stdout: "", error: String(e.message || e) }));
          uji = { output: cap(r.stdout), bwrapJalan: /bwrap-ok/.test(r.stdout || ""),
            usernsJalan: /userns-ok/.test(r.stdout || "") };
        }
        return json(200, {
          paketTerpasang: tersimpan.includes("flatpak"),
          catatan: "Aplikasi Flatpak belum bisa dijalankan di unkernel: bubblewrap gagal membuat mount slave, user namespace ditolak, dbus tidak ada, dan jaringan guest hanya menjangkau mirror Alpine. Aplikasi Flathub masuk antrean persisten sampai runtime-nya bisa jalan.",
          uji, antrean: await readFlatpakQueue(),
        });
      }
      if (url.pathname === "/api/android/tinydroid/status")
        return json(200, await tinydroidStatus());
      if (url.pathname === "/api/android") {
        const antrean = await readQueue();
        for (const a of antrean) {
          try { a.ukuran = (await stat(join(dataDir, "APK", a.nama))).size; a.berkasAda = true; }
          catch { a.berkasAda = false; }
        }
        return json(200, { tinydroid: await tinydroidStatus(),
          jaringan: { hostDariApk: "10.0.2.2", backendDariApk: "http://10.0.2.2:8787",
            adb: "127.0.0.1:5555", folderBersama: "/sdcard/Computer",
            catatan: "APK -> backend AsterOS lewat 10.0.2.2:8787 (/api/status, /api/exec, /api/files). Container Alpine hidup di unkernel, jadi APK tidak menembak IP container langsung; backend yang meneruskan." },
          microg: { terintegrasi: false,
            apkSiap: antrean.filter(a => String(a.sumber || "").startsWith("microG")).map(a => a.nama),
            catatan: antrean.some(a => String(a.sumber || "").startsWith("microG"))
              ? "APK microG asli sudah di antrean; pasang lewat Tinydroid. Berfungsi penuh butuh signature spoofing; Play Integrity tetap tidak lolos."
              : "microG belum disiapkan. Tombol Siapkan APK microG mengunduh GmsCore+GsfProxy+FakeStore asli dari repo resmi microg.org ke antrean." },
          antrean });
      }
      if (url.pathname === "/api/android/fdroid/info") {
        const id = String(url.searchParams.get("packageId") || "");
        if (!/^[a-zA-Z][\w]*(\.[a-zA-Z][\w]*)+$/.test(id)) return json(400, { error: "packageId tidak valid" });
        const r = await fetch(`https://f-droid.org/api/v1/packages/${id}`);
        if (!r.ok) return json(404, { error: "paket tidak ditemukan di F-Droid" });
        const d = await r.json();
        const v = (d.packages || []).find(x => x.versionCode === d.suggestedVersionCode) || (d.packages || [])[0];
        const apkUrl = `https://f-droid.org/repo/${id}_${d.suggestedVersionCode}.apk`;
        return json(200, { packageId: id, versi: v?.versionName || "",
          versionCode: d.suggestedVersionCode, ukuran: await headUkuran(apkUrl),
          ikon: `https://f-droid.org/repo/${id}/en-US/icon.png`, url: apkUrl });
      }
      if (url.pathname.startsWith("/api/state/")) {
        const name = url.pathname.slice("/api/state/".length);
        if (!STATE_NAMES.has(name)) return json(404, { error: "state tidak dikenal" });
        return json(200, await readJsonFile(join(dataDir, `state-${name}.json`), {}));
      }
      if (url.pathname === "/api/search") {
        const q = String(url.searchParams.get("q") || "").trim().toLowerCase();
        if (!q) return json(200, { berkas: [], paket: [], apk: [] });
        const berkas = (await walkFiles("", [])).filter(i => i.nama.toLowerCase().includes(q)).slice(0, 30);
        let paket = [];
        try { paket = (await installedPackages()).filter(x => x.nama.includes(q)).slice(0, 20); } catch {}
        const apk = (await readQueue()).filter(a => a.nama.toLowerCase().includes(q));
        return json(200, { q, berkas, paket, apk });
      }
      if (url.pathname === "/api/files/download") {
        const { abs, rel } = await safeExisting(url.searchParams.get("path") || "");
        const st = await stat(abs);
        if (!st.isFile()) return json(400, { error: "bukan berkas" });
        if (st.size > 128 * 1024 * 1024) return json(413, { error: "berkas terlalu besar" });
        const nama = rel.split("/").pop().replace(/"/g, "");
        res.writeHead(200, { ...headers,
          "Content-Type": MIME[extOf(nama)] || "application/octet-stream",
          "Content-Disposition": `${url.searchParams.get("inline") ? "inline" : "attachment"}; filename="${nama}"`,
          "Content-Length": st.size });
        return res.end(req.method === "HEAD" ? undefined : await readFile(abs));
      }

      if (url.pathname === "/api/browser/status")
        return json(200, { servo: await servoStatus(), chromium: await chromiumStatus(),
          host: { aktif: true, catatan: "Mode Host memakai WebView/WebKit mesin OS host lewat iframe; situs yang menolak iframe jatuh ke Proxy/Servo/Chromium." },
          proxy: { aktif: true, catatan: "Proxy backend + webview host untuk interaksi; alamat lokal/pribadi ditolak." } });
      if (url.pathname === "/api/browser/servo") {
        const w = Math.min(1600, Math.max(320, Number(url.searchParams.get("w")) || 1000));
        const h = Math.min(1600, Math.max(320, Number(url.searchParams.get("h")) || 750));
        const buf = await servoRender(url.searchParams.get("url") || "", w, h);
        res.writeHead(200, { ...headers, "Content-Type": "image/png", "Content-Length": buf.length });
        return res.end(buf);
      }
      if (url.pathname === "/api/browser/chromium") {
        const w = Math.min(1600, Math.max(320, Number(url.searchParams.get("w")) || 1000));
        const h = Math.min(1600, Math.max(320, Number(url.searchParams.get("h")) || 750));
        const buf = await chromiumRender(url.searchParams.get("url") || "", w, h);
        res.writeHead(200, { ...headers, "Content-Type": "image/png", "Content-Length": buf.length });
        return res.end(buf);
      }
      if (url.pathname === "/api/proxy") {
        const target = String(url.searchParams.get("url") || "");
        let u;
        try { u = new URL(target); } catch { return json(400, { error: "URL tidak valid" }); }
        if (!/^https?:$/.test(u.protocol)) return json(400, { error: "hanya http/https" });
        const hn = u.hostname.toLowerCase();
        if (hn === "localhost" || hn.endsWith(".local") || /^127\./.test(hn) ||
            /^10\./.test(hn) || /^192\.168\./.test(hn) || /^172\.(1[6-9]|2\d|3[01])\./.test(hn) ||
            hn === "::1" || hn === "0.0.0.0")
          return json(403, { error: "alamat lokal/pribadi ditolak" });
        const r = await fetch(u, { redirect: "follow",
          headers: { "user-agent": "AsterOS-Browser/0.1 (webview host; Servo belum terintegrasi)" } });
        const type = r.headers.get("content-type") || "application/octet-stream";
        const buf = Buffer.from(await r.arrayBuffer());
        if (buf.length > 16 * 1024 * 1024) return json(413, { error: "halaman terlalu besar" });
        if (type.includes("text/html")) {
          let html = buf.toString("utf8");
          html = html.replace(/<meta[^>]+http-equiv=["']?content-security-policy["']?[^>]*>/gi, "");
          const base = `<base href="${escAttr(r.url)}">`;
          html = /<head[^>]*>/i.test(html) ? html.replace(/<head[^>]*>/i, m => m + base) : base + html;
          return send(200, "text/html; charset=utf-8", html);
        }
        res.writeHead(200, { ...headers, "Content-Type": type, "Content-Length": buf.length });
        return res.end(req.method === "HEAD" ? undefined : buf);
      }
      if (url.pathname === "/api/notifications")
        return json(200, { notifikasi: await readNotifs() });
      if (url.pathname === "/api/files/info")
        return json(200, await fileInfo(url.searchParams.get("path") || ""));
      if (url.pathname === "/api/files") return json(200, await listFiles(url.searchParams.get("path") || ""));
      if (url.pathname === "/api/files/read") {
        const { abs, rel } = await safeExisting(url.searchParams.get("path") || "");
        const st = await stat(abs);
        if (!st.isFile()) return json(400, { error: "bukan berkas" });
        if (st.size > FILE_MAX) return json(413, { error: "berkas terlalu besar untuk dibaca sebagai teks" });
        return json(200, { path: rel, content: await readFile(abs, "utf8"), ukuran: st.size });
      }
      return json(404, { error: "tidak ditemukan", path: url.pathname });
    }

    if (req.method === "POST" && url.pathname === "/api/terminal/session") {
      const { container = osSettings.linux.containerAktif } = await readJson(req);
      if (!CONTAINERS.includes(container)) return json(400, { error: "container tidak dikenal" });
      const sess = await ptyStart(container);
      const out = stripAnsi(sess.buf); sess.buf = "";
      return json(200, { ok: true, id: sess.id, container, pty: true, output: out });
    }
    if (req.method === "POST" && url.pathname === "/api/terminal/send") {
      const { id, data = "" } = await readJson(req);
      const sess = ptySessions.get(String(id));
      if (!sess) return json(404, { error: "sesi terminal tidak ada (backend restart?)" });
      const line = String(data).slice(0, EXEC_CMD_MAX);
      await sess.pty.write(line + "\n");
      // Tunggu output tenang (prompt kembali) maks 25 detik.
      let last = sess.buf.length, quiet = 0;
      const deadline = Date.now() + 25000;
      while (Date.now() < deadline && !sess.ended) {
        await new Promise(r => setTimeout(r, 350));
        if (sess.buf.length === last) { if (++quiet >= 3) break; }
        else { quiet = 0; last = sess.buf.length; }
      }
      const out = stripAnsi(sess.buf); sess.buf = "";
      return json(200, { ok: true, id: sess.id, ended: sess.ended, output: cap(out) });
    }
    if (req.method === "POST" && url.pathname === "/api/terminal/close") {
      const { id } = await readJson(req);
      const sess = ptySessions.get(String(id));
      if (sess) { try { await sess.pty.close(); } catch {} ptySessions.delete(sess.id); }
      return json(200, { ok: true });
    }
    if (req.method === "POST" && url.pathname === "/api/downloads")
      return json(200, await buatUnduhan(await readJson(req)));
    if (req.method === "POST" && url.pathname === "/api/downloads/cancel") {
      const { id } = await readJson(req);
      const job = dlJobs.get(String(id || ""));
      if (!job) return json(404, { error: "job tidak ditemukan" });
      if (job.status === "mengunduh") {
        job.dibatalkan = true; job.status = "dibatalkan";
        job.kecepatan = 0; job.generasi++;
        job.req?.destroy(new Error("dibatalkan"));
      }
      return json(200, { ok: true, job: jobJson(job) });
    }
    if (req.method === "POST" && url.pathname === "/api/downloads/resume") {
      const { id } = await readJson(req);
      const job = dlJobs.get(String(id || ""));
      if (!job) return json(404, { error: "job tidak ditemukan" });
      if (job.status !== "mengunduh" && job.status !== "selesai") {
        job.dibatalkan = false; job.status = "mengunduh"; job.error = null;
        job.generasi++;
        try { job.lastBytes = statSync(job.part).size; } catch { job.lastBytes = 0; }
        job.lastAt = Date.now();
        runDownload(job, job.generasi).catch(() => {});
      }
      return json(200, { ok: true, job: jobJson(job) });
    }
    if (req.method === "POST" && url.pathname === "/api/update/download") {
      const body = await readJson(req);
      if (!body?.nama) return json(400, { error: "isi nama aset update" });
      return json(200, await buatUnduhan({ ...body, jenis: "update" }));
    }
    if (req.method === "POST" && url.pathname === "/api/update/install") {
      const { jobId } = await readJson(req);
      if (!jobId) return json(400, { error: "isi jobId" });
      return json(200, await updateInstall(String(jobId)));
    }
    if (req.method === "POST" && url.pathname === "/api/game/optimize") {
      const { on, target, nama } = await readJson(req);
      const t = ["android", "linux", "web"].includes(target) ? target : null;
      const n = String(nama || "").slice(0, 120).replace(/[^\w .@/-]/g, "") || null;
      return json(200, await gameOptimize(!!on, t, n));
    }
    if (req.method === "POST" && url.pathname === "/api/exec") {
      const { container = osSettings.linux.containerAktif, command = "" } = await readJson(req);
      if (!CONTAINERS.includes(container)) return json(400, { error: "container tidak dikenal", container: CONTAINERS });
      const cmd = String(command).trim();
      if (!cmd) return json(400, { error: "perintah kosong" });
      if (cmd.length > EXEC_CMD_MAX) return json(413, { error: "perintah terlalu panjang" });
      return json(200, await execGuest(container, cmd));
    }
    if (req.method === "POST" && (url.pathname === "/api/packages/install" || url.pathname === "/api/packages/remove")) {
      const { name } = await readJson(req);
      const pkg = validPkg(name);
      const pasang = url.pathname.endsWith("install");
      if (!pasang && PKG_CORE.has(pkg))
        return json(400, { error: `${pkg} paket inti sistem, tidak boleh dihapus` });
      const r = await execGuest("alpine",
        pasang ? `apk add ${pkg} 2>&1` : `apk del ${pkg} 2>&1`, 180000);
      const sukses = r.ok && r.exitCode === 0;
      if (sukses) {
        let pkgs = await savedPackages();
        pkgs = pasang ? [...new Set([...pkgs, pkg])] : pkgs.filter(x => x !== pkg);
        await ensureData();
        await writeFile(savedPkgsFile, JSON.stringify({ packages: pkgs }, null, 2), "utf8");
      }
      if (sukses) await addNotif(pasang ? `Paket ${pkg} terpasang` : `Paket ${pkg} dihapus`,
        pasang ? "Terpasang asli di Alpine, dipasang ulang tiap boot." : "Dihapus dari Alpine.", "store");
      return json(sukses ? 200 : 502, { ok: sukses, nama: pkg, aksi: pasang ? "pasang" : "hapus",
        output: cap(r.stdout) + (r.stderr ? "\n" + cap(r.stderr) : ""),
        exitCode: r.exitCode, error: r.error || (sukses ? null : "apk gagal — lihat output"),
        tersimpan: await savedPackages() });
    }
    if (req.method === "POST" && url.pathname === "/api/ram/adaptive") {
      const { mode, targetMiB } = await readJson(req);
      if (mode != null && !["auto", "manual"].includes(mode))
        return json(400, { error: "mode harus \"auto\" atau \"manual\"", langkahMiB: RAM_STEPS });
      if (targetMiB != null && !RAM_STEPS.includes(Number(targetMiB)))
        return json(400, { error: "targetMiB harus salah satu langkah", langkahMiB: RAM_STEPS });
      if (mode == null && targetMiB == null)
        return json(400, { error: "isi {mode:\"auto\"|\"manual\"} atau {targetMiB}", langkahMiB: RAM_STEPS });
      if (targetMiB != null) {
        // Target eksplisit = manual, kecuali mode:"auto" juga diminta.
        ramMode = mode === "auto" ? "auto" : "manual";
        const hasil = await applyRamTarget(Number(targetMiB), "manual", "target manual dari shell");
        return json(200, { ...hasil, status: await ramStatus() });
      }
      ramMode = mode;
      if (mode === "manual") {
        ramLastDecision = { waktu: new Date().toISOString(), sumber: "manual", aksi: "tetap",
          dariMiB: guestRamMiB, keMiB: guestRamMiB, alasan: "mode auto dimatikan" };
        return json(200, { ok: true, berubah: false, mode: ramMode, alokasiMiB: guestRamMiB,
          pemberitahuan: "Mode RAM adaptif otomatis dimatikan; alokasi tetap " + guestRamMiB + " MiB.",
          status: await ramStatus() });
      }
      const keputusan = await evaluateRamAuto();
      return json(200, { ok: true, mode: ramMode, alokasiMiB: guestRamMiB,
        berubah: keputusan.aksi === "naik" || keputusan.aksi === "turun",
        pemberitahuan: keputusan.aksi === "naik" || keputusan.aksi === "turun"
          ? `RAM guest diubah ${keputusan.dariMiB} -> ${keputusan.keMiB} MiB (auto); VM boot ulang pada perintah berikutnya.`
          : `Mode auto aktif, alokasi tetap ${guestRamMiB} MiB: ${keputusan.alasan}`,
        keputusanTerakhir: keputusan, status: await ramStatus() });
    }
    if (req.method === "POST" && url.pathname === "/api/webapps") {
      const { url: urlInput } = await readJson(req);
      const entry = await resolveWebapp(urlInput);
      const webapps = await readWebapps();
      const i = webapps.findIndex(x => x.id === entry.id || x.url === entry.url);
      const sudahAda = i >= 0;
      if (sudahAda) webapps[i] = { ...webapps[i], ...entry, id: webapps[i].id };
      else webapps.push(entry);
      await writeWebapps(webapps);
      const tersimpan = sudahAda ? webapps[i] : entry;
      await addNotif(`Web app ${tersimpan.nama} ${sudahAda ? "diperbarui" : "ditambahkan"}`,
        tersimpan.url, "browser").catch(() => {});
      return json(200, { ok: true, sudahAda, webapp: tersimpan, webapps });
    }
    if (req.method === "POST" && url.pathname === "/api/os/linux") {
      return json(200, await applyLinuxSettings(await readJson(req)));
    }
    if (req.method === "POST" && url.pathname === "/api/os/android") {
      return json(200, await applyAndroidSettings(await readJson(req)));
    }
    if (req.method === "POST" && url.pathname === "/api/vm/restart") {
      const r = await enqueueVmRestart(null, true);
      return json(200, { ok: true, alokasiMiB: guestRamMiB, vmHidupSebelumnya: r.vmHidupSebelumnya,
        catatan: "VM dimatikan lewat antrean serial; perintah berikutnya boot bersih + pasang ulang paket tersimpan" });
    }
    if (req.method === "POST" && url.pathname === "/api/system/zram") {
      const { on } = await readJson(req);
      const r = await execGuest("host", on
        ? "(swapon /dev/zram0 2>/dev/null || (mkswap /dev/zram0 >/dev/null 2>&1; swapon /dev/zram0)); cat /proc/swaps"
        : "swapoff /dev/zram0 2>&1; cat /proc/swaps", 30000);
      return json(200, { ok: r.ok, on: !!on, output: r.stdout, error: r.error || null });
    }
    if (req.method === "POST" && url.pathname === "/api/files/upload") {
      const dir = url.searchParams.get("path") || "";
      const nama = String(url.searchParams.get("name") || "").split(/[\\/]/).pop();
      if (!nama || nama === "." || nama === "..") return json(400, { error: "nama berkas tidak valid" });
      const buf = await readBodyRaw(req);
      const { abs, rel } = safePath((dir ? dir + "/" : "") + nama);
      await mkdir(dirname(abs), { recursive: true });
      await safeExisting(dirname(rel) === "." ? "" : dirname(rel));
      await writeFile(abs, buf);
      return json(200, { ok: true, path: rel, ukuran: buf.length });
    }

    if (req.method === "POST" && url.pathname === "/api/android/tinydroid/install") {
      const r = await installTinydroid();
      return json(r.code, r.body);
    }
    if (req.method === "POST" && url.pathname === "/api/android/tinydroid/start") {
      const r = await startTinydroid(null);
      return json(r.ok ? 200 : 502, r);
    }
    if (req.method === "POST" && url.pathname === "/api/android/tinydroid/stop") {
      if (tdProc && tdProc.exitCode === null) tdProc.kill();
      tdProc = null;
      return json(200, { ok: true, ...(await tinydroidStatus()) });
    }
    if (req.method === "POST" && url.pathname === "/api/android/run") {
      const { nama: namaRaw } = await readJson(req);
      const nama = String(namaRaw || "").split(/[\\/]/).pop();
      if (!/\.apk$/i.test(nama || "")) return json(400, { error: "nama APK tidak valid" });
      const apkPath = join(dataDir, "APK", nama);
      try { await stat(apkPath); }
      catch { return json(404, { error: "berkas APK tidak ada di data/APK: " + nama }); }
      const r = await startTinydroid(apkPath);
      const q = await readQueue();
      const i = q.findIndex(x => x.nama === nama);
      if (i >= 0) {
        q[i].status = r.ok ? "dipasang/dijalankan di Tinydroid"
          : "gagal jalan: " + String(r.error || "lihat log Tinydroid").slice(0, 200);
        q[i].terakhirDicoba = new Date().toISOString();
        await writeQueue(q);
      }
      if (r.ok) await addNotif(`APK ${nama} jalan di Tinydroid`,
        "Layar Android: " + r.urlLayar, "android");
      return json(r.ok ? 200 : 502, { ...r, nama, antrean: q });
    }
    if (req.method === "POST" && url.pathname === "/api/android/apk") {
      const nama = String(url.searchParams.get("name") || "").split(/[\\/]/).pop();
      if (!/\.apk$/i.test(nama || "")) return json(400, { error: "berkas harus .apk" });
      const buf = await readBodyRaw(req, 256 * 1024 * 1024);
      await ensureData();
      const { abs } = safePath("APK/" + nama);
      await writeFile(abs, buf);
      const info = parseApk(buf);
      const meta = apkMetaBuf(buf);
      const packageId = meta.packageId || "";
      const label = labelTerbaik(meta, "", packageId, nama);
      const idApp = packageId || stemBerkas(nama);
      const antrean = await queueAdd({ nama, label, ukuran: buf.length,
        sumber: "sideload", versi: meta.versi,
        ...(packageId ? { packageId } : {}),
        status: "antre — siap dipasang ke Tinydroid", info,
        ditambah: new Date().toISOString() });
      await registerApp({ id: idApp, nama: label, label,
        jenis: "android", packageId: packageId || null, versi: meta.versi,
        ukuran: buf.length, ikon: await simpanIkonApk(idApp, meta),
        status: "antre — siap dipasang ke Tinydroid",
        sumber: "sideload", berkas: "APK/" + nama, url: "",
        labelDicek: true, metaApkUkuran: buf.length,
        ditambah: new Date().toISOString() });
      await addNotif(`APK ${nama} masuk antrean`,
        "Tersimpan persisten; pasang dari jendela Android.", "android");
      return json(200, { ok: true, nama, ukuran: buf.length, info, antrean });
    }
    if (req.method === "POST" && url.pathname === "/api/android/fdroid") {
      const { packageId } = await readJson(req);
      const id = String(packageId || "");
      if (!validPackageId(id)) return json(400, { error: "packageId tidak valid" });
      const job = await jobFdroid("fdroid", id, null);
      return json(200, { ok: true, job,
        nama: job.berkas.split("/").pop(), versi: job.versi,
        ukuran: job.total, antrean: await readQueue() });
    }
    if (req.method === "POST" && url.pathname === "/api/android/microg") {
      const jobs = await jobsMicrog();
      return json(200, { ok: true, jobs, job: jobs[0],
        berkas: jobs.map(j => ({ nama: j.berkas.split("/").pop(),
          packageId: j.packageId, versi: j.versi, ukuran: j.total })),
        catatan: "microG diunduh sebagai job async; berfungsi penuh butuh signature spoofing di Tinydroid, Play Integrity tetap tidak lolos." });
    }
if (req.method === "POST" && url.pathname === "/api/flatpak/queue") {
      const { id } = await readJson(req);
      if (!FLATPAK_ID_RE.test(String(id || "")))
        return json(400, { error: "id Flatpak tidak valid" });
      const info = await flatpakInfo(id);
      let q = await readFlatpakQueue();
      const entry = { ...info, status: "antre — runtime Flatpak belum bisa jalan di unkernel",
        ditambah: new Date().toISOString() };
      const i = q.findIndex(x => x.id === id);
      if (i >= 0) q[i] = { ...q[i], ...entry }; else q.push(entry);
      await writeFlatpakQueue(q);
      await addNotif(`Flatpak ${info.nama} masuk antrean`,
        "Runtime Flatpak belum bisa jalan di unkernel — antrean tersimpan persisten.", "store");
      return json(200, { ok: true, antrean: q });
    }
    if (req.method === "POST" && url.pathname.startsWith("/api/state/")) {
      const name = url.pathname.slice("/api/state/".length);
      if (!STATE_NAMES.has(name)) return json(404, { error: "state tidak dikenal" });
      const body = await readJson(req);
      if (JSON.stringify(body).length > 262144) return json(413, { error: "state terlalu besar" });
      await ensureData();
      await writeFile(join(dataDir, `state-${name}.json`), JSON.stringify(body, null, 2), "utf8");
      return json(200, { ok: true, name });
    }
    if ((req.method === "POST" || req.method === "PUT") && url.pathname === "/api/files/write") {
      const { path: rel = "", content = "" } = await readJson(req);
      if (!String(rel).trim()) return json(400, { error: "path kosong" });
      if (Buffer.byteLength(String(content)) > FILE_MAX)
        return json(413, { error: `berkas melebihi ${FILE_MAX / 1024} KB` });
      const { abs, rel: clean } = safePath(rel);
      await mkdir(dirname(abs), { recursive: true });
      await safeExisting(dirname(clean) === "." ? "" : dirname(clean)); // cek symlink induk
      await writeFile(abs, String(content), "utf8");
      return json(200, { ok: true, path: clean, ukuran: Buffer.byteLength(String(content)) });
    }
    if (req.method === "POST" && url.pathname === "/api/notifications") {
      const { judul, isi, app } = await readJson(req);
      if (!String(judul || "").trim()) return json(400, { error: "judul kosong" });
      return json(200, { ok: true, notifikasi: await addNotif(judul, isi, app) });
    }
    if (req.method === "POST" && url.pathname === "/api/notifications/read") {
      const list = (await readNotifs()).map(n => ({ ...n, dibaca: true }));
      await writeNotifs(list);
      return json(200, { ok: true, notifikasi: list });
    }
    if (req.method === "POST" && url.pathname === "/api/files/rename") {
      const { path: rel = "", name = "" } = await readJson(req);
      const src = await safeExisting(rel);
      if (!src.rel) return json(400, { error: "folder data tidak boleh diganti nama" });
      const nama = validName(name);
      const destRel = (dirname(src.rel) === "." ? "" : dirname(src.rel) + "/") + nama;
      const dest = safePath(destRel);
      try { await stat(dest.abs);
        return json(409, { error: "nama sudah dipakai: " + nama }); } catch {}
      await rename(src.abs, dest.abs);
      return json(200, { ok: true, path: dest.rel });
    }
    if (req.method === "POST" &&
        (url.pathname === "/api/files/copy" || url.pathname === "/api/files/move")) {
      const { from = "", toDir = "" } = await readJson(req);
      const src = await safeExisting(from);
      if (!src.rel) return json(400, { error: "folder data tidak boleh disalin/dipindah" });
      const dstDir = await safeExisting(toDir || "");
      const dstStat = await stat(dstDir.abs);
      if (!dstStat.isDirectory()) return json(400, { error: "tujuan bukan folder" });
      if (dstDir.rel === src.rel || dstDir.rel.startsWith(src.rel + "/"))
        return json(400, { error: "tidak bisa memindah folder ke dalam dirinya sendiri" });
      const nama = await uniqueDest(dstDir.abs, src.rel.split("/").pop());
      const destRel = dstDir.rel ? dstDir.rel + "/" + nama : nama;
      const dest = safePath(destRel);
      if (url.pathname.endsWith("copy"))
        await cp(src.abs, dest.abs, { recursive: true });
      else
        await rename(src.abs, dest.abs);
      return json(200, { ok: true, path: dest.rel });
    }
    if (req.method === "POST" && url.pathname === "/api/files/mkdir") {
      const { path: rel = "" } = await readJson(req);
      const { abs, rel: clean } = safePath(rel);
      if (!clean) return json(400, { error: "path kosong" });
      await mkdir(abs, { recursive: true });
      return json(200, { ok: true, path: clean });
    }
    if (req.method === "DELETE" && url.pathname === "/api/apps/installed") {
      const id = String(url.searchParams.get("id") || "");
      if (!id) return json(400, { error: "isi ?id=<id aplikasi>" });
      return json(200, await hapusInstalled(id));
    }
    if (req.method === "DELETE" && url.pathname === "/api/webapps") {
      const id = String(url.searchParams.get("id") || "");
      if (!id) return json(400, { error: "isi ?id=<id webapp>" });
      const sebelum = await readWebapps();
      const webapps = sebelum.filter(x => x.id !== id);
      if (webapps.length === sebelum.length)
        return json(404, { ok: false, error: "webapp tidak ditemukan: " + id, webapps });
      await writeWebapps(webapps);
      return json(200, { ok: true, dihapus: id, webapps });
    }
if (req.method === "DELETE" && url.pathname === "/api/flatpak/queue") {
      const id = String(url.searchParams.get("id") || "");
      const q = (await readFlatpakQueue()).filter(x => x.id !== id);
      await writeFlatpakQueue(q);
      return json(200, { ok: true, antrean: q });
    }
    if (req.method === "DELETE" && url.pathname === "/api/android/queue") {
      const nama = String(url.searchParams.get("name") || "").split(/[\\/]/).pop();
      let q = await readQueue();
      q = q.filter(x => x.nama !== nama);
      await writeQueue(q);
      if (url.searchParams.get("hapusFile") === "1" && nama)
        await rm(join(dataDir, "APK", nama), { force: true });
      return json(200, { ok: true, antrean: q });
    }
    if (req.method === "DELETE" && url.pathname === "/api/notifications") {
      const id = String(url.searchParams.get("id") || "");
      const list = id ? (await readNotifs()).filter(n => n.id !== id) : [];
      await writeNotifs(list);
      return json(200, { ok: true, notifikasi: list });
    }
    if (req.method === "DELETE" && url.pathname === "/api/files") {
      const { abs, rel } = await safeExisting(url.searchParams.get("path") || "");
      if (!rel) return json(400, { error: "folder data tidak boleh dihapus" });
      await rm(abs, { recursive: true });
      return json(200, { ok: true, path: rel });
    }
    return json(405, { error: "metode tidak didukung" });
  } catch (err) {
    const code = err.code === "ENOENT" ? 404 : (Number(err.code) || 500);
    return json(code, { error: String(err && err.message || err) });
  }
});

await ensureData();
// Evaluasi RAM adaptif berkala; hanya bekerja bila mode "auto" diaktifkan
// user. Naik hanya bila guest >85% dan host bebas >2x tambahan; turun bila
// host bebas <15% (kecuali guest juga >85%: konflik, dipertahankan).
// Cooldown antar perubahan otomatis: RAM_COOLDOWN_MS (awal 5 menit).
setInterval(() => {
  if (ramMode === "auto") evaluateRamAuto().catch(() => {});
}, RAM_INTERVAL_MS).unref();
// Host menyetel PORT eksplisit + mengelola fallback; manual tanpa PORT:
// coba 8787..8796 supaya backend tetap on walau 8787 diduduki aplikasi
// lain. Port terpilih ditulis ke data/backend-port.json (identitas).
let portAktif = port;
const kandidatPort = process.env.PORT ? [port]
  : Array.from({ length: 10 }, (_, i) => 8787 + i);
let indeksPort = 0;
server.on("error", err => {
  if (err.code === "EADDRINUSE" && indeksPort + 1 < kandidatPort.length) {
    indeksPort++;
    console.error(`port ${portAktif} dipakai aplikasi lain, coba ${kandidatPort[indeksPort]}`);
    portAktif = kandidatPort[indeksPort];
    server.listen(portAktif, host);
  } else {
    console.error("AsterOS backend gagal listen:", err.message);
    process.exit(1);
  }
});
server.listen(portAktif, host, async () => {
  console.log(`AsterOS backend: http://${host}:${portAktif}/  (COOP/COEP, terminal asli, data persisten)`);
  try {
    await ensureData();
    // Sidecar (anak backend Rust, PORT internal 18787+) tidak boleh
    // menimpa backend-port.json milik backend utama.
    if (process.env.ASTER_SIDECAR === "1") return;
    await writeFile(join(dataDir, "backend-port.json"), JSON.stringify({
      app: "asteros-backend", versi: versiSaatIni(),
      platform: platformHost(), port: portAktif, pid: process.pid,
      mulaiPada: new Date().toISOString(),
    }, null, 2), "utf8");
  } catch {}
});
