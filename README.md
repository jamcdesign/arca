# Arca

Arca permite usar discos APFS (los de Mac) en Windows 11. Como el arca: lo que entra
se conserva a salvo.

Está escrita en Rust. Proyecto personal, en construcción por fases; cada fase debe
pasar sus pruebas antes de empezar la siguiente.

| Fase | Qué hace | Estado |
|---|---|---|
| 0 | Copia de seguridad verificada y revisión del firmware de los discos | Pendiente (manual) |
| 1 | Leer imágenes APFS de prueba creadas en un Mac | En curso |
| 2 | Leer los discos reales con letra de unidad, sin permiso de escritura | Pendiente |
| 3 | Escribir solo en imágenes de prueba, con cortes simulados | Pendiente |
| 4 | Escribir en un disco de sacrificio | Pendiente |
| 5 | Escribir en los discos de trabajo | Pendiente |

## Reglas del proyecto

- El núcleo (`arca-core`) no puede escribir en un disco: su interfaz de acceso solo
  tiene lectura. La escritura llegará en una pieza aparte, en la fase 3.
- Ante cualquier cosa que no entienda (funciones desconocidas, sumas de control que
  no cuadran), Arca se niega a continuar en vez de suponer.
- Nada se prueba en un disco real hasta haberlo demostrado en imágenes.

## Piezas

- `crates/arca-core`: lectura de APFS, independiente de Windows.
- `crates/arca-inspect`: herramienta que muestra qué ve Arca en una imagen.

## Uso

```powershell
cargo test --workspace
```

```powershell
cargo run -p arca-inspect -- ruta\a\imagen.dmg
```

## Documentos

- `reports/`: informe de investigación y plan por fases.
- `research_notes/`: notas con las fuentes.
