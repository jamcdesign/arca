@echo off
rem Arca en modo vigilante: monta sola, en solo lectura, cada disco APFS que se
rem conecte, y lo suelta cuando Windows lo expulsa. Necesita administrador.
rem Para detenerla: crear el archivo imagenes\parar-vigilante.txt
if not exist "%~dp0..\imagenes" mkdir "%~dp0..\imagenes"
del "%~dp0..\imagenes\parar-vigilante.txt" 2>nul
"%~dp0..\target\release\arca-mount.exe" --watch --stop-file "%~dp0..\imagenes\parar-vigilante.txt" >> "%~dp0..\imagenes\vigilante.txt" 2>&1
echo codigo de salida: %errorlevel% >> "%~dp0..\imagenes\vigilante.txt"
