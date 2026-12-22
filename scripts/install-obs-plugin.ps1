param(
    [switch]$Release,
    [string]$ObsPluginsDir = "$env:ProgramData\obs-studio\plugins"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot

Push-Location $RepoRoot
try {
    $SiblingObsDll = Join-Path $RepoRoot "obs-plugin\zerocast-obs.dll"
    $SiblingLocale = Join-Path $RepoRoot "obs-plugin\data\locale\en-US.ini"
    $RepoLocale = Join-Path $RepoRoot "crates\zerocast-obs\data\locale\en-US.ini"

    if (Test-Path $SiblingObsDll) {
        $DllPath = $SiblingObsDll
        $LocalePath = $SiblingLocale
    } else {
        if ($Release) {
            cargo build -p zerocast-obs --release
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build -p zerocast-obs --release failed with exit code $LASTEXITCODE"
            }
            $DllPath = Join-Path $RepoRoot "target\release\zerocast_obs.dll"
        } else {
            cargo build -p zerocast-obs
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build -p zerocast-obs failed with exit code $LASTEXITCODE"
            }
            $DllPath = Join-Path $RepoRoot "target\debug\zerocast_obs.dll"
        }
        $LocalePath = $RepoLocale
    }

    if (-not (Test-Path $DllPath)) {
        throw "Built plugin DLL not found at $DllPath"
    }

    $DestDir = Join-Path $ObsPluginsDir "zerocast-obs\bin\64bit"
    $LocaleDestDir = Join-Path $ObsPluginsDir "zerocast-obs\data\locale"
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    New-Item -ItemType Directory -Force -Path $LocaleDestDir | Out-Null

    $LegacyDll = Join-Path $DestDir "zerocast_obs.dll"
    if (Test-Path $LegacyDll) {
        Remove-Item -Force $LegacyDll -ErrorAction SilentlyContinue
    }

    Copy-Item -Force $DllPath (Join-Path $DestDir "zerocast-obs.dll")
    if (Test-Path $LocalePath) {
        Copy-Item -Force $LocalePath (Join-Path $LocaleDestDir "en-US.ini")
    }

    Write-Host "Installed zerocast-obs.dll + locale data to $ObsPluginsDir\zerocast-obs" -ForegroundColor Green
    Write-Host "Restart OBS Studio and add the 'ZeroCast Screen' source." -ForegroundColor Cyan
} finally {
    Pop-Location
}
