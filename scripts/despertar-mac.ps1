# Despierta el Mac por red (Wake-on-LAN) y le pide mantenerse despierto.
# Uso: .\scripts\despertar-mac.ps1 [-Minutos 60]
# El Mac se indica en la variable de entorno ARCA_MAC, como usuario@direccion-ip.
param([int]$Minutos = 60)

if ($env:ARCA_MAC -notmatch '^([^@]+)@(\d+\.\d+\.\d+)\.\d+$') {
    Write-Output 'Falta la variable ARCA_MAC (usuario@direccion-ip).'
    exit 1
}
$user = $Matches[1]
$broadcast = $Matches[2] + '.255'
$ip = ($env:ARCA_MAC -split '@')[1]
$key = "$env:USERPROFILE\.ssh\arca_mac"
$ssh = @('-i', $key, '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes', '-o', 'ConnectTimeout=6')

$neighbor = Get-NetNeighbor -IPAddress $ip -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $neighbor -or $neighbor.LinkLayerAddress -notmatch '^[0-9A-F-]{17}$') {
    Write-Output "No conozco la direccion fisica del Mac ($ip)."
    exit 1
}
$mac = $neighbor.LinkLayerAddress -split '-' | ForEach-Object { [Convert]::ToByte($_, 16) }
$packet = [byte[]](, 0xFF * 6) + ($mac * 16)

$seconds = $Minutos * 60
foreach ($try in 1..6) {
    $udp = New-Object Net.Sockets.UdpClient
    $udp.EnableBroadcast = $true
    1..3 | ForEach-Object { [void]$udp.Send($packet, $packet.Length, $broadcast, 9) }
    $udp.Close()
    Start-Sleep -Seconds 3
    $out = ssh @ssh "$user@$ip" "caffeinate -u -t 3; nohup caffeinate -dimsu -t $seconds >/dev/null 2>&1 & echo despierto"
    if ($out -match 'despierto') {
        Write-Output "Mac despierto (intento $try), activo durante $Minutos minutos."
        exit 0
    }
}
Write-Output 'No pude despertar el Mac.'
exit 1
