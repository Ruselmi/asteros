# Audit metrik AsterOS — asli vs tidak tersedia

Prinsip: setiap angka UI diukur dari sumber asli; sumber tidak ada =
`null`/`tersedia:false` dan UI menulis "tidak tersedia", tidak dikarang.

## Endpoint

- `GET /api/monitor/live` — host live. Rust: native, tanpa sidecar.
  Node: `backend/monitor-live.mjs`. Skema identik (paritas kunci teruji).
  Sampel pertama mengambil dua bacaan berjarak 300 ms agar CPU/jaringan/
  proses langsung berupa delta asli, bukan nol karangan.
- `GET /api/monitor` — Rust native (host saja, tidak mem-boot VM).
  `GET /api/monitor?guest=1` — guest unkernel via sidecar Node:
  script membaca `/proc/stat` + `/proc/net/dev` dua kali berjarak 1 dtk,
  `/proc/meminfo`, `/proc/uptime`, `/proc/loadavg`, `df -k`, `ps`;
  hasil terstruktur di field `guest`, mentah tetap di `sections`.
- `GET /api/storage` — folder data/ + cache apk + total data/ + disk statfs.
- `GET /api/game/perf` — CPU% host, RAM%, throughput jaringan dari sampler live.

## Tabel metrik

| Metrik | Sumber asli | Tidak tersedia bila |
|---|---|---|
| CPU% host + per inti | delta `/proc/stat` (Node fallback `os.cpus()` times di Windows/macOS) | — |
| CPU% guest + per inti | delta `/proc/stat` guest 1 dtk | VM belum boot |
| RAM host (total/terpakai/tersedia/cache/swap) | `/proc/meminfo` (Node fallback `os.totalmem/freemem`, swap null) | Rust di Windows: null + catatan |
| RAM guest + zram/swap | `/proc/meminfo` + `/proc/swaps` guest | VM belum boot |
| Disk data/ | `statfs`/`statvfs` filesystem data/ | platform tanpa statvfs |
| Disk guest | `df -k / /opt/alpine` guest | VM belum boot |
| Jaringan ↓/↑ host | delta byte `/proc/net/dev` per detik, total tanpa `lo` | Windows (tidak ada /proc) |
| Jaringan ↓/↑ guest | delta byte `/proc/net/dev` guest 1 dtk | VM belum boot |
| Baterai | Battery API browser, fallback sysfs `/sys/class/power_supply` | VM/desktop tanpa baterai & browser tanpa API |
| Suhu | sysfs thermal/hwmon | VM ini: tidak tersedia (terbukti kosong) |
| FPS/frame time/refresh | rAF asli di shell | — |
| Uptime host/backend/guest | `/proc/uptime`, umur proses, `/proc/uptime` guest | — |
| Proses host top | delta utime+stime `/proc/<pid>/stat` + VmRSS | platform tanpa /proc |
| Proses guest | `ps` guest + hitungan baris | VM belum boot |
| Penyimpanan/cache apk | `dirSize` data/ + `data/.apk-cache` (cache 10 dtk) | — |
| Ukuran container | `dirSize` overlay (cache maks 60 dtk) | — |
| Ukuran paket Alpine | kolom `I:` `/lib/apk/db/installed` guest | VM belum boot |
| Status VM/Tinydroid | proses anak nyata + pid | — |
| Load average | `/proc/loadavg` / `os.loadavg()` | Windows: null |
| Estimasi jaringan browser | `navigator.connection.downlink` — dilabeli "estimasi browser", diganti throughput asli backend di Game Mode | — |

## Angka palsu/hardcoded yang ditemukan & diperbaiki

1. `bootMs: 395` + `ramGuestMB: 5` di `/api/status` (Node+Rust) → `null`;
   boot hanya dilaporkan dari boot VM nyata di sesi itu.
2. `zram: {aktif:true}` → `aktif:null/false` + `targetMB`; aktif/ukuran
   asli hanya dari `/api/ram/adaptive` setelah VM boot.
3. Widget desktop "boot 400 ms · RAM guest 7 MB · zram 128M" → status asli.
4. Tray/quick-settings/pengaturan "zram 128M aktif" (state awal karangan)
   → `syncZramUI()` dari `/api/ram/adaptive`.
5. Monitor lama hanya guest mentah tanpa CPU%/host/jaringan/disk host/
   baterai/suhu/proses host → panel live host + guest terstruktur.
6. Game Mode hanya loadavg + downlink estimasi tanpa label → CPU% host,
   RAM%, throughput asli; downlink dilabeli estimasi.
7. Storage hanya 6 folder tanpa disk/cache → disk statfs + cache apk +
   total data/.
8. Ukuran container di-cache selamanya → TTL 60 detik.
9. `fmtSize` berhenti di MB (disk tampil 153582 MB) → GB/TB.

Identitas build (versi kernel/Alpine/Tinydroid API) adalah fakta build,
bukan metrik live, dan tetap ditampilkan sebagai identitas.
