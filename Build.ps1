[CmdletBinding()]
param([switch]$SkipTests)
$ErrorActionPreference = 'Stop'
$cargo = (Get-Command cargo -CommandType Application -ErrorAction Stop).Source
$bindgen = (Get-Command wasm-bindgen -CommandType Application -ErrorAction Stop).Source
if ((& $bindgen --version) -ne 'wasm-bindgen 0.2.105') {
    throw 'Install wasm-bindgen-cli 0.2.105 before building.'
}

function Invoke-Checked($program, [string[]]$arguments) {
    & $program @arguments
    if ($LASTEXITCODE -ne 0) { throw "Build step failed: $program $arguments" }
}

Push-Location $PSScriptRoot
try {
    $metadata = & $cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Could not read Cargo workspace settings.' }
    $target = ($metadata | ConvertFrom-Json).target_directory
    if (-not $SkipTests) { Invoke-Checked $cargo @('test','--locked','--release','-p','aimilivpn') }
    Invoke-Checked $cargo @('build','--locked','--release','-p','aimili-web','--target','wasm32-unknown-unknown')
    Invoke-Checked $cargo @('build','--locked','--release','-p','aimilivpn')

    $dist = Join-Path $PSScriptRoot 'dist'
    $wasm = Join-Path $target 'wasm32-unknown-unknown\release\aimili_web.wasm'
    Invoke-Checked $bindgen @('--target','web','--no-typescript','--out-dir',$dist,$wasm)
    foreach ($asset in @('boot.js','index.html','app.css')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "crates\web\assets\$asset") -Destination $dist -Force
    }
    $bin = Join-Path $PSScriptRoot 'bin'
    New-Item -ItemType Directory -Path $bin -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $target 'release\aimilivpn.exe') -Destination $bin -Force
    Write-Host 'AimiliVPN Rust build complete.'
} finally {
    Pop-Location
}
