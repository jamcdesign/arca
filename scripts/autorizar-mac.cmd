@echo off
rem Autoriza la llave de Arca en el Mac. Pide la clave del Mac una sola vez.
rem Uso: autorizar-mac.cmd usuario@direccion-ip
if "%1"=="" (
  echo Falta usuario@direccion-ip
  exit /b 2
)
type "%USERPROFILE%\.ssh\arca_mac.pub" | ssh -o StrictHostKeyChecking=accept-new -o NumberOfPasswordPrompts=1 %1 "mkdir -p ~/.ssh && chmod 700 ~/.ssh && cat >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && echo LLAVE-AUTORIZADA"
