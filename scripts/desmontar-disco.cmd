@echo off
rem Quita la unidad que monto montar-disco.cmd. No necesita administrador.
rem Uso: desmontar-disco.cmd <numero-de-disco>
if "%1"=="" (
  echo Uso: desmontar-disco.cmd ^<numero-de-disco^>
  exit /b 2
)
echo parar > "%~dp0..\imagenes\parar-disco-%1.txt"
