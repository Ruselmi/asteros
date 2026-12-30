# ArtCraft Office di AsterOS (pengganti LibreOffice)

WordCraft (Word), GridCraft (Excel), DeckCraft (PowerPoint) — Rust,
MIT/Apache-2.0, status **alpha** (in development). Sumber resmi:
getartcraft.com + github.com/storytold.

## Jalur yang dipakai: WebAssembly lokal
Build web resmi diunduh dari GitHub Releases storytold dan checksum
SHA-256 diverifikasi terhadap SHA256SUMS.txt release:

- wordcraft-web-0.22.0.zip (44 MB) — sha256 cocok
- gridcraft-web-0.20.0.zip (14 MB) — sha256 cocok, terverifikasi jalan
  headless (butuh WebGPU/WebGL2; di VM swiftshader)
- deckcraft-web-0.21.0.zip (26 MB) — sha256 cocok

Backend menyajikan di `/artcraft/<app>/`, terdaftar sebagai web app di
launcher (data/webapps.json). Paket installer: `artcraft-office`.

## Kenapa bukan di guest Alpine / Flatpak guest
- Guest Alpine kita musl aarch64 tanpa display GUI; build native
  ArtCraft butuh glibc >= 2.35 + display.
- Flatpak di guest terbukti mentok bubblewrap/user namespace unkernel.

## Alternatif host Linux glibc (bukan guest)
Untuk host Linux desktop glibc + display, dari release resmi yang sama:
- AppImage aarch64/x86_64 (WordCraft ±160 MB, GridCraft ±58-60 MB,
  DeckCraft ±123-128 MB)
- Flatpak bundle aarch64/x86_64 (lebih kecil, butuh runtime Flatpak host)
Label jujur: alpha, belum setara Microsoft Office/LibreOffice penuh.
