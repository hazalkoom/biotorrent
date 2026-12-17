$ErrorActionPreference = "Stop"

$meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = $meta.packages[0].version
$stage = "dist\biotorrent-$version-windows-x86_64"
$archive = "dist\biotorrent-$version-windows-x86_64.zip"
$installer = "dist\biotorrent-$version-windows-x86_64-setup.exe"

cargo build --release --locked --bin biotorrent

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item "target\release\biotorrent.exe" "$stage\biotorrent.exe"
Copy-Item "README.md" "$stage\README.md"
& "$stage\biotorrent.exe" --print-windows-reg | Out-File -Encoding ascii "$stage\register-handlers.reg"

if (Test-Path $archive) { Remove-Item -Force $archive }
Compress-Archive -Path "$stage\*" -DestinationPath $archive

$iscc = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
if (-not $iscc -and (Test-Path "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe")) {
    $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
}
if ($iscc) {
    & $iscc "/DMyAppVersion=$version" "scripts\installer-windows.iss"
} else {
    Write-Warning "Inno Setup (ISCC.exe) not found; skipping Windows installer build."
}

$hashLines = @()
$zipHash = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
$hashLines += "$zipHash  $(Split-Path -Leaf $archive)"
if (Test-Path $installer) {
    $exeHash = (Get-FileHash -Algorithm SHA256 $installer).Hash.ToLowerInvariant()
    $hashLines += "$exeHash  $(Split-Path -Leaf $installer)"
}
$hashLines | Out-File -Encoding ascii "dist\SHA256SUMS-windows.txt"
Write-Host "Packaged: $archive"
if (Test-Path $installer) { Write-Host "Packaged installer: $installer" }
