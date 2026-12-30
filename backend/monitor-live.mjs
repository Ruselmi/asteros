// Monitor live AsterOS — semua angka diukur dari sumber asli host:
// CPU delta /proc/stat, RAM /proc/meminfo, jaringan delta /proc/net/dev,
// disk statfs, baterai/suhu sysfs, proses /proc. Sumber yang tidak ada
// dilaporkan null + tersedia:false, tidak pernah dikarang.
import { readFile, readdir, statfs } from "node:fs/promises";
import { execFile } from "node:child_process";
import os from "node:os";
import { join } from "node:path";

const r1 = x => x == null || !Number.isFinite(x) ? null : Math.round(x * 10) / 10;
const MiB = b => b == null ? null : Math.round(b / 1048576);
const sleep = ms => new Promise(r => setTimeout(r, ms));

async function readText(p) { try { return await readFile(p, "utf8"); } catch { return null; } }

export function parseProcStat(text) {
  if (!text) return null;
  const lines = text.split("\n").filter(l => /^cpu\d*\s/.test(l));
  const parse = l => {
    const v = l.trim().split(/\s+/).slice(1).map(Number);
    const idle = (v[3] || 0) + (v[4] || 0);
    const total = v.reduce((a, b) => a + b, 0);
    return { total, idle };
  };
  const agg = lines.find(l => /^cpu\s/.test(l));
  if (!agg) return null;
  return { ...parse(agg), perInti: lines.filter(l => /^cpu\d/.test(l)).map(parse) };
}
export function cpuPersen(prev, cur) {
  if (!prev || !cur) return null;
  const dt = cur.total - prev.total, di = cur.idle - prev.idle;
  if (dt <= 0) return null;
  return r1(Math.max(0, Math.min(100, 100 * (1 - di / dt))));
}
export function parseMeminfo(text) {
  if (!text) return null;
  const m = {};
  for (const line of text.split("\n")) {
    const x = line.match(/^(\w+):\s+(\d+)\s*kB/);
    if (x) m[x[1]] = Number(x[2]) * 1024;
  }
  if (!m.MemTotal) return null;
  const tersedia = m.MemAvailable ?? m.MemFree ?? null;
  const terpakai = tersedia == null ? null : m.MemTotal - tersedia;
  return {
    totalMiB: MiB(m.MemTotal), tersediaMiB: MiB(tersedia), bebasMiB: MiB(m.MemFree),
    terpakaiMiB: MiB(terpakai),
    persenTerpakai: terpakai == null ? null : r1(100 * terpakai / m.MemTotal),
    buffersMiB: MiB(m.Buffers), cachedMiB: MiB(m.Cached),
    swapTotalMiB: MiB(m.SwapTotal), swapBebasMiB: MiB(m.SwapFree),
    swapTerpakaiMiB: m.SwapTotal == null || m.SwapFree == null ? null : MiB(m.SwapTotal - m.SwapFree),
  };
}
export function parseNetDev(text) {
  if (!text) return null;
  const out = [];
  for (const line of text.split("\n").slice(2)) {
    const m = line.match(/^\s*([^:]+):\s*(.*)$/);
    if (!m) continue;
    const v = m[2].trim().split(/\s+/).map(Number);
    out.push({ nama: m[1].trim(), rxByte: v[0] || 0, txByte: v[8] || 0 });
  }
  return out;
}
function netRates(prev, cur, dtDetik) {
  if (!cur) return { tersedia: false, antarmuka: [], totalRxPerDetik: null,
    totalTxPerDetik: null, catatan: "/proc/net/dev tidak tersedia di platform ini" };
  const prevMap = new Map((prev || []).map(x => [x.nama, x]));
  let trx = 0, ttx = 0, adaRate = false;
  const antarmuka = cur.map(x => {
    const p = prevMap.get(x.nama);
    const rx = p && dtDetik > 0 ? Math.max(0, (x.rxByte - p.rxByte) / dtDetik) : null;
    const tx = p && dtDetik > 0 ? Math.max(0, (x.txByte - p.txByte) / dtDetik) : null;
    if (x.nama !== "lo" && rx != null) { trx += rx; ttx += tx; adaRate = true; }
    return { ...x, rxPerDetik: rx == null ? null : Math.round(rx),
      txPerDetik: tx == null ? null : Math.round(tx) };
  });
  return { tersedia: true, antarmuka,
    totalRxPerDetik: adaRate ? Math.round(trx) : null,
    totalTxPerDetik: adaRate ? Math.round(ttx) : null,
    catatan: "delta byte /proc/net/dev per detik, total tanpa loopback" };
}

