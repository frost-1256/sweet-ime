<#
.SYNOPSIS
  Installs Sweet IME from dist\ into Program Files and registers the TSF
  text service (64-bit and 32-bit). Must run elevated.

.PARAMETER AddToLanguageList
  Also add Sweet IME to the current user's Japanese keyboard list.
#>
param(
    [string]$Source = "$PSScriptRoot\..\dist",
    [string]$Target = (Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'SweetIME'),
    [switch]$AddToLanguageList
)
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'install.ps1 must be run as Administrator'
}
$Source = (Resolve-Path -LiteralPath $Source).Path
$sys32 = [Environment]::GetFolderPath('System')
$sysWow = [Environment]::GetFolderPath('SystemX86')
$programData = [Environment]::GetFolderPath('CommonApplicationData')

if (Test-Path -LiteralPath $Target) {
    $targetItem = Get-Item -LiteralPath $Target -Force
    if ($targetItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Target directory cannot be a reparse point: $Target"
    }
} else {
    New-Item -ItemType Directory -Force $Target | Out-Null
}

# Stop running cores before replacing binaries or the dictionary (never spawn
# per-user core commands elevated; taskkill releases open DLL/dict handles).
$taskkill = Join-Path $sys32 'taskkill.exe'
foreach ($procName in 'sweet-core-broker.exe', 'sweet-core-server.exe') {
    & $taskkill /F /IM $procName 2>$null | Out-Null
}
Start-Sleep -Milliseconds 300

foreach ($arch in 'x64', 'x86') {
    $archDir = Join-Path $Target $arch
    New-Item -ItemType Directory -Force $archDir | Out-Null
    # The entry DLL and the core; core.txt last, since running applications
    # switch to the core it names.
    $files = Get-ChildItem -LiteralPath (Join-Path $Source $arch) -File | Sort-Object { $_.Name -eq 'core.txt' }
    foreach ($f in $files) {
        $dst = Join-Path $archDir $f.Name
        if (Test-Path -LiteralPath $dst) {
            $old = "$dst.$([DateTime]::Now.ToString('yyyyMMddHHmmss')).old"
            Move-Item -LiteralPath $dst -Destination $old
        }
        Copy-Item -LiteralPath $f.FullName -Destination $dst
    }
    $current = (Get-Content -LiteralPath (Join-Path $archDir 'core.txt') -Raw).Trim()
    Get-ChildItem -LiteralPath $archDir -Filter 'sweet_tsf_core-*.dll' | Where-Object Name -NE $current |
        ForEach-Object { try { Remove-Item -LiteralPath $_.FullName -ErrorAction Stop } catch { } }
}
foreach ($f in 'system.dict', 'sweet-settings.exe', 'sweet-server.exe', 'sweet-core-server.exe', 'sweet-core-broker.exe', 'core-mode.txt', 'get-zenz.ps1', 'tools\sweet-zenz-pack.exe') {
    $srcFile = Join-Path $Source $f
    if (Test-Path -LiteralPath $srcFile) {
        $dst = Join-Path $Target $f
        New-Item -ItemType Directory -Force (Split-Path -Parent $dst) | Out-Null
        if (Test-Path -LiteralPath $dst) {
            $old = "$dst.$([DateTime]::Now.ToString('yyyyMMddHHmmss')).old"
            Move-Item -LiteralPath $dst -Destination $old
        }
        Copy-Item -LiteralPath $srcFile -Destination $dst
    }
}
$srcLicenses = Join-Path $Source 'licenses'
$dstLicenses = Join-Path $Target 'licenses'
New-Item -ItemType Directory -Force $dstLicenses | Out-Null
Copy-Item -LiteralPath (Join-Path $srcLicenses '*') -Destination $dstLicenses -Recurse -Force
# Remove stale copies that are no longer in use.
Get-ChildItem -LiteralPath $Target -Recurse -Filter '*.old' | ForEach-Object {
    try { Remove-Item -LiteralPath $_.FullName -ErrorAction Stop } catch { }
}
& (Join-Path $sys32 'icacls.exe') $Target /grant '*S-1-15-2-1:(OI)(CI)RX' /T /C /L /Q | Out-Null

& (Join-Path $sys32 'regsvr32.exe') /s (Join-Path $Target 'x64\sweet_tsf.dll')
if ($LASTEXITCODE) { throw "regsvr32 (x64) failed: $LASTEXITCODE" }
& (Join-Path $sysWow 'regsvr32.exe') /s (Join-Path $Target 'x86\sweet_tsf.dll')
if ($LASTEXITCODE) { throw "regsvr32 (x86) failed: $LASTEXITCODE" }

if ($AddToLanguageList) {
    $tip = '0411:{7E1D3C2A-5B8F-4C1E-9A3D-2F6B8C4E1A01}{7E1D3C2A-5B8F-4C1E-9A3D-2F6B8C4E1A02}'
    $list = Get-WinUserLanguageList
    $ja = $list | Where-Object LanguageTag -eq 'ja'
    if (-not $ja) {
        $list.Add('ja')
        $ja = $list | Where-Object LanguageTag -eq 'ja'
    }
    if (-not ($ja.InputMethodTips -contains $tip)) {
        $ja.InputMethodTips.Add($tip)
        Set-WinUserLanguageList $list -Force
    }
}
# Start menu shortcut to the settings app (all users). This file is saved
# as UTF-8 with BOM so Windows PowerShell 5.1 reads the name correctly.
# WScript.Shell saves through the ANSI code page, so save under an ASCII
# name and rename (Unicode-safe) afterwards.
$programs = Join-Path $programData 'Microsoft\Windows\Start Menu\Programs'
$lnk = Join-Path $programs 'Sweet IME の設定.lnk'
$tmp = Join-Path $programs 'SweetIME-settings.lnk'
$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($tmp)
$shortcut.TargetPath = Join-Path $Target 'sweet-settings.exe'
$shortcut.WorkingDirectory = $Target
$shortcut.Save()
Move-Item -LiteralPath $tmp -Destination $lnk -Force

Write-Host "Sweet IME installed to $Target"
Write-Host "Settings (including the optional AI model download): Start menu > Sweet IME の設定"
