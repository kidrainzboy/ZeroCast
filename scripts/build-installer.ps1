param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $RepoRoot "dist"
$PortableDir = Join-Path $DistDir "portable"
$Version = "0.6.2"

Push-Location -LiteralPath $RepoRoot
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
        if (-not (Test-Path -LiteralPath $f)) {
            throw "Missing release artifact: $f"
        }
    }

    [System.IO.Directory]::CreateDirectory($DistDir) | Out-Null
    if (Test-Path -LiteralPath $PortableDir) {
        Remove-Item -Recurse -Force -LiteralPath $PortableDir
    }
    [System.IO.Directory]::CreateDirectory((Join-Path $PortableDir "obs-plugin\data\locale")) | Out-Null
    [System.IO.Directory]::CreateDirectory((Join-Path $PortableDir "scripts")) | Out-Null

    Copy-Item -Force -LiteralPath $AppExe -Destination $PortableDir
    Copy-Item -Force -LiteralPath $DaemonExe -Destination $PortableDir
    Copy-Item -Force -LiteralPath $ObsDll -Destination (Join-Path $PortableDir "obs-plugin\zerocast-obs.dll")
    Copy-Item -Force -LiteralPath (Join-Path $RepoRoot "crates\zerocast-obs\data\locale\en-US.ini") -Destination (Join-Path $PortableDir "obs-plugin\data\locale\en-US.ini")
    Copy-Item -Force -LiteralPath (Join-Path $RepoRoot "README.md") -Destination $PortableDir
    Copy-Item -Force -LiteralPath (Join-Path $RepoRoot "LICENSE") -Destination $PortableDir
    Copy-Item -Force -LiteralPath (Join-Path $RepoRoot "scripts\install-obs-plugin.ps1") -Destination (Join-Path $PortableDir "scripts")

    $ZipPath = Join-Path $DistDir "ZeroCast-$Version-win64-portable.zip"
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -Force -LiteralPath $ZipPath
    }
    Compress-Archive -LiteralPath (Get-ChildItem -LiteralPath $PortableDir | ForEach-Object { $_.FullName }) -DestinationPath $ZipPath -CompressionLevel Optimal

    $IsccCandidates = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $IsccCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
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
        $item = Get-Item -LiteralPath $art
        $hash = (Get-FileHash -LiteralPath $art -Algorithm SHA256).Hash
        $mb = [Math]::Round($item.Length / 1MB, 2)
        Write-Host ("  {0} ({1} MB) SHA256={2}" -f $item.FullName, $mb, $hash) -ForegroundColor Cyan
    }
} finally {
    Pop-Location
}
