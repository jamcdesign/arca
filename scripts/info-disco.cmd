@echo off
rem Muestra lo que Arca ve en un disco fisico, solo en lectura.
rem Uso (como administrador): info-disco.cmd <numero-de-disco>
rem El resultado queda en imagenes\disco-<numero>-info.txt
if "%1"=="" (
  echo Falta el numero de disco.
  exit /b 2
)
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
"%~dp0..\target\release\arca-inspect.exe" info \\.\PhysicalDrive%1 > "%~dp0..\imagenes\disco-%1-info.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\disco-%1-info.txt"
