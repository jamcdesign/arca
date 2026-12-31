@echo off
rem Lee el contenido completo de todos los archivos de un disco fisico con Arca,
rem solo en lectura. Uso (como administrador): leer-disco.cmd <numero-de-disco>
rem El resultado queda en imagenes\disco-<numero>-lectura.txt
if "%1"=="" (
  echo Falta el numero de disco.
  exit /b 2
)
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
"%~dp0..\target\release\arca-inspect.exe" readall \\.\PhysicalDrive%1 > "%~dp0..\imagenes\disco-%1-lectura.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\disco-%1-lectura.txt"
