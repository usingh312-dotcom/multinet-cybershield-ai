<#
.SYNOPSIS
    NM-08.W1 Task 4 — Repeatable Mode A Failover Test Helper (Windows)

.DESCRIPTION
    Starts the Mode A benchmark runner (multi-conn or streaming) for 90 seconds,
    disables the specified physical adapter at t = 30 s, and re-enables it at t = 60 s.
    Logs exact wall-clock timestamps so detection time, broken in-flight TCP flows,
    streaming stalls, and re-admission time can be read directly from the 1 Hz CSV.

    REQUIRES ADMINISTRATOR PRIVILEGES for `netsh interface set interface`.

    HONESTY NOTE (Mode A):
    Mode A operates at the TCP connection layer (per-socket IP_UNICAST_IF), NOT per-packet.
    In-flight TCP connections on the disabled adapter WILL break and must be retried by the client.
    New connections must route 100% to the surviving adapter within <= 3 s without proxy crash.

.PARAMETER AdapterName
    Exact Windows adapter name to disable/re-enable (e.g. "Wi-Fi" or "Ethernet 2").

.PARAMETER Workload
    Benchmark workload: "multi-conn" (default) or "streaming".

.EXAMPLE
    .\scripts\mode_a_failover_test.ps1 -AdapterName "Wi-Fi" -Workload multi-conn
    .\scripts\mode_a_failover_test.ps1 -AdapterName "Ethernet 2" -Workload streaming
#>
param(
    [string]$AdapterName = "",

    [ValidateSet("", "wifi", "usb_tether", "secondary")]
    [string]$Role = "",

    [int]$InterfaceIndex = 0,

    [ValidateSet("multi-conn", "streaming")]
    [string]$Workload = "multi-conn",

    [int]$PreDropSecs = 30,
    [int]$DropDurationSecs = 30,
    [int]$PostRecoverySecs = 30
)

$ErrorActionPreference = "Stop"

# Resolve adapter dynamically by InterfaceIndex, Role (classification), or explicit AdapterName
if (-not $AdapterName) {
    $up = Get-NetAdapter -Physical -ErrorAction SilentlyContinue | Where-Object { $_.Status -eq 'Up' }
    if ($InterfaceIndex -gt 0) {
        $match = $up | Where-Object { $_.ifIndex -eq $InterfaceIndex } | Select-Object -First 1
    } elseif ($Role -eq "wifi") {
        $match = $up | Where-Object { $_.InterfaceDescription -match 'Wi-?Fi|Wireless|802\.11' -or $_.Name -match '^Wi-?Fi' } | Select-Object -First 1
    } elseif ($Role -eq "usb_tether" -or $Role -eq "secondary") {
        $match = $up | Where-Object { $_.InterfaceDescription -match 'Remote NDIS|RNDIS|Internet Sharing|USB|Android|Apple Mobile' } | Select-Object -First 1
        if (-not $match) {
            $match = $up | Where-Object { $_.InterfaceDescription -notmatch 'Wi-?Fi|Wireless|802\.11|Bluetooth|Virtual|TAP|VPN|Wintun' } | Select-Object -First 1
        }
    } else {
        Write-Error "Provide -AdapterName, -InterfaceIndex, or -Role (wifi | usb_tether | secondary)."
        exit 1
    }
    if (-not $match) {
        Write-Error "No Up physical adapter matched Role='$Role' InterfaceIndex=$InterfaceIndex."
        exit 1
    }
    $AdapterName = $match.Name
}

# Verify Administrator elevation for netsh interface toggle
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Administrator privileges are required to disable/enable '$AdapterName' via netsh. Re-run PowerShell as Administrator."
    exit 1
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $repoRoot "target\release\examples\mode_a_policy_benchmark.exe"
if (-not (Test-Path $exe)) {
    Write-Host "Building release mode_a_policy_benchmark..."
    Push-Location $repoRoot
    cargo build --release -p bonding-engine --example mode_a_policy_benchmark
    Pop-Location
}

$totalSecs = $PreDropSecs + $DropDurationSecs + $PostRecoverySecs
$safeTag = "failover_" + ($AdapterName -replace '[^A-Za-z0-9]', '_') + "_" + ($Workload -replace '-', '_')
$logDir = Join-Path $repoRoot "bench_results\$(Get-Date -Format 'yyyy-MM-dd')"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
$eventLog = Join-Path $logDir "${safeTag}_events.txt"

$argsList = @(
    "--mode", "mode-a",
    "--workload", $Workload,
    "--profile", "small",
    "--trials", "1",
    "--duration", "$totalSecs",
    "--idle-secs", "3",
    "--output-dir", $logDir,
    "--output-tag", $safeTag
)
if ($Role -eq "usb_tether" -or $Role -eq "secondary" -or $InterfaceIndex -gt 0) {
    $argsList += @("--adapter-b-name", $AdapterName)
}

Write-Host "Starting Mode A failover test: adapter='$AdapterName', workload='$Workload', duration=${totalSecs}s"
"START $(Get-Date -Format 'o') adapter=$AdapterName workload=$Workload" | Out-File -FilePath $eventLog -Encoding UTF8

$proc = Start-Process -FilePath $exe -ArgumentList $argsList -WorkingDirectory $repoRoot -PassThru -NoNewWindow

try {
    # Wait for 3s idle pre-check + PreDropSecs
    Start-Sleep -Seconds ($PreDropSecs + 4)
    $tDrop = Get-Date
    Write-Host "[$($tDrop.ToString('HH:mm:ss'))] Disabling '$AdapterName'..."
    "DISABLE $(Get-Date -Format 'o') adapter=$AdapterName" | Out-File -FilePath $eventLog -Append -Encoding UTF8
    netsh interface set interface name="$AdapterName" admin=disabled | Out-Null

    Start-Sleep -Seconds $DropDurationSecs
    $tEnable = Get-Date
    Write-Host "[$($tEnable.ToString('HH:mm:ss'))] Re-enabling '$AdapterName'..."
    "ENABLE $(Get-Date -Format 'o') adapter=$AdapterName" | Out-File -FilePath $eventLog -Append -Encoding UTF8
    netsh interface set interface name="$AdapterName" admin=enabled | Out-Null

    $proc.WaitForExit()
    "END $(Get-Date -Format 'o') exit_code=$($proc.ExitCode)" | Out-File -FilePath $eventLog -Append -Encoding UTF8
    Write-Host "Failover run completed (exit=$($proc.ExitCode)). Inspect CSV and event log in: $logDir"
}
finally {
    # Always ensure adapter is re-enabled on script interruption
    try {
        netsh interface set interface name="$AdapterName" admin=enabled | Out-Null
    } catch {}
}
