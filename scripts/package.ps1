# 打 Windows 发行包（zip）
#
# 用法: pwsh ./scripts/package.ps1 -Version 1.6.12 -Platform windows-x86_64 -Target x86_64-pc-windows-msvc
# 产物: <OutDir>\muse2api-<version>-<platform>.zip
#       （压缩包内顶层目录为 muse2api-<version>-<platform>\）
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Platform,
    [Parameter(Mandatory = $true)][string]$Target,
    [string]$OutDir = "dist-assets"
)

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
$name = "muse2api-$Version-$Platform"

$bin = Join-Path $root "target\$Target\release\muse2api.exe"
if (-not (Test-Path $bin)) {
    $alt = Join-Path $root "target\release\muse2api.exe"
    if (Test-Path $alt) { $bin = $alt }
}
if (-not (Test-Path $bin)) {
    throw "找不到二进制: target\$Target\release\muse2api.exe（先 cargo build --release --target ${Target}）"
}

$tmpBase = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$stage = Join-Path $tmpBase ("muse2api-pkg-" + [Guid]::NewGuid().ToString("N"))
$pkg = Join-Path $stage $name

try {
    New-Item -ItemType Directory -Path (Join-Path $pkg "data"), (Join-Path $pkg "logs") -Force | Out-Null

    Copy-Item $bin (Join-Path $pkg "muse2api.exe")
    Copy-Item (Join-Path $root ".env.example") (Join-Path $pkg ".env.example")
    Copy-Item (Join-Path $root "admin.html") (Join-Path $pkg "admin.html")
    Copy-Item (Join-Path $root "packaging/INSTALL.md") (Join-Path $pkg "README.md")
    Copy-Item (Join-Path $root "packaging/windows/start.bat") (Join-Path $pkg "start.bat")
    Copy-Item (Join-Path $root "packaging/windows/stop.bat") (Join-Path $pkg "stop.bat")
    Set-Content -Path (Join-Path $pkg "VERSION") -Value $Version -NoNewline -Encoding utf8
    New-Item -ItemType File -Path (Join-Path $pkg "data/.gitkeep"), (Join-Path $pkg "logs/.gitkeep") -Force | Out-Null

    $outAbs = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $root $OutDir }
    New-Item -ItemType Directory -Path $outAbs -Force | Out-Null
    $zip = Join-Path $outAbs "$name.zip"
    if (Test-Path $zip) { Remove-Item $zip -Force }

    Compress-Archive -LiteralPath $pkg -DestinationPath $zip -CompressionLevel Optimal
    $sizeMB = [math]::Round((Get-Item $zip).Length / 1MB, 2)
    Write-Host "已生成: $zip ($sizeMB MB)"
    Get-ChildItem -Path $pkg -Recurse | ForEach-Object {
        Write-Host ("  " + $_.FullName.Substring($pkg.Length).TrimStart('\'))
    }
}
finally {
    if (Test-Path $stage) { Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue }
}
