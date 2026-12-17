$ErrorActionPreference = "Stop"

$meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = $meta.packages[0].version
$stage = "dist\rustorrent-$version-windows-x86_64"
$archive = "dist\rustorrent-$version-windows-x86_64.zip"

cargo build --release --locked

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item "target\release\rustorrent.exe" "$stage\rustorrent.exe"
Copy-Item "README.md" "$stage\README.md"
& "$stage\rustorrent.exe" --print-windows-reg | Out-File -Encoding ascii "$stage\register-handlers.reg"

if (Test-Path $archive) { Remove-Item -Force $archive }
Compress-Archive -Path "$stage\*" -DestinationPath $archive
$hash = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
"$hash  $(Split-Path -Leaf $archive)" | Out-File -Encoding ascii "dist\SHA256SUMS-windows.txt"
Write-Host "Packaged: $archive"
