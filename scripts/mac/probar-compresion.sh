#!/bin/bash
# Averigua como conseguir archivos comprimidos por macOS (decmpfs) en una imagen.
set -uo pipefail
D="$HOME/ArcaPruebas"
IMG="$D/.tmp-compresion.dmg"
rm -f "$IMG"

echo "== archivos comprimidos ya presentes en el Mac =="
find /Applications /Library/Fonts /usr/share -type f -flags +compressed -size +1k 2>/dev/null | head -8

hdiutil create -size 60m -fs APFS -volname ArcaTmp "$IMG" >/dev/null 2>&1
V=$(hdiutil attach "$IMG" -nobrowse 2>/dev/null | awk -F'\t' '/\/Volumes\//{print $NF}')

mkdir -p "$D/.tmp-origen"
head -c 300000 < <(yes "Arca conserva todo a salvo. ") > "$D/.tmp-origen/texto-grande.txt"
printf 'pequeno y comprimible aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n' > "$D/.tmp-origen/texto-chico.txt"

echo "== ditto --hfsCompression de una carpeta =="
ditto --hfsCompression "$D/.tmp-origen" "$V/con-ditto"
ls -lO "$V/con-ditto"

echo "== copia de un archivo ya comprimido del sistema (ditto sin opciones) =="
SRC=$(find /Applications /usr/share -type f -flags +compressed -size +100k 2>/dev/null | head -1)
echo "origen: $SRC"
if [ -n "$SRC" ]; then
  ditto "$SRC" "$V/copia-ditto.bin"
  ditto --hfsCompression "$SRC" "$V/copia-ditto-hfs.bin"
  cp -p "$SRC" "$V/copia-cp.bin"
  ls -lO "$V"
fi

echo "== herramientas =="
command -v afsctool applesauce fscmp 2>/dev/null || echo "sin afsctool/applesauce/fscmp"
xcode-select -p 2>/dev/null || echo "sin herramientas de Xcode"

hdiutil detach "$V" >/dev/null 2>&1
rm -rf "$D/.tmp-origen" "$IMG"
