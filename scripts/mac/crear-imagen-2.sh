#!/bin/bash
# Imagen APFS de prueba 2 para Arca: casos dificiles. Dos volumenes en un mismo
# contenedor (uno normal y otro que distingue mayusculas), archivos fragmentados,
# un archivo disperso de mas de 4 GB, nombres largos, carpetas muy profundas, una
# carpeta enorme y cambios posteriores (borrados, renombrados, sobrescrituras).
set -euo pipefail

D="$HOME/ArcaPruebas"
NAME="arca-prueba-2"
IMG="$D/$NAME.dmg"
mkdir -p "$D"
if [ -e "$IMG" ]; then
  echo "ya existe: $IMG" >&2
  exit 1
fi

hdiutil create -size 700m -fs APFS -volname ArcaPrueba2 "$IMG" >/dev/null 2>&1
ATTACH=$(hdiutil attach "$IMG" -nobrowse 2>/dev/null)
DEV=$(printf '%s\n' "$ATTACH" | awk 'NR==1{print $1}')
V=$(printf '%s\n' "$ATTACH" | awk -F'\t' '/\/Volumes\//{print $NF}')
CONT=$(diskutil info -plist "$V" | plutil -extract ParentWholeDisk raw -)
diskutil apfs addVolume "$CONT" "Case-sensitive APFS" ArcaSensible >/dev/null
S="/Volumes/ArcaSensible"
echo "imagen en $DEV, contenedor $CONT, volumenes: $V y $S"

# --- Volumen normal -------------------------------------------------------
printf 'x' > "$V/1-byte.bin"
head -c 4095 /dev/urandom > "$V/4095.bin"
head -c 4096 /dev/urandom > "$V/4096.bin"
head -c 4097 /dev/urandom > "$V/4097.bin"
: > "$V/vacio.txt"
mkdir "$V/carpeta-vacia"

LARGO=$(printf 'L%.0s' $(seq 1 251)).txt
echo "nombre de 255 bytes" > "$V/$LARGO"
printf 'nfc\n' > "$V/nfc-$(printf '\xc3\xa9').txt"
printf 'nfd\n' > "$V/nfd-e$(printf '\xcc\x81').txt"
echo "emoji" > "$V/emoji-$(printf '\xf0\x9f\x8e\xa8')-flyer.txt"
echo "mayus" > "$V/ÁRBOL Ñandú ÇA.TXT"

P="$V/profundo"
for i in $(seq 1 40); do P="$P/nivel-$i"; done
mkdir -p "$P"
echo "al fondo" > "$P/fondo.txt"

mkdir "$V/enorme"
for i in $(seq 1 12000); do
  echo "$i" > "$V/enorme/archivo-con-nombre-algo-largo-para-llenar-nodos-$i.txt"
done

for i in $(seq 1 60); do
  dd if=/dev/urandom bs=64k count=1 2>/dev/null >> "$V/fragmentado-a.bin"
  dd if=/dev/urandom bs=64k count=1 2>/dev/null >> "$V/fragmentado-b.bin"
  if [ $((i % 5)) -eq 0 ]; then sync; fi
done

dd if=/dev/urandom of="$V/disperso-5GB.bin" bs=1m count=1 seek=5000 2>/dev/null
dd if=/dev/urandom of="$V/disperso-medio.bin" bs=1m count=1 seek=3 2>/dev/null
dd if=/dev/urandom of="$V/disperso-medio.bin" bs=1m count=1 seek=9 conv=notrunc 2>/dev/null

dd if=/dev/urandom of="$V/grande-120MB.bin" bs=1m count=120 2>/dev/null
cp -c "$V/grande-120MB.bin" "$V/clon-modificado.bin"
dd if=/dev/urandom of="$V/clon-modificado.bin" bs=1m count=2 seek=50 conv=notrunc 2>/dev/null

echo "con fork" > "$V/con-fork.txt"
printf 'datos del resource fork' > "$V/con-fork.txt/..namedfork/rsrc"
echo "con atributo grande" > "$V/atributo-grande.txt"
xattr -w com.arca.grande "$(head -c 9000 /dev/zero | tr '\0' 'x')" "$V/atributo-grande.txt"

echo "viejo" > "$V/viejo.txt"
touch -t 200001010000 "$V/viejo.txt"
echo "privado" > "$V/privado.txt"
chmod 600 "$V/privado.txt"
echo "ejecutable" > "$V/ejecutable.sh"
chmod 755 "$V/ejecutable.sh"

mkdir "$V/enlaces"
echo "original" > "$V/enlaces/original.txt"
ln "$V/enlaces/original.txt" "$V/enlaces/duro-1.txt"
ln "$V/enlaces/original.txt" "$V/duro-en-raiz.txt"
ln -s enlaces/original.txt "$V/simbolico-relativo"
ln -s /no/existe "$V/simbolico-roto"
ln -s enlaces "$V/simbolico-a-carpeta"

# Cambios posteriores: obligan a APFS a reescribir partes del arbol.
mkdir "$V/borrar"
for i in $(seq 1 1000); do echo "temporal $i" > "$V/borrar/t-$i.txt"; done
sync
for i in $(seq 1 2 1000); do rm "$V/borrar/t-$i.txt"; done
mkdir "$V/antes"
echo "se movera" > "$V/antes/movido.txt"
sync
mv "$V/antes" "$V/despues"
head -c 300000 /dev/urandom > "$V/reescrito.bin"
sync
head -c 100000 /dev/urandom > "$V/reescrito.bin"
echo "anadido" >> "$V/reescrito.bin"
head -c 500000 /dev/urandom > "$V/truncado.bin"
sync
: > "$V/truncado.bin"
echo "tras truncar" > "$V/truncado.bin"

# --- Volumen que distingue mayusculas ------------------------------------
echo "minusculas" > "$S/archivo.txt"
echo "Capital" > "$S/Archivo.txt"
echo "MAYUSCULAS" > "$S/ARCHIVO.TXT"
mkdir "$S/Carpeta" "$S/carpeta"
echo "en Carpeta" > "$S/Carpeta/dato.txt"
echo "en carpeta" > "$S/carpeta/dato.txt"
printf 'nfc\n' > "$S/nfc-$(printf '\xc3\xa9').txt"
printf 'nfd\n' > "$S/nfd-e$(printf '\xcc\x81').txt"
head -c 2000000 /dev/urandom > "$S/datos-2MB.bin"
sync

registrar() {
  (cd "$1" && find . -type f ! -path './.fseventsd/*' ! -name .DS_Store \
    -exec shasum -a 256 {} + | sort -k2) > "$D/$2-huellas.txt"
  (cd "$1" && find . ! -path './.fseventsd*' ! -name .DS_Store \
    -exec stat -f '%N|%HT|%z|%l|%Y|%m|%Lp|%u|%g' {} + | sort) > "$D/$2-lista.txt"
  echo "$2: $(wc -l < "$D/$2-huellas.txt") archivos, $(wc -l < "$D/$2-lista.txt") entradas"
}
registrar "$V" "$NAME-normal"
registrar "$S" "$NAME-sensible"

hdiutil detach "$DEV" >/dev/null
ls -l "$D"
