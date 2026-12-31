param([Parameter(Mandatory)][string] $Archive)
$ErrorActionPreference = "Stop"

# Exercise the shipped helper from outside an extracted folder with spaces and Unicode.
$folder = New-Item -ItemType Directory -Path "dist\Portable $([char]0x03A9) $([guid]::NewGuid())"
try {
    Expand-Archive -LiteralPath $Archive -DestinationPath $folder.FullName
    $reg = Join-Path $folder.FullName "register-handlers.reg"
    if (Test-Path -LiteralPath $reg) {
        throw "The portable ZIP contains registry entries bound to the build machine."
    }

    $helper = Join-Path $folder.FullName "generate-handlers.ps1"
    $exe = Join-Path $folder.FullName "biotorrent.exe"
    # Native processes update the global exit code. A background launch would leave it stale.
    $global:LASTEXITCODE = 1
    & $helper
    if ($LASTEXITCODE -ne 0) {
        throw "The helper must wait for the GUI executable to exit successfully."
    }

    $expected = '@="\"{0}\" \"%1\""' -f $exe.Replace('\', '\\')
    $lines = Get-Content -LiteralPath $reg -Encoding Unicode
    foreach ($handler in 'BioTorrent.TorrentFile', 'magnet') {
        $key = "[HKEY_CURRENT_USER\Software\Classes\$handler\shell\open\command]"
        $inKey = $false
        $commands = @(foreach ($line in $lines) {
            if ($line -match '^\[') {
                $inKey = $line -eq $key
            } elseif ($inKey -and $line -match '^@=') {
                $line
            }
        })
        if ($commands.Count -ne 1 -or $commands[0] -ne $expected) {
            throw "$key must contain one command quoting the extracted executable and its argument."
        }
    }

    Remove-Item -LiteralPath $exe, $reg
    $failed = $false
    try { & $helper } catch { $failed = $true }
    if (-not $failed -or (Test-Path -LiteralPath $reg)) {
        throw "A missing executable must fail without creating a registry file."
    }
} finally {
    Remove-Item -LiteralPath $folder.FullName -Recurse -Force
}
