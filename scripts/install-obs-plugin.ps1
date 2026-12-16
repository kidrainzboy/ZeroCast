param(
    [switch]$Release,
    [string]$ObsPluginsDir = "$env:ProgramData\obs-studio\plugins"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot

Push-Location $RepoRoot
try {
    if ($Release) {
        cargo build -p zerocast-obs --release
        $DllPath = Join-Path $RepoRoot "target\release\zerocast_obs.dll"
    } else {
        cargo build -p zerocast-obs
        $DllPath = Join-Path $RepoRoot "target\debug\zerocast_obs.dll"
    }

    if (-not (Test-Path $DllPath)) {
        throw "Built plugin DLL not found at $DllPath"
    }

    $DestDir = Join-Path $ObsPluginsDir "zerocast-obs\bin\64bit"
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    Copy-Item -Force $DllPath (Join-Path $DestDir "zerocast_obs.dll")

    Write-Host "Installed zerocast_obs.dll to $DestDir" -ForegroundColor Green
    Write-Host "Restart OBS Studio and add the 'ZeroCast Screen' source." -ForegroundColor Cyan
} finally {
    Pop-Location
}
