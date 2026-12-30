$ErrorActionPreference = "Stop"

# Rust writes UTF-8 to the pipe, even on Windows with a legacy console code page.
$previousEncoding = [Console]::OutputEncoding
try {
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
    $exe = Join-Path $PSScriptRoot "biotorrent.exe"
    # Keep the GUI-subsystem executable in a pipeline so PowerShell waits for its output.
    $lines = @(& $exe --print-windows-reg | ForEach-Object { $_ })
    if ($LASTEXITCODE -ne 0 -or $lines[0] -ne "Windows Registry Editor Version 5.00") {
        throw "BioTorrent failed to generate registry entries."
    }
} finally {
    [Console]::OutputEncoding = $previousEncoding
}

$reg = Join-Path $PSScriptRoot "register-handlers.reg"
$lines | Set-Content -LiteralPath $reg -Encoding Unicode
Write-Host "Review $reg before importing it. No registry changes were made."
