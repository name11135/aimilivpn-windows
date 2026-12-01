function Get-OwnedProcess($pidFile, $executable) {
    if (-not (Test-Path -LiteralPath $pidFile -PathType Leaf)) { return }
    $id = 0
    if (-not [int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$id)) { return }
    Get-Process -Id $id -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $executable }
}

function Test-Administrator {
    $principal = [Security.Principal.WindowsPrincipal]::new(
        [Security.Principal.WindowsIdentity]::GetCurrent()
    )
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Invoke-Control($url, $tokenFile, [switch]$Shutdown) {
    $token = (Get-Content -LiteralPath $tokenFile -Raw -ErrorAction Stop).Trim()
    if ($Shutdown) {
        Invoke-RestMethod -Uri ($url + 'api/shutdown') -Method Post -Headers @{'X-Aimili-Token' = $token} `
            -ContentType 'application/json' -Body '{}' -TimeoutSec 5
    } else {
        Invoke-RestMethod -Uri ($url + 'api/status') -Headers @{'X-Aimili-Token' = $token} -TimeoutSec 2
    }
}
