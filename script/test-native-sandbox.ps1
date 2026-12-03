#!/usr/bin/env pwsh
# Run the end-to-end checks of the Windows-native sandbox (ADR-F107).
#
# What it does:
#   1. Builds `native-sandbox-test-helper` (the `native-test` feature of the
#      `sandbox` crate) and, with -Cli, the CLI.
#   2. Creates a throw-away work folder under the account's home (outside
#      AppData, which the sandbox hides) holding a fake home, a project and a
#      folder outside every grant.
#   3. Runs the helper with USERPROFILE pointing at the fake home, so that the
#      sandbox hides and protects the fake home's entries. A variable the
#      sandboxed commands must not see (ZED_SECRET_PROBE) is set for it.
#   4. Prints the results as a table and deletes the work folder.
#
# The checks need Windows 11 24H2 or later with current updates. The escape
# probes leave nothing behind (see the helper's documentation). Pass -Online to
# also check a real HTTPS host through the proxy (example.com / example.org).
#
# Usage:
#   ./script/test-native-sandbox.ps1
#   ./script/test-native-sandbox.ps1 -Online
#   ./script/test-native-sandbox.ps1 -Only fs,net
#   ./script/test-native-sandbox.ps1 -Cli      # launch through the real CLI

[CmdletBinding()]
param(
    [switch]$Online,
    [switch]$Cli,
    [string]$Only,
    [switch]$KeepWork
)

$ErrorActionPreference = "Stop"

$repository = Split-Path -Parent $PSScriptRoot
Push-Location $repository
try {
    Write-Host "==> Building native-sandbox-test-helper"
    & cargo build -p sandbox --features native-test --bin native-sandbox-test-helper
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    if ($Cli) {
        Write-Host "==> Building the CLI"
        & cargo build -p cli
        if ($LASTEXITCODE -ne 0) { throw "cargo build -p cli failed" }
    }

    $targetDirectory = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repository "target" }
    $helper = Join-Path $targetDirectory "debug\native-sandbox-test-helper.exe"
    $arguments = @()
    if ($Cli) {
        $cliExecutable = Get-ChildItem (Join-Path $targetDirectory "debug") -Filter "*-cli.exe" | Select-Object -First 1
        if (-not $cliExecutable) { throw "the CLI was not found in $targetDirectory\debug" }
        $arguments += @("--launcher", $cliExecutable.FullName)
    }
    if ($Online) { $arguments += "--online" }
    if ($Only) { $arguments += @("--only", $Only) }

    $work = Join-Path $env:USERPROFILE ("native-sandbox-e2e-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    New-Item -ItemType Directory -Path $work | Out-Null
    $fakeHome = Join-Path $work "home"
    New-Item -ItemType Directory -Path $fakeHome | Out-Null

    $savedProfile = $env:USERPROFILE
    $env:USERPROFILE = $fakeHome
    $env:ZED_SECRET_PROBE = "must-not-reach-the-sandbox"
    try {
        $lines = & $helper --work $work @arguments
        $exitCode = $LASTEXITCODE
    }
    finally {
        $env:USERPROFILE = $savedProfile
        Remove-Item Env:\ZED_SECRET_PROBE -ErrorAction SilentlyContinue
    }

    $results = foreach ($line in $lines) {
        $fields = $line -split "`t"
        if ($fields.Count -ge 5 -and $fields[0] -eq "RESULT") {
            [pscustomobject]@{
                Check    = $fields[1]
                Verdict  = $fields[2]
                Expected = $fields[3]
                Observed = $fields[4]
            }
        }
        else {
            Write-Host $line
        }
    }
    $results | Format-Table -AutoSize -Wrap | Out-String -Width 400 | Write-Host

    if (-not $KeepWork) {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
    else {
        Write-Host "Work folder kept: $work"
    }
    if ($exitCode -ne 0) { throw "native sandbox checks failed (exit $exitCode)" }
    Write-Host "All native sandbox checks passed."
}
finally {
    Pop-Location
}
