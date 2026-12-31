#!/bin/bash
# Imagen APFS de prueba 3 para Arca: archivos comprimidos por macOS (decmpfs).
#  - comprimidos/: datos sinteticos comprimidos por "ditto --hfsCompression".
#  - del-sistema/: copias de archivos que macOS ya tenia comprimidos (recursos
#    pequenos de aplicaciones instaladas), para cubrir otros algoritmos.
set -euo pipefail

D="$HOME/ArcaPruebas"
NAME="arca-prueba-3"
IMG="$D/$NAME.dmg"
O="$D/.tmp-origen-3"
if [ -e "$IMG" ]; then
  echo "ya existe: $IMG" >&2
  exit 1
fi
rm -rf "$O"
mkdir -p "$O"

texto() { head -c "$1" < <(yes "Arca conserva todo a salvo. Flyer $1. "); }
texto 200      > "$O/texto-200B.txt"
texto 2000     > "$O/texto-2KB.txt"
texto 10000    > "$O/texto-10KB.txt"
texto 65536    > "$O/texto-64KB-exacto.txt"
texto 65537    > "$O/texto-64KB-mas-1.txt"
texto 70000    > "$O/texto-70KB.txt"
texto 300000   > "$O/texto-300KB.txt"
texto 3000000  > "$O/texto-3MB.txt"
texto 20000000 > "$O/texto-20MB.txt"
head -c 200000 /dev/urandom > "$O/aleatorio-200KB.bin"
{ head -c 100000 /dev/urandom; texto 100000; head -c 100000 /dev/urandom; texto 100000; } > "$O/mezcla-400KB.bin"
head -c 1000000 /dev/zero > "$O/ceros-1MB.bin"
: > "$O/vacio.txt"
printf 'a' > "$O/un-byte.txt"

hdiutil create -size 150m -fs APFS -volname ArcaPrueba3 "$IMG" >/dev/null 2>&1
ATTACH=$(hdiutil attach "$IMG" -nobrowse 2>/dev/null)
DEV=$(printf '%s\n' "$ATTACH" | awk 'NR==1{print $1}')
V=$(printf '%s\n' "$ATTACH" | awk -F'\t' '/\/Volumes\//{print $NF}')

ditto --hfsCompression "$O" "$V/comprimidos"

mkdir "$V/del-sistema"
n=0
while IFS= read -r src; do
  n=$((n + 1))
  ditto "$src" "$V/del-sistema/$n-$(basename "$src")" 2>/dev/null || true
done < <(find /Applications /Library/Fonts /usr/share -type f -flags +compressed \
           -size -4000k \( -name '*.strings' -o -name '*.plist' -o -name '*.nib' \
           -o -name '*.png' -o -name '*.txt' -o -name '*.ttf' -o -name '*.otf' \
           -o -name '*.car' -o -name 'CodeResources' \) 2>/dev/null | awk 'NR % 7 == 1' | head -120)
sync

(cd "$V" && find . -type f ! -path './.fseventsd/*' ! -name .DS_Store \
  -exec shasum -a 256 {} + | sort -k2) > "$D/$NAME-huellas.txt"
(cd "$V" && find . ! -path './.fseventsd*' ! -name .DS_Store \
  -exec stat -f '%N|%HT|%z|%l|%Y|%m|%Lp|%u|%g' {} + | sort) > "$D/$NAME-lista.txt"
echo "archivos: $(wc -l < "$D/$NAME-huellas.txt")"
echo "marcados como comprimidos: $(find "$V" -type f -flags +compressed | wc -l)"

hdiutil detach "$DEV" >/dev/null
rm -rf "$O"
ls -l "$D" | grep "$NAME"
