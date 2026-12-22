# Installs Jumelle for this Windows user, or upgrades it: copies the programs next to this
# script to %LOCALAPPDATA%\Programs\Jumelle and adds that folder to the user's PATH. No
# administrator rights. Run it from the unzipped release:
#   powershell -ExecutionPolicy Bypass -File install.ps1
param([string]$To = (Join-Path $env:LOCALAPPDATA 'Programs\Jumelle'), [switch]$NoPath)
$ErrorActionPreference = 'Stop'

$files = 'jumelle.exe', 'jumelle-background.exe', 'jumelle-peer'
foreach ($f in $files) {
    if (-not (Test-Path (Join-Path $PSScriptRoot $f))) { throw "$f is not next to install.ps1: unzip the whole release" }
}
$exe = Join-Path $To 'jumelle.exe'

# Windows does not replace the file of a running program: stop the daemon first, after its
# final flush, and start it again below.
$restart = $false
if (Test-Path $exe) {
    & $exe daemon status | Out-Null
    if ($LASTEXITCODE -ne 1) {
        & $exe daemon stop
        $restart = $true
    }
}
New-Item -ItemType Directory -Force $To | Out-Null
foreach ($f in $files) { Copy-Item -Force (Join-Path $PSScriptRoot $f) (Join-Path $To $f) }

if (-not $NoPath) {
    # Read and written unexpanded: %VARIABLES% of other entries stay as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    $path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    if (($path -split ';' | ForEach-Object { $_.TrimEnd('\') }) -notcontains $To.TrimEnd('\')) {
        $key.SetValue('Path', ($path.TrimEnd(';') + ';' + $To).TrimStart(';'), 'ExpandString')
        # Tells running programs (Explorer) that the environment changed.
        [Environment]::SetEnvironmentVariable('JUMELLE_INSTALL', $null, 'User')
        Write-Host "added $To to your PATH: open a new terminal"
    }
    $key.Close()
}
if ($restart) { & $exe daemon start }
Write-Host "$(& $exe --version) is installed. In a project folder: jumelle up"
