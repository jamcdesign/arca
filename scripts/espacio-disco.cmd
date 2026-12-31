@echo off
rem Comprueba el mapa de espacio libre de un disco fisico, solo en lectura.
rem Uso (como administrador): espacio-disco.cmd <numero-de-disco>
rem El resultado queda en imagenes\disco-<numero>-espacio.txt
if "%1"=="" (
  echo Falta el numero de disco.
  exit /b 2
)
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
"%~dp0..\target\release\arca-inspect.exe" space \\.\PhysicalDrive%1 > "%~dp0..\imagenes\disco-%1-espacio.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\disco-%1-espacio.txt"
