$ErrorActionPreference = "Stop"

Write-Host "Your PATH entries:"
$env:Path -split ";" | ForEach-Object { Write-Host "  $_" }

$needAddWorkspace = $false
if ($args -notcontains "-p" -and $args -notcontains "--package")
{
    $needAddWorkspace = $true
}

# https://stackoverflow.com/questions/41324882/how-to-run-a-powershell-script-with-verbose-output/70020655#70020655
# Set-PSDebug -Trace 2

if ($env:CARGO)
{
    $Cargo = $env:CARGO
} elseif (Get-Command "cargo" -ErrorAction SilentlyContinue)
{
    $Cargo = "cargo"
} else
{
    Write-Error "Could not find cargo in path." -ErrorAction Stop
}

if ($needAddWorkspace)
{
    & $Cargo clippy @args --workspace --release --all-targets --all-features -- --deny warnings
    if ($LASTEXITCODE -ne 0)
    {
        exit $LASTEXITCODE
    }

    # gpui is a workspace of its own, so `--workspace` above does not lint it.
    Push-Location (Join-Path $PSScriptRoot "..\third_party\gpui")
    try
    {
        & $Cargo clippy @args --workspace --release --all-targets --all-features --locked -- --deny warnings
    } finally
    {
        Pop-Location
    }
} else
{
    & $Cargo clippy @args --release --all-targets --all-features -- --deny warnings
}

# A failing native command does not make the script itself fail.
exit $LASTEXITCODE
