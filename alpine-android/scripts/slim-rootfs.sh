#!/bin/sh
# Rampingkan salinan rootfs alpine-android (bukan rootfs aktif berisi data).
# Pemakaian: slim-rootfs.sh <dir-rootfs-salinan>
# Dasar angka: evidence/perampingan-analisis.txt (2026-12-31).
# Hub GUI SENGAJA dipertahankan: jalur install komponen WebView/microG/ARM.
set -eu
R="$1"
[ -d "$R/usr/lib/droiduin" ] || { echo "bukan rootfs alpine-android: $R" >&2; exit 1; }

# 1) Strip binary Droiduin (libjvm TIDAK: introspeksi VM/AOT).
for b in droiduin droiduin-system droiduin-speech droiduin-webview; do
  strip --strip-unneeded "$R/usr/lib/droiduin/bin/$b" 2>/dev/null || true
done

# 2) Font CJK + kuno/eksotik (Latin/Indonesia/Arab/emoji tetap).
F="$R/usr/lib/droiduin/system/framework/fonts"
rm -f "$F/NotoSansCJK-Regular.ttc"
for f in NotoSansEgyptianHieroglyphs-Regular.ttf NotoSansCuneiform-Regular.ttf \
 NotoSansAnatolianHieroglyphs-Regular.otf NotoSansLinearA-Regular.otf \
 NotoSansLinearB-Regular.ttf NotoSansOldPersian-Regular.ttf \
 NotoSansPhoenician-Regular.ttf NotoSansUgaritic-Regular.ttf \
 NotoSansGothic-Regular.ttf NotoSansRunic-Regular.ttf NotoSansOgham-Regular.ttf \
 NotoSansLycian-Regular.ttf NotoSansLydian-Regular.ttf NotoSansCarian-Regular.ttf \
 NotoSansCypriot-Regular.ttf NotoSansImperialAramaic-Regular.otf \
 NotoSansPalmyrene-Regular.otf NotoSansNabataean-Regular.otf \
 NotoSansHatran-Regular.otf NotoSansOldSouthArabian-Regular.otf \
 NotoSansOldNorthArabian-Regular.otf NotoSansAvestan-Regular.ttf \
 NotoSansBrahmi-Regular.ttf NotoSansKharoshthi-Regular.ttf \
 NotoSansOldItalic-Regular.ttf NotoSansOldTurkic-Regular.ttf \
 NotoSansGlagolitic-Regular.ttf NotoSansCoptic-Regular.ttf \
 NotoSansTifinagh-Regular.otf NotoSansVai-Regular.ttf NotoSansBamum-Regular.ttf \
 NotoSansMiao-Regular.otf NotoSansYi-Regular.ttf NotoSerifHentaigana.ttf \
 NotoSansGrantha-Regular.ttf NotoSansSharada-Regular.otf NotoSansTakri-VF.ttf \
 NotoSansModi-Regular.ttf NotoSansKaithi-Regular.ttf NotoSansMarchen-Regular.otf \
 NotoSansSoyombo-VF.ttf NotoSansBhaiksuki-Regular.otf NotoSansLepcha-Regular.ttf \
 NotoSansMongolian-Regular.ttf NotoSansPhagsPa-Regular.ttf NotoSansAdlam-VF.ttf; do
  rm -f "$F/$f"
done
# Hyphen: simpan Inggris saja (tidak ada hyph-id di paket).
find "$F/hyphen-data" -type f ! -name 'hyph-en-us.*' ! -name 'hyph-en-gb.*' -delete 2>/dev/null || true

# 3) glibc di luar closure DT_NEEDED (libvulkan/libGLESv2/nss/resolv DIPERTAHANKAN).
G="$R/lib/x86_64-linux-gnu"
for f in libsystemd.so.0.40.0 libdbus-1.so.3.38.3 libcap.so.2.75 libpsx.so.2.75 \
         libmvec.so.1 libbrotlienc.so.1.1.0 libexpatw.so.1.13.0; do
  rm -f "$G/$f"
done
# Symlink soname yang menunjuk file terhapus.
find "$G" -maxdepth 1 -type l ! -exec test -e {} \; -delete
# gconv: simpan CP125x + ISO8859 + indeks.
find "$G/gconv" -maxdepth 1 -type f ! -name 'CP125*.so' ! -name 'ISO8859-*.so' \
  ! -name 'gconv-modules*' -delete 2>/dev/null || true

# 4) Share tak terpakai headless (lisensi/NOTICE/zoneinfo/xkb inti tetap).
rm -rf "$R/usr/share/hwdata" "$R/usr/share/X11/xkb/geometry" \
       "$R/usr/share/doc/droiduin/docs" "$R/usr/share/doc/droiduin/README.md" \
       "$R/usr/lib/droiduin/system/bridge-tests" 2>/dev/null || true

# 5) Residu uji tidak boleh ikut paket.
rm -rf "$R/root/.droiduin" "$R/tmp"/* "$R/var/cache/apk"/* 2>/dev/null || true
echo "ramping selesai: $R"
