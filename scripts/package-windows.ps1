$ErrorActionPreference = "Stop"

# A failed rerun must not leave a checksum manifest that looks current.
$manifest = "dist\SHA256SUMS-windows.txt"
if (Test-Path -LiteralPath $manifest -PathType Leaf) { Remove-Item -LiteralPath $manifest -Force }

$metadata = cargo metadata --no-deps --format-version 1
if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed with exit code $LASTEXITCODE" }
$meta = $metadata | ConvertFrom-Json
if (-not $meta.packages -or [string]::IsNullOrWhiteSpace($meta.packages[0].version)) {
    throw "cargo metadata did not report a package version"
}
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
if ((Get-Item -LiteralPath "$stage\biotorrent.exe").Length -le 0) {
    throw "cargo build produced an empty biotorrent.exe"
}
Copy-Item "README.md" "$stage\README.md"
Copy-Item "scripts\generate-handlers.ps1" "$stage\generate-handlers.ps1"
if (Test-Path -LiteralPath "browser-extension" -PathType Container) {
    New-Item -ItemType Directory -Force -Path "$stage\browser-extension-chromium" | Out-Null
    New-Item -ItemType Directory -Force -Path "$stage\browser-extension-firefox" | Out-Null
    Copy-Item -Recurse "browser-extension\src" "$stage\browser-extension-chromium\src"
    Copy-Item -Recurse "browser-extension\icons" "$stage\browser-extension-chromium\icons"
    Copy-Item "browser-extension\manifest.chromium.json" "$stage\browser-extension-chromium\manifest.json"
    Copy-Item -Recurse "browser-extension\src" "$stage\browser-extension-firefox\src"
    Copy-Item -Recurse "browser-extension\icons" "$stage\browser-extension-firefox\icons"
    Copy-Item "browser-extension\manifest.firefox.json" "$stage\browser-extension-firefox\manifest.json"
    Copy-Item "browser-extension\README.md" "$stage\browser-extension-README.md"
    Copy-Item "browser-extension\PRIVACY.md" "$stage\browser-extension-PRIVACY.md"
}

if (Test-Path $archive) { Remove-Item -Force $archive }
Compress-Archive -Path "$stage\*" -DestinationPath $archive
& "$PSScriptRoot\test-portable-windows.ps1" -Archive $archive

# The release workflow also uploads matching installers by filename when ISCC is absent.
if (Test-Path -LiteralPath $installer -PathType Leaf) { Remove-Item -LiteralPath $installer -Force }
$iscc = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
if (-not $iscc -and (Test-Path "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe")) {
    $iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
}
if ($iscc) {
    & $iscc "/DMyAppVersion=$version" "scripts\installer-windows.iss"
    if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path -LiteralPath $installer -PathType Leaf) -or (Get-Item -LiteralPath $installer).Length -le 0) {
        throw "ISCC.exe did not produce a nonempty installer at $installer"
    }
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
if ($iscc) {
    $exeSizeMiB = [Math]::Round((Get-Item $installer).Length / 1MB, 2)
    if ($exeSizeMiB -gt 5.77) {
        throw "FAIL [size]: $installer is $exeSizeMiB MiB (budget <= 5.77 MiB)"
    }
    Write-Host "PASS [size]: $installer is $exeSizeMiB MiB (budget <= 5.77 MiB)"
    $exeHash = (Get-FileHash -Algorithm SHA256 $installer).Hash.ToLowerInvariant()
    $hashLines += "$exeHash  $(Split-Path -Leaf $installer)"
}
$hashLines | Out-File -Encoding ascii $manifest
Write-Host "Packaged: $archive"
if ($iscc) { Write-Host "Packaged installer: $installer" }
