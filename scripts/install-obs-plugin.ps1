param(
    [switch]$Release,
    [string]$ObsPluginsDir = "$env:ProgramData\obs-studio\plugins"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot

Push-Location -LiteralPath $RepoRoot
try {
    $SiblingObsDll = Join-Path $RepoRoot "obs-plugin\zerocast-obs.dll"
    $SiblingLocale = Join-Path $RepoRoot "obs-plugin\data\locale\en-US.ini"
    $RepoLocale = Join-Path $RepoRoot "crates\zerocast-obs\data\locale\en-US.ini"

    if (Test-Path -LiteralPath $SiblingObsDll) {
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

    if (-not (Test-Path -LiteralPath $DllPath)) {
        throw "Built plugin DLL not found at $DllPath"
    }

    $DestDir = Join-Path $ObsPluginsDir "zerocast-obs\bin\64bit"
    $LocaleDestDir = Join-Path $ObsPluginsDir "zerocast-obs\data\locale"
    [System.IO.Directory]::CreateDirectory($DestDir) | Out-Null
    [System.IO.Directory]::CreateDirectory($LocaleDestDir) | Out-Null

    $LegacyDll = Join-Path $DestDir "zerocast_obs.dll"
    if (Test-Path -LiteralPath $LegacyDll) {
        Remove-Item -Force -LiteralPath $LegacyDll -ErrorAction SilentlyContinue
    }

    Copy-Item -Force -LiteralPath $DllPath -Destination (Join-Path $DestDir "zerocast-obs.dll")
    if (Test-Path -LiteralPath $LocalePath) {
        Copy-Item -Force -LiteralPath $LocalePath -Destination (Join-Path $LocaleDestDir "en-US.ini")
    }

    Write-Host "Installed zerocast-obs.dll + locale data to $ObsPluginsDir\zerocast-obs" -ForegroundColor Green
    Write-Host "Restart OBS Studio and add the 'ZeroCast Screen' source." -ForegroundColor Cyan
} finally {
    Pop-Location
}
