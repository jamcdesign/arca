# Quita Arca: detiene el programa, borra la tarea de arranque y la carpeta
# instalada. Hay que ejecutarlo como administrador. No toca ningun disco.
$carpeta = Join-Path $env:ProgramFiles 'Arca'
if (Get-ScheduledTask -TaskName 'Arca' -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName 'Arca'
    Unregister-ScheduledTask -TaskName 'Arca' -Confirm:$false
}
Get-Process arca-mount -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$carpeta\*" } | Stop-Process -Force
Start-Sleep -Seconds 1
if (Test-Path $carpeta) { Remove-Item -Recurse -Force $carpeta }
