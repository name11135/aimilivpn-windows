[CmdletBinding()]
param([switch]$Preview)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'scripts\Service.ps1')
$root = [IO.Path]::GetFullPath($PSScriptRoot)
if (-not $Preview -and -not (Test-Administrator)) {
    $arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    $runner = Start-Process -FilePath 'powershell.exe' -Verb RunAs -WindowStyle Hidden -ArgumentList $arguments -PassThru
    $runner.WaitForExit()
    exit $runner.ExitCode
}

$stateDir = if ($Preview) { Join-Path $root 'preview-data\runtime\state' } else { Join-Path $root 'runtime\state' }
$url = if ($Preview) { 'http://127.0.0.1:18686/' } else { 'http://127.0.0.1:8686/' }
$exe = Join-Path $root 'bin\aimilivpn.exe'
$pidFile = Join-Path $stateDir 'service.pid'
$tokenFile = Join-Path $stateDir 'control.token'
$service = Get-OwnedProcess $pidFile $exe
if ($service) {
    $requestError = $null
    try { Invoke-Control $url $tokenFile -Shutdown | Out-Null } catch { $requestError = $_ }
    if (-not $service.WaitForExit(18000)) {
        if ($requestError) { throw $requestError }
        throw 'AimiliVPN has not stopped. See logs\service.log.'
    }
}

if (-not $Preview) {
    $corePid = Join-Path $root 'runtime\mihomo\mihomo.pid'
    $core = Get-OwnedProcess $corePid (Join-Path $root 'bin\mihomo.exe')
    if ($core) { Stop-Process -InputObject $core }
}
Write-Host 'AimiliVPN stopped.'