async function sampleHost() {
  const [stat, mem, net, up, diskstats] = await Promise.all([
    readText("/proc/stat"), readText("/proc/meminfo"),
    readText("/proc/net/dev"), readText("/proc/uptime"),
    readText("/proc/diskstats")]);
  let cpu = parseProcStat(stat);
  if (!cpu) { // Windows/macOS: os.cpus() times kumulatif, tetap delta asli
    const cpus = os.cpus();
    if (cpus.length) {
      const per = cpus.map(c => {
        const t = c.times;
        return { total: t.user + t.nice + t.sys + t.idle + t.irq, idle: t.idle };
      });
      cpu = { total: per.reduce((a, x) => a + x.total, 0),
        idle: per.reduce((a, x) => a + x.idle, 0), perInti: per };
    }
  }
  let ram = parseMeminfo(mem);
  if (!ram) {
    const total = os.totalmem(), bebas = os.freemem();
    ram = { totalMiB: MiB(total), tersediaMiB: MiB(bebas), bebasMiB: MiB(bebas),
      terpakaiMiB: MiB(total - bebas), persenTerpakai: r1(100 * (total - bebas) / total),
      buffersMiB: null, cachedMiB: null, swapTotalMiB: null, swapBebasMiB: null,
      swapTerpakaiMiB: null };
  }
  const procs = await sampleProcs();
  return { t: Date.now(), cpu, ram, net: parseNetDev(net),
    diskstats: parseDiskstats(diskstats),
    uptimeDetik: up ? Math.round(parseFloat(up)) : Math.round(os.uptime()),
    procs };
}
async function sampleProcs() {
  let names;
  try { names = (await readdir("/proc")).filter(n => /^\d+$/.test(n)); }
  catch { return null; }
  const out = [];
  await Promise.all(names.map(async n => {
    const [stat, status, cmd] = await Promise.all([
      readText(`/proc/${n}/stat`), readText(`/proc/${n}/status`),
      readText(`/proc/${n}/cmdline`)]);
    if (!stat) return;
    const close = stat.lastIndexOf(")");
    const nama = stat.slice(stat.indexOf("(") + 1, close);
    const f = stat.slice(close + 2).split(/\s+/);
    const ticks = (Number(f[11]) || 0) + (Number(f[12]) || 0); // utime+stime
    const rss = status && status.match(/VmRSS:\s+(\d+)\s*kB/);
    out.push({ pid: Number(n), nama, state: f[0] || "?", ticks,
      cmdline: (cmd || "").replace(/\0/g, " ").trim().slice(0, 220),
      rssMiB: rss ? Math.round(Number(rss[1]) / 102.4) / 10 : null });
  }));
  return out;
}
async function diskInfo(dataDir) {
  try {
    const s = await statfs(dataDir);
    const total = s.blocks * s.bsize, bebas = s.bfree * s.bsize,
      tersedia = s.bavail * s.bsize, terpakai = total - bebas;
    return { tersedia: true, path: "data/", totalByte: total, bebasByte: bebas,
      tersediaByte: tersedia, terpakaiByte: terpakai,
      persenTerpakai: total ? r1(100 * terpakai / total) : null };
  } catch (e) {
    return { tersedia: false, path: "data/", totalByte: null, bebasByte: null,
      tersediaByte: null, terpakaiByte: null, persenTerpakai: null,
      catatan: "statfs gagal: " + e.message };
  }
}
async function bateraiHost() {
  try {
    const dirs = await readdir("/sys/class/power_supply");
    for (const d of dirs) {
      const base = `/sys/class/power_supply/${d}`;
      const [type, cap, status] = await Promise.all([
        readText(join(base, "type")), readText(join(base, "capacity")),
        readText(join(base, "status"))]);
      if ((type || "").trim() === "Battery" && cap != null)
        return { tersedia: true, nama: d, persen: Number(cap),
          status: (status || "").trim() || null,
          mengisi: /charging/i.test(status || "") && !/discharging/i.test(status || ""),
          sumber: "sysfs /sys/class/power_supply" };
    }
  } catch {}
  return { tersedia: false, nama: null, persen: null, status: null, mengisi: null,
    sumber: null, catatan: "tidak ada baterai di sysfs host (VM/desktop); shell memakai Battery API browser bila ada" };
}
async function suhuHost() {
  const sensor = [];
  try {
    for (const d of await readdir("/sys/class/thermal")) {
      if (!/^thermal_zone\d+$/.test(d)) continue;
      const [type, temp] = await Promise.all([
        readText(`/sys/class/thermal/${d}/type`),
        readText(`/sys/class/thermal/${d}/temp`)]);
      const v = Number(temp);
      if (Number.isFinite(v) && v !== 0)
        sensor.push({ nama: (type || d).trim(), celsius: r1(v / 1000) });
    }
  } catch {}
  if (!sensor.length) try {
    for (const d of await readdir("/sys/class/hwmon")) {
      for (const f of await readdir(`/sys/class/hwmon/${d}`)) {
        if (!/^temp\d+_input$/.test(f)) continue;
        const [label, temp] = await Promise.all([
          readText(`/sys/class/hwmon/${d}/${f.replace("_input", "_label")}`),
          readText(`/sys/class/hwmon/${d}/${f}`)]);
        const v = Number(temp);
        if (Number.isFinite(v) && v !== 0)
          sensor.push({ nama: (label || `${d}/${f}`).trim(), celsius: r1(v / 1000) });
      }
    }
  } catch {}
  return { tersedia: sensor.length > 0, sensor,
    maksCelsius: sensor.length ? Math.max(...sensor.map(x => x.celsius)) : null,
    catatan: sensor.length ? "sysfs thermal/hwmon" : "sensor suhu tidak tersedia di host ini (VM) — tidak dikarang" };
}


