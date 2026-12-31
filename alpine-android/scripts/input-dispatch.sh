#!/bin/sh
# Baca perintah input dari stdin (FIFO /run/asteros/input), teruskan ke cage:
#   tap X Y      klik kiri absolut (asteros-input, zwlr_virtual_pointer_v1)
#   move X Y     gerakkan pointer absolut
#   key NAMA     tombol xkb, mis. Return Escape BackSpace Tab Up Down (wtype)
#   type TEKS    ketik teks (wtype, virtual-keyboard)
#   swipe X1 Y1 X2 Y2 MS   tekan-geser-lepas
#   resize W H   ubah ukuran output headless (wlr-randr)
# Ukuran output dari OUTPUT_W/OUTPUT_H (di-set session.sh).
W=${OUTPUT_W:-540}; H=${OUTPUT_H:-960}
# FIFO dibuka read-write dan dipertahankan: penulis (backend) membuka-menutup
# FIFO per perintah; tanpa ini read kena EOF dan dispatch mati setelah
# perintah pertama (bug terbukti 2026-12-31).
if [ -p /run/asteros/input ]; then exec 3<>/run/asteros/input; else exec 3<&0; fi
while IFS= read -r line <&3; do
  case $line in
    "tap "*)  set -- $line; asteros-input tap "$2" "$3" "$W" "$H" ;;
    "move "*) set -- $line; asteros-input move "$2" "$3" "$W" "$H" ;;
    "key "*)  set -- $line; wtype -k "$2" ;;
    "type "*) wtype -d 60 "${line#type }" ;;
    "swipe "*) set -- $line; asteros-input swipe "$2" "$3" "$4" "$5" "$W" "$H" "${6:-300}" ;;
    "resize "*) set -- $line; W=$2; H=$3; export OUTPUT_W=$W OUTPUT_H=$H;
      wlr-randr --output HEADLESS-1 --custom-mode "${W}x${H}" >/run/asteros/wlr-randr.log 2>&1 || true ;;
    "") ;;
    *) echo "perintah tak dikenal: $line" >&2 ;;
  esac
done
