<#
.SYNOPSIS
  Unregisters Sweet IME and removes it from the user's language list.
  Files in Program Files are removed when not in use. Must run elevated.
#>
param([string]$Target = (Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'SweetIME'))
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'uninstall.ps1 must be run as Administrator'
}
$sys32 = [Environment]::GetFolderPath('System')
$sysWow = [Environment]::GetFolderPath('SystemX86')
$programData = [Environment]::GetFolderPath('CommonApplicationData')

if (Test-Path -LiteralPath $Target) {
    $targetItem = Get-Item -LiteralPath $Target -Force
    if ($targetItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Target directory cannot be a reparse point: $Target"
    }
}

$tip = '0411:{7E1D3C2A-5B8F-4C1E-9A3D-2F6B8C4E1A01}{7E1D3C2A-5B8F-4C1E-9A3D-2F6B8C4E1A02}'
$list = Get-WinUserLanguageList
foreach ($l in $list) {
    if ($l.InputMethodTips -contains $tip) { [void]$l.InputMethodTips.Remove($tip) }
}
Set-WinUserLanguageList $list -Force
$x64Dll = Join-Path $Target 'x64\sweet_tsf.dll'
if (Test-Path -LiteralPath $x64Dll) {
    & (Join-Path $sys32 'regsvr32.exe') /s /u $x64Dll
}
$x86Dll = Join-Path $Target 'x86\sweet_tsf.dll'
if (Test-Path -LiteralPath $x86Dll) {
    & (Join-Path $sysWow 'regsvr32.exe') /s /u $x86Dll
}
$taskkill = Join-Path $sys32 'taskkill.exe'
foreach ($procName in 'sweet-core-broker.exe', 'sweet-core-server.exe') {
    & $taskkill /F /IM $procName 2>$null | Out-Null
}
Start-Sleep -Milliseconds 300

$lnk = Join-Path $programData 'Microsoft\Windows\Start Menu\Programs\Sweet IME の設定.lnk'
Remove-Item -LiteralPath $lnk -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath $Target) {
    try {
        Remove-Item -LiteralPath $Target -Recurse -Force -ErrorAction Stop
    } catch {
        Write-Warning "Some files are still in use; they can be deleted after sign-out: $Target"
    }
}
Write-Host 'Sweet IME uninstalled'
