$ErrorActionPreference = "Stop"

$meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = $meta.packages[0].version
$stage = "dist\biotorrent-$version-windows-x86_64"
$archive = "dist\biotorrent-$version-windows-x86_64.zip"
$installer = "dist\biotorrent-$version-windows-x86_64-setup.exe"

# Cargo reports the actual path even with a custom target directory or target triple.
$executable = $null
$artifactCount = 0
$previousEncoding = [Console]::OutputEncoding
try {
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
    cargo build --release --locked --bin biotorrent --message-format=json-render-diagnostics | ForEach-Object {
        $message = ConvertFrom-Json -InputObject $_
        if ($message.reason -ceq "compiler-artifact" -and $message.target.name -ceq "biotorrent" -and
            $message.target.kind -ccontains "bin" -and $message.executable) {
            $artifactCount++
            $executable = $message.executable
        }
    }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
} finally {
    [Console]::OutputEncoding = $previousEncoding
}
if (-not $executable) { throw "Cargo did not report a biotorrent executable" }
if ($artifactCount -gt 1) { throw "Cargo reported multiple biotorrent executables" }
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {
    throw "Missing biotorrent executable reported by Cargo: $executable"
}
if ((Get-Item -LiteralPath $executable).Length -eq 0) {
    throw "Empty biotorrent executable reported by Cargo: $executable"
}

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item -LiteralPath $executable -Destination "$stage\biotorrent.exe"
Copy-Item "README.md" "$stage\README.md"
& "$stage\biotorrent.exe" --print-windows-reg | Out-File -Encoding ascii "$stage\register-handlers.reg"
if ((Get-Item "$stage\register-handlers.reg").Length -le 0) {
    throw "FAIL: biotorrent.exe --print-windows-reg produced empty output"
}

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

$zipSizeMiB = [Math]::Round((Get-Item $archive).Length / 1MB, 2)
if ($zipSizeMiB -gt 5.27) {
    throw "FAIL [size]: $archive is $zipSizeMiB MiB (budget <= 5.27 MiB)"
}
Write-Host "PASS [size]: $archive is $zipSizeMiB MiB (budget <= 5.27 MiB)"

$hashLines = @()
$zipHash = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
$hashLines += "$zipHash  $(Split-Path -Leaf $archive)"
if (Test-Path $installer) {
    $exeSizeMiB = [Math]::Round((Get-Item $installer).Length / 1MB, 2)
    if ($exeSizeMiB -gt 5.77) {
        throw "FAIL [size]: $installer is $exeSizeMiB MiB (budget <= 5.77 MiB)"
    }
    Write-Host "PASS [size]: $installer is $exeSizeMiB MiB (budget <= 5.77 MiB)"
    $exeHash = (Get-FileHash -Algorithm SHA256 $installer).Hash.ToLowerInvariant()
    $hashLines += "$exeHash  $(Split-Path -Leaf $installer)"
}
$hashLines | Out-File -Encoding ascii "dist\SHA256SUMS-windows.txt"
Write-Host "Packaged: $archive"
if (Test-Path $installer) { Write-Host "Packaged installer: $installer" }
