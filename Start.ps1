[CmdletBinding()]
param([switch]$Preview, [switch]$NoBrowser)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'scripts\Service.ps1')
$root = [IO.Path]::GetFullPath($PSScriptRoot)
$exe = Join-Path $root 'bin\aimilivpn.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    throw 'bin\aimilivpn.exe is missing. Extract the Release ZIP or run Build.cmd.'
}

if (-not $Preview -and -not (Test-Administrator)) {
    $arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    if ($NoBrowser) { $arguments += ' -NoBrowser' }
    $runner = Start-Process -FilePath 'powershell.exe' -Verb RunAs -WindowStyle Hidden -ArgumentList $arguments -PassThru
    $runner.WaitForExit()
    exit $runner.ExitCode
}

$env:AIMILI_DATA = if ($Preview) { Join-Path $root 'preview-data' } else { $root }
$env:AIMILI_ASSETS = Join-Path $root 'dist'
$url = if ($Preview) { 'http://127.0.0.1:18686/' } else { 'http://127.0.0.1:8686/' }
$pidFile = Join-Path $env:AIMILI_DATA 'runtime\state\service.pid'
$tokenFile = Join-Path $env:AIMILI_DATA 'runtime\state\control.token'
if (Get-OwnedProcess $pidFile $exe) {
    $status = Invoke-Control $url $tokenFile
    if ($status.management -ne $url) { throw 'A different service is using the management port.' }
    Write-Host "AimiliVPN is already running at $url"
    if (-not $NoBrowser) { Start-Process $url }
    exit 0
}

$core = $null
$service = $null
$corePid = Join-Path $root 'runtime\mihomo\mihomo.pid'
try {
    if (-not $Preview) {
        $mihomo = Join-Path $root 'bin\mihomo.exe'
        $config = Join-Path $root 'config\mihomo\config.yaml'
        $profile = Join-Path $root 'runtime\mihomo'
        if (-not (Test-Path -LiteralPath $mihomo -PathType Leaf) -or -not (Test-Path -LiteralPath $config -PathType Leaf)) {
            throw 'Set up bin\mihomo.exe and config\mihomo\config.yaml as described in README.md.'
        }
        if (-not (Get-OwnedProcess $corePid $mihomo)) {
            if (Get-NetTCPConnection -LocalPort 17890 -State Listen -ErrorAction SilentlyContinue) {
                throw 'Port 17890 is already used by another process.'
            }
            New-Item -ItemType Directory -Path $profile -Force | Out-Null
            & $mihomo -t -d $profile -f $config *> (Join-Path $profile 'config-check.log')
            if ($LASTEXITCODE -ne 0) { throw 'Mihomo configuration failed. See runtime\mihomo\config-check.log.' }
            $core = Start-Process -FilePath $mihomo -ArgumentList @('-d', ('"' + $profile + '"'), '-f', ('"' + $config + '"')) `
                -WorkingDirectory $profile -WindowStyle Hidden -PassThru `
                -RedirectStandardOutput (Join-Path $profile 'stdout.log') -RedirectStandardError (Join-Path $profile 'stderr.log')
            [IO.File]::WriteAllText($corePid, [string]$core.Id)
        }
        $owner = Get-OwnedProcess $corePid $mihomo
        if (-not $owner) { throw 'Mihomo did not start. See runtime\mihomo\stderr.log.' }
        $deadline = (Get-Date).AddSeconds(16)
        do {
            $transportReady = [bool](Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort 17890 -State Listen `
                -OwningProcess $owner.Id -ErrorAction SilentlyContinue)
            if (-not $transportReady) { Start-Sleep -Milliseconds 300 }
        } while (-not $transportReady -and -not $owner.HasExited -and (Get-Date) -lt $deadline)
        if (-not $transportReady) { throw 'Mihomo did not listen on 127.0.0.1:17890.' }
    }

    $launch = @{FilePath = $exe; WorkingDirectory = $root; WindowStyle = 'Hidden'; PassThru = $true}
    if ($Preview) { $launch.ArgumentList = '--preview' }
    $service = Start-Process @launch
    $deadline = (Get-Date).AddSeconds(25)
    do {
        Start-Sleep -Milliseconds 300
        if ($service.HasExited) { throw "AimiliVPN exited with code $($service.ExitCode). See logs\service.log under $env:AIMILI_DATA." }
        $ready = $false
        try { $ready = (Invoke-Control $url $tokenFile).management -eq $url } catch {}
    } while (-not $ready -and (Get-Date) -lt $deadline)
    if (-not $ready) { throw 'AimiliVPN did not respond in time.' }
} catch {
    if ($service -and -not $service.HasExited) { Stop-Process -InputObject $service -ErrorAction SilentlyContinue }
    if ($core -and -not $core.HasExited) { Stop-Process -InputObject $core -ErrorAction SilentlyContinue }
    throw
}
Write-Host "AimiliVPN is running at $url"
Write-Host ('Login file: ' + (Join-Path $env:AIMILI_DATA 'config\Login.txt'))
if (-not $NoBrowser) { Start-Process $url }
