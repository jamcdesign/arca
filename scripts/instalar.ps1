# Instala Arca: copia el programa a "Archivos de programa" y registra una tarea
# que lo arranca al iniciar sesion, con permisos de administrador y sin preguntar.
# Hay que ejecutarlo como administrador. Para quitarlo: desinstalar.ps1
$ErrorActionPreference = 'Stop'
$origen = Join-Path $PSScriptRoot '..\target\release\arca-mount.exe'
$carpeta = Join-Path $env:ProgramFiles 'Arca'
$registro = Join-Path $env:ProgramData 'Arca\arca.log'
$resultado = Join-Path $PSScriptRoot '..\imagenes\instalacion.txt'

try {
    # Detiene la copia instalada, si la hay, para poder reemplazarla.
    if (Get-ScheduledTask -TaskName 'Arca' -ErrorAction SilentlyContinue) {
        Stop-ScheduledTask -TaskName 'Arca'
    }
    Get-Process arca-mount -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -like "$carpeta\*" } | Stop-Process -Force
    Start-Sleep -Seconds 1

    New-Item -ItemType Directory -Force $carpeta | Out-Null
    Copy-Item $origen (Join-Path $carpeta 'arca-mount.exe') -Force

    $usuario = (Get-CimInstance Win32_ComputerSystem).UserName
    $accion = New-ScheduledTaskAction -Execute (Join-Path $carpeta 'arca-mount.exe') `
        -Argument "--watch --log `"$registro`""
    $inicio = New-ScheduledTaskTrigger -AtLogOn -User $usuario
    $quien = New-ScheduledTaskPrincipal -UserId $usuario -LogonType Interactive -RunLevel Highest
    $ajustes = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew
    Register-ScheduledTask -TaskName 'Arca' -Action $accion -Trigger $inicio -Principal $quien `
        -Settings $ajustes -Description 'Arca: monta los discos APFS al conectarlos.' -Force | Out-Null
    Start-ScheduledTask -TaskName 'Arca'
    "instalado para $usuario en $carpeta" | Out-File $resultado -Encoding utf8
} catch {
    "ERROR: $($_.Exception.Message)" | Out-File $resultado -Encoding utf8
    exit 1
}
