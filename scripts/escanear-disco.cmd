@echo off
rem Recorre todo un disco fisico con Arca, solo en lectura y sin leer el contenido
rem de los archivos. Uso (como administrador): escanear-disco.cmd <numero-de-disco>
rem El resultado queda en imagenes\disco-<numero>-escaneo.txt
if "%1"=="" (
  echo Falta el numero de disco.
  exit /b 2
)
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
"%~dp0..\target\release\arca-inspect.exe" scan \\.\PhysicalDrive%1 > "%~dp0..\imagenes\disco-%1-escaneo.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\disco-%1-escaneo.txt"