export function parseDiskstats(text) {
  if (!text) return null;
  const out = [];
  for (const line of text.split("\n")) {
    const f = line.trim().split(/\s+/);
    if (f.length < 14) continue;
    const nama = f[2];
    if (/^(loop|ram|zram)/.test(nama)) continue;
    out.push({ nama, sektorBaca: Number(f[5]) || 0, sektorTulis: Number(f[9]) || 0,
      baca: Number(f[3]) || 0, tulis: Number(f[7]) || 0 });
  }
  return out;
}
function diskRates(prev, cur, dt) {
  if (!cur) return { tersedia: false, perangkat: [], totalBacaPerDetik: null,
    totalTulisPerDetik: null, catatan: "/proc/diskstats tidak tersedia di platform ini" };
  const pm = new Map((prev || []).map(x => [x.nama, x]));
  let tr = 0, tw = 0, ada = false;
  const perangkat = cur.map(x => {
    const q = pm.get(x.nama);
    const rb = q && dt > 0 ? Math.max(0, (x.sektorBaca - q.sektorBaca) * 512 / dt) : null;
    const rw = q && dt > 0 ? Math.max(0, (x.sektorTulis - q.sektorTulis) * 512 / dt) : null;
    // total hanya disk utuh (bukan partisi vda1/sda1/nvme0n1p1) agar tidak dobel
    if (rb != null && !/(p?\d+)$/.test(x.nama.replace(/nvme\d+n\d+$/, "nvme"))) { tr += rb; tw += rw; ada = true; }
    return { nama: x.nama, bacaPerDetik: rb == null ? null : Math.round(rb),
      tulisPerDetik: rw == null ? null : Math.round(rw),
      totalBacaByte: x.sektorBaca * 512, totalTulisByte: x.sektorTulis * 512 };
  });
  return { tersedia: true, perangkat,
    totalBacaPerDetik: ada ? Math.round(tr) : null,
    totalTulisPerDetik: ada ? Math.round(tw) : null,
    catatan: "delta sektor /proc/diskstats x512 byte/detik; total disk utuh saja" };
}
let gpuCache = { t: 0, v: null };
async function gpuHost() {
  if (gpuCache.v && Date.now() - gpuCache.t < 2000) return gpuCache.v;
  let v = null;
  // NVIDIA asli (laptop Rayhan RTX 3050): nvidia-smi ada di Linux & Windows.
  v = await new Promise(resolve => {
    execFile("nvidia-smi",
      ["--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
       "--format=csv,noheader,nounits"],
      { timeout: 3000 }, (e, stdout) => {
        if (e || !stdout.trim()) return resolve(null);
        const daftar = stdout.trim().split("\n").map(line => {
          const [nama, util, used, total, suhu, daya] = line.split(",").map(x => x.trim());
          return { nama, utilPersen: Number(util), vramTerpakaiMiB: Number(used),
            vramTotalMiB: Number(total),
            vramPersen: Number(total) ? r1(100 * Number(used) / Number(total)) : null,
            suhuCelsius: Number(suhu), dayaWatt: Number(daya) || null };
        }).filter(g => g.nama);
        resolve(daftar.length ? { tersedia: true, daftar, sumber: "nvidia-smi" } : null);
      });
  });
  if (!v) { // DRM sysfs (AMD/Intel Linux): VRAM hanya bila driver mengekspos
    try {
      const daftar = [];
      for (const d of await readdir("/sys/class/drm")) {
        if (!/^card\d+$/.test(d)) continue;
        const dev = `/sys/class/drm/${d}/device`;
        const [vendor, vramTotal, vramUsed, busy] = await Promise.all([
          readText(join(dev, "vendor")), readText(join(dev, "mem_info_vram_total")),
          readText(join(dev, "mem_info_vram_used")), readText(join(dev, "gpu_busy_percent"))]);
        if (!vendor) continue;
        const vt = Number(vramTotal), vu = Number(vramUsed);
        daftar.push({ nama: `${d} vendor ${(vendor || "").trim()}`,
          utilPersen: busy == null ? null : Number(busy),
          vramTerpakaiMiB: Number.isFinite(vu) && vramUsed ? MiB(vu) : null,
          vramTotalMiB: Number.isFinite(vt) && vramTotal ? MiB(vt) : null,
          vramPersen: vt && vramUsed ? r1(100 * vu / vt) : null,
          suhuCelsius: null, dayaWatt: null });
      }
      if (daftar.length) v = { tersedia: true, daftar, sumber: "sysfs /sys/class/drm" };
    } catch {}
  }
  if (!v) v = { tersedia: false, daftar: [], sumber: null,
    catatan: "GPU/VRAM tidak tersedia dari host ini (VM tanpa GPU; di laptop NVIDIA terbaca lewat nvidia-smi) — tidak dikarang" };
  gpuCache = { t: Date.now(), v };
  return v;
}
export function classifyRuntime(proses) {
  const peran = p => {
    const c = (p.cmdline || "").toLowerCase(), n = (p.nama || "").toLowerCase();
    if (n.includes("asteros-backend")) return "Backend Rust AsterOS";
    if (!n.includes("bash") && !n.includes("sh") && (c.includes("backend/server.mjs") || c.includes("backend\\server.mjs"))) return "Sidecar Node (unkernel+Tinydroid)";
    if (n.includes("tinydroid")) return "Tinydroid (Android API 30)";
    if (n.includes("servoshell") || n === "servo") return "Servo (render browser)";
    if (n.includes("chrome") || n.includes("chromium") || n.includes("headless")) return "Chromium headless (render browser)";
    if (n.includes("host-tauri") || n.includes("asteros-host")) return "Host Tauri (WebView native)";
    return null;
  };
  return (proses || []).map(p => ({ ...p, peran: peran(p) })).filter(p => p.peran);
}

