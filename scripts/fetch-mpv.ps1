# Download the x64 libmpv development archive and verify it before extraction.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$sevenZip = @("$env:ProgramFiles\7-Zip\7z.exe", (Get-Command 7z.exe -ErrorAction SilentlyContinue).Source) |
    Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -First 1
if (-not $sevenZip) { throw '7-Zip not found' }
$release = Invoke-RestMethod 'https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest'
$asset = $release.assets | Where-Object { $_.name -match '^mpv-dev-x86_64-\d.*\.7z$' } | Select-Object -First 1
if (-not $asset) { throw 'No x64 development archive in the latest release' }
if ($asset.digest -notmatch '^sha256:[a-f0-9]{64}$') { throw 'Missing or invalid archive digest' }
$archive = New-TemporaryFile
$stage = Join-Path $archive.DirectoryName ([guid]::NewGuid().ToString())
$dll = Join-Path $stage 'libmpv-2.dll'
try {
    New-Item -ItemType Directory -Path $stage | Out-Null
    Write-Host "Downloading $($asset.name)"
    Invoke-WebRequest $asset.browser_download_url -OutFile $archive.FullName
    $hash = (Get-FileHash -LiteralPath $archive.FullName -Algorithm SHA256).Hash
    if ("sha256:$hash" -ne $asset.digest) { throw 'Archive checksum mismatch' }
    & $sevenZip e -t7z -y $archive.FullName "-o$stage" libmpv-2.dll | Out-Null
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $dll -PathType Leaf)) {
        throw 'Failed to extract libmpv-2.dll'
    }
    $dest = Join-Path $root 'vendor/mpv'
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    Copy-Item -LiteralPath $dll -Destination $dest -Force
    Write-Host 'vendor/mpv/libmpv-2.dll ready'
} finally {
    Remove-Item -LiteralPath $archive.FullName -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $dll -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $stage) { [IO.Directory]::Delete($stage) }
}
