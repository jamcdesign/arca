#!/bin/bash
# Crea en el Mac una imagen APFS de prueba para Arca, con contenido sintetico,
# y deja junto a ella las huellas SHA-256 y un listado tal como los ve macOS.
set -euo pipefail

D="$HOME/ArcaPruebas"
NAME="arca-prueba-1"
IMG="$D/$NAME.dmg"
mkdir -p "$D"
if [ -e "$IMG" ]; then
  echo "ya existe: $IMG" >&2
  exit 1
fi

hdiutil create -size 200m -fs APFS -volname ArcaPrueba1 "$IMG" >/dev/null
V=$(hdiutil attach "$IMG" -nobrowse | awk -F'\t' '/\/Volumes\//{print $NF}')
echo "montada en: $V"

echo "hola arca" > "$V/hola.txt"
: > "$V/vacio.txt"
mkdir -p "$V/Carpeta/Sub carpeta/Más profundo"
printf 'ñandú\n' > "$V/Carpeta/Diseño señal.txt"
echo "mayusculas" > "$V/Carpeta/Sub carpeta/MAYUSCULAS.TXT"
echo "unicode" > "$V/Carpeta/Sub carpeta/Más profundo/日本語.txt"

dd if=/dev/urandom of="$V/aleatorio-5MB.bin" bs=1m count=5 2>/dev/null
dd if=/dev/urandom of="$V/aleatorio-37MB.bin" bs=1m count=37 2>/dev/null
cp -c "$V/aleatorio-5MB.bin" "$V/clon-5MB.bin"

# Sin tuberia: con pipefail, "yes | head" termina con SIGPIPE y aborta el script.
head -c 3000000 < <(yes "Arca conserva todo a salvo. ") > "$V/texto-3MB.txt"
ditto --hfsCompression "$V/texto-3MB.txt" "$V/texto-3MB-comprimido.txt"
printf 'pequeno y comprimido\n' > "$D/.tmp-pequeno.txt"
ditto --hfsCompression "$D/.tmp-pequeno.txt" "$V/pequeno-comprimido.txt"
rm -f "$D/.tmp-pequeno.txt"

ln -s hola.txt "$V/enlace-simbolico"
ln "$V/hola.txt" "$V/enlace-duro.txt"
dd if=/dev/zero of="$V/disperso-10MB.bin" bs=1 count=1 seek=10485759 2>/dev/null
xattr -w com.arca.prueba "valor de prueba" "$V/hola.txt"

mkdir "$V/muchos"
for i in $(seq 1 2000); do
  echo "archivo $i" > "$V/muchos/archivo-$i.txt"
done
sync

(cd "$V" && find . -type f -not -path './.fseventsd/*' -not -name '.DS_Store' \
  -exec shasum -a 256 {} + | sort -k2) > "$D/$NAME-huellas.txt"
(cd "$V" && find . -not -path './.fseventsd*' -not -name '.DS_Store' \
  -exec stat -f '%N|%HT|%z|%l|%Y' {} + | sort) > "$D/$NAME-lista.txt"
ls -lO "$V" > "$D/$NAME-raiz.txt"

hdiutil detach "$V" >/dev/null
echo "archivos con huella: $(wc -l < "$D/$NAME-huellas.txt")"
ls -l "$D"
