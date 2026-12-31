@echo off
rem Muestra un disco APFS como unidad de Windows, solo en lectura.
rem Uso (como administrador): montar-disco.cmd <numero-de-disco> <letra>
rem Para quitar la unidad: desmontar-disco.cmd <numero-de-disco>
if "%2"=="" (
  echo Uso: montar-disco.cmd ^<numero-de-disco^> ^<letra^>
  exit /b 2
)
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
del "%~dp0..\imagenes\parar-disco-%1.txt" 2>nul
"%~dp0..\target\release\arca-mount.exe" \\.\PhysicalDrive%1 \\.\%2: --stop-file "%~dp0..\imagenes\parar-disco-%1.txt" > "%~dp0..\imagenes\disco-%1-montaje.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\disco-%1-montaje.txt"
