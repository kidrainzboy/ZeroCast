param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $RepoRoot "dist"
$PortableDir = Join-Path $DistDir "portable"
$Version = "0.3.2"

Push-Location $RepoRoot
try {
    if (-not $SkipBuild) {
        Write-Host "Building ZeroCast release binaries..." -ForegroundColor Cyan
        cargo build --release -p zerocast-app -p zerocast-daemon -p zerocast-obs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    }

    $AppExe = Join-Path $RepoRoot "target\release\zerocast.exe"
    $DaemonExe = Join-Path $RepoRoot "target\release\zerocast-daemon.exe"
    $ObsDll = Join-Path $RepoRoot "target\release\zerocast_obs.dll"

    foreach ($f in @($AppExe, $DaemonExe, $ObsDll)) {
        if (-not (Test-Path $f)) {
            throw "Missing release artifact: $f"
        }
    }

    New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
    if (Test-Path $PortableDir) {
        Remove-Item -Recurse -Force $PortableDir
    }
    New-Item -ItemType Directory -Force -Path (Join-Path $PortableDir "obs-plugin\data\locale") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $PortableDir "scripts") | Out-Null

    Copy-Item -Force $AppExe $PortableDir
    Copy-Item -Force $DaemonExe $PortableDir
    Copy-Item -Force $ObsDll (Join-Path $PortableDir "obs-plugin\zerocast-obs.dll")
    Copy-Item -Force (Join-Path $RepoRoot "crates\zerocast-obs\data\locale\en-US.ini") (Join-Path $PortableDir "obs-plugin\data\locale\en-US.ini")
    Copy-Item -Force (Join-Path $RepoRoot "README.md") $PortableDir
    Copy-Item -Force (Join-Path $RepoRoot "scripts\install-obs-plugin.ps1") (Join-Path $PortableDir "scripts")

    $ZipPath = Join-Path $DistDir "ZeroCast-$Version-win64-portable.zip"
    if (Test-Path $ZipPath) {
        Remove-Item -Force $ZipPath
    }
    Compress-Archive -Path "$PortableDir\*" -DestinationPath $ZipPath -CompressionLevel Optimal

    $IsccCandidates = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $IsccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $Iscc) {
        $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if ($cmd) { $Iscc = $cmd.Source }
    }
    if (-not $Iscc) {
        throw "Inno Setup 6 (ISCC.exe) not found. Install JRSoftware.InnoSetup."
    }

    $IssFile = Join-Path $RepoRoot "installer\zerocast.iss"
    Write-Host "Compiling Windows installer with $Iscc..." -ForegroundColor Cyan
    & $Iscc $IssFile
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE"
    }

    $SetupExe = Join-Path $DistDir "ZeroCast-Setup-$Version-x64.exe"
    Write-Host "`nArtifacts created:" -ForegroundColor Green
    foreach ($art in @($SetupExe, $ZipPath)) {
        $item = Get-Item $art
        $hash = (Get-FileHash $art -Algorithm SHA256).Hash
        $mb = [Math]::Round($item.Length / 1MB, 2)
        Write-Host ("  {0} ({1} MB) SHA256={2}" -f $item.FullName, $mb, $hash) -ForegroundColor Cyan
    }
} finally {
    Pop-Location
}
