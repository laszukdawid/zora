<#
.SYNOPSIS
  Uninstalls Zora for the current Windows user.

.DESCRIPTION
  Stops and unregisters the \Zora\Zora scheduled task and removes the binaries installed in
  %LOCALAPPDATA%\Zora\bin. Keeps config (%APPDATA%\Zora) and local data/models (%LOCALAPPDATA%\Zora)
  unless -Purge is passed.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File packaging\windows\uninstall.ps1
  powershell -ExecutionPolicy Bypass -File packaging\windows\uninstall.ps1 -Purge
#>
param(
    [switch]$Purge   # also remove config (%APPDATA%\Zora) and local data/models (%LOCALAPPDATA%\Zora)
)
$ErrorActionPreference = "Stop"

$localRoot = Join-Path $env:LOCALAPPDATA "Zora"
$binDir = Join-Path $localRoot "bin"
$configDir = Join-Path $env:APPDATA "Zora"

$conhost = Join-Path $env:SystemRoot "System32\conhost.exe"
$expectedArgs = "--headless `"$(Join-Path $binDir 'zorad.exe')`" run"

$existing = Get-ScheduledTask -TaskPath "\Zora\" -TaskName "Zora" -ErrorAction SilentlyContinue
if ($existing) {
    $actions = @($existing.Actions)
    if ($actions.Count -eq 1 -and $actions[0].Execute -eq $conhost -and $actions[0].Arguments -eq $expectedArgs) {
        Stop-ScheduledTask -TaskPath "\Zora\" -TaskName "Zora" -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskPath "\Zora\" -TaskName "Zora" -Confirm:$false
        Write-Host "removed scheduled task \Zora\Zora"
    } else {
        Write-Warning "kept scheduled task \Zora\Zora because it does not point to this install"
    }
}

# Stop any Zora processes running from $binDir so the binaries can be deleted cleanly.
foreach ($procName in "zorad", "zora-listen", "zora-win-dictation", "zora-tray") {
    Get-Process -Name $procName -ErrorAction SilentlyContinue | ForEach-Object {
        try {
            if ($_.Path -and $_.Path.StartsWith($binDir, [System.StringComparison]::OrdinalIgnoreCase)) {
                Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
            }
        } catch {
            # Ignore processes whose path cannot be inspected.
        }
    }
}

if (Test-Path -LiteralPath $binDir) {
    Remove-Item -Recurse -Force -LiteralPath $binDir
    Write-Host "removed $binDir"
}

if ($Purge) {
    foreach ($dir in $configDir, $localRoot) {
        if (Test-Path -LiteralPath $dir) {
            Remove-Item -Recurse -Force -LiteralPath $dir
            Write-Host "removed $dir"
        }
    }
} else {
    $kept = @()
    foreach ($dir in $configDir, $localRoot) {
        if (Test-Path -LiteralPath $dir) {
            $kept += $dir
        }
    }
    if ($kept.Count -gt 0) {
        Write-Host "kept user data (re-run with -Purge to remove):"
        foreach ($dir in $kept) {
            Write-Host "  $dir"
        }
    }
}