let prevSample = null, storageCache = { t: 0, v: null };
export async function hostLive({ dataDir, dirSize, backend }) {
  let cur = await sampleHost();
  let prev = prevSample;
  if (!prev || cur.t - prev.t > 30000 || cur.t - prev.t < 100) {
    prev = cur; await sleep(300); cur = await sampleHost();
  }
  prevSample = cur;
  const dt = (cur.t - prev.t) / 1000;
  const clkTck = 100; // USER_HZ Linux x86_64/aarch64; %CPU = 100 per inti penuh
  const prevProc = new Map((prev.procs || []).map(p => [p.pid, p]));
  const proses = (cur.procs || []).map(p => {
    const q = prevProc.get(p.pid);
    return { pid: p.pid, nama: p.nama, state: p.state, rssMiB: p.rssMiB,
      cmdline: p.cmdline || "",
      cpuPersen: q && dt > 0 ? r1(100 * Math.max(0, p.ticks - q.ticks) / clkTck / dt) : null };
  }).sort((a, b) => (b.cpuPersen || 0) - (a.cpuPersen || 0) || (b.rssMiB || 0) - (a.rssMiB || 0));
  if (!storageCache.v || Date.now() - storageCache.t > 10000) {
    const folder = [];
    let totalFolder = 0;
    for (const nama of ["Dokumen", "Unduhan", "Musik", "Gambar", "APK", "Video"]) {
      const ukuran = await dirSize(join(dataDir, nama));
      folder.push({ nama, ukuran }); totalFolder += ukuran;
    }
    const cacheApkByte = await dirSize(join(dataDir, ".apk-cache"));
    const dataByte = await dirSize(dataDir);
    storageCache = { t: Date.now(), v: { folder, totalFolderByte: totalFolder,
      cacheApkByte, dataByte } };
  }
  const [disk, baterai, suhu, gpu] = await Promise.all([
    diskInfo(dataDir), bateraiHost(), suhuHost(), gpuHost()]);
  const load = os.loadavg();
  return {
    waktu: new Date().toISOString(), intervalDetik: r1(dt),
    host: {
      platform: os.platform(), arch: os.arch(),
      cpuInti: cur.cpu ? cur.cpu.perInti.length : os.cpus().length,
      cpuPersen: cpuPersen(prev.cpu, cur.cpu),
      cpuPerInti: cur.cpu ? cur.cpu.perInti.map((c, i) =>
        cpuPersen(prev.cpu && prev.cpu.perInti[i], c)) : [],
      loadavg: load.some(x => x > 0) ? load.map(x => Math.round(x * 100) / 100) : null,
      ram: cur.ram, disk, diskIo: diskRates(prev.diskstats, cur.diskstats, dt),
      jaringan: netRates(prev.net, cur.net, dt),
      baterai, suhu, gpu, uptimeDetik: cur.uptimeDetik,
      jumlahProses: cur.procs ? cur.procs.length : null,
      proses: proses.slice(0, 20),
      runtime: classifyRuntime(proses),
      prosesCatatan: cur.procs ? "top CPU dari delta utime+stime /proc/<pid>/stat (100% = 1 inti)"
        : "/proc tidak tersedia di platform ini",
    },
    backend,
    penyimpanan: storageCache.v,
  };
}
export async function storageInfo(dataDir, dirSize) {
  const live = await hostLive({ dataDir, dirSize, backend: null });
  return { folder: live.penyimpanan.folder.map(f => ({ ...f })),
    total: live.penyimpanan.totalFolderByte,
    totalDataByte: live.penyimpanan.dataByte,
    cacheApkByte: live.penyimpanan.cacheApkByte,
    disk: live.host.disk, lokasi: "data/" };
}

