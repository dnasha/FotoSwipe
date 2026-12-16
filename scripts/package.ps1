# Builds a portable folder: dist/FotoSwipe/{FotoSwipe.exe, libmpv-2.dll}
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw 'build failed' }
    $out = Join-Path $root 'dist/FotoSwipe'
    New-Item -ItemType Directory -Force $out | Out-Null
    Copy-Item target/release/fotoswipe.exe (Join-Path $out 'FotoSwipe.exe') -Force
    Copy-Item vendor/mpv/libmpv-2.dll $out -Force
    Write-Host "Portable build: $out"
} finally { Pop-Location }