/* ---- guest unkernel: parse script /api/monitor jadi angka terstruktur ---- */
export function parseGuestMonitor(sections) {
  const stat1 = parseProcStat(sections.stat || "");
  const stat2 = parseProcStat(sections.stat2 || "");
  const net1 = parseNetDev(sections.netdev || "");
  const net2 = parseNetDev(sections.netdev2 || "");
  const up1 = parseFloat(sections.uptime1), up2 = parseFloat(sections.uptime2);
  const dt = (Number.isFinite(up1) && Number.isFinite(up2) && up2 > up1)
    ? up2 - up1 : (Number(sections.interval) || 1);
  const df = (sections.dfk || "").split("\n").filter(Boolean).map(line => {
    const p = line.trim().split(/\s+/);
    return p.length >= 6 ? { filesystem: p[0], ukuranKiB: Number(p[1]),
      terpakaiKiB: Number(p[2]), tersediaKiB: Number(p[3]),
      persenTerpakai: Number(String(p[4]).replace("%", "")), mount: p[5] } : null;
  }).filter(Boolean);
  const psLines = (sections.ps || "").split("\n").filter(Boolean);
  const rssMap = new Map((sections.procrss || "").split("\n").filter(Boolean)
    .map(l => { const [pid, kb] = l.split("|"); return [Number(pid), Number(kb)]; }));
  const parseProcs = text => (text || "").split("\n").filter(Boolean).map(line => {
    const [pid, ticks, state, ...rest] = line.split("|");
    const kb = rssMap.get(Number(pid));
    return { pid: Number(pid), ticks: Number(ticks) || 0,
      rssMiB: kb ? Math.round(kb / 102.4) / 10 : null,
      state: state || "?", nama: (rest.join("|") || "?").replace(/^\(|\)$/g, "") };
  }).filter(p => Number.isFinite(p.pid));
  const gp1 = parseProcs(sections.procs), gp2 = parseProcs(sections.procs2);
  const gpPrev = new Map(gp1.map(p => [p.pid, p]));
  const guestProses = gp2.map(p => { const q = gpPrev.get(p.pid);
    return { pid: p.pid, nama: p.nama, state: p.state, rssMiB: p.rssMiB,
      cpuPersen: q && dt > 0 ? r1(100 * Math.max(0, p.ticks - q.ticks) / 100 / dt) : null };
  }).sort((a, b) => (b.cpuPersen || 0) - (a.cpuPersen || 0) || (b.rssMiB || 0) - (a.rssMiB || 0));
  return {
    boot: true,
    cpuPersen: cpuPersen(stat1, stat2),
    cpuPerInti: stat2 ? stat2.perInti.map((c, i) =>
      cpuPersen(stat1 && stat1.perInti[i], c)) : [],
    cpuInti: stat2 ? stat2.perInti.length : null,
    ram: parseMeminfo(sections.meminfo || ""),
    jaringan: netRates(net1, net2, dt),
    disk: df,
    uptimeDetik: sections.uptimesec ? Math.round(parseFloat(sections.uptimesec)) : null,
    loadavg: (sections.load || "").trim().split(/\s+/).slice(0, 3)
      .map(Number).filter(Number.isFinite),
    jumlahProses: gp2.length || Math.max(0, psLines.length - 1),
    proses: guestProses.slice(0, 20),
    diskIo: diskRates(parseDiskstats(sections.diskstats || ""),
      parseDiskstats(sections.diskstats2 || ""), dt),
    gpu: { tersedia: false, daftar: [],
      catatan: "guest unkernel tidak punya GPU/VRAM — tidak dikarang" },
    baterai: { tersedia: false, persen: null,
      catatan: "guest unkernel tidak punya baterai" },
    suhu: { tersedia: false, sensor: [], maksCelsius: null,
      catatan: "guest unkernel tidak mengekspos sensor suhu" },
    intervalDetik: dt,
  };
}
