<#
.SYNOPSIS
Installs, updates and uninstalls Sweet IME unattended, as winget does, and
checks the exit codes and what each run leaves behind.

.DESCRIPTION
This changes the machine: run it from an administrator shell on a disposable
machine such as a CI runner or Windows Sandbox.
#>
param(
    [string]$Setup = 'out/SweetIME-Setup.exe',
    [string]$LogDir = $env:TEMP,
    [int]$TimeoutSeconds = 600
)

$ErrorActionPreference = 'Stop'
$Setup = (Resolve-Path -LiteralPath $Setup).Path
$target = Join-Path $env:ProgramFiles 'SweetIME'
$arpKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\SweetIME'
$clsidKey = 'HKLM:\SOFTWARE\Classes\CLSID\{7E1D3C2A-5B8F-4C1E-9A3D-2F6B8C4E1A01}'
# The Start menu shortcut, matched by pattern to keep this file ASCII.
$shortcuts = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\Sweet IME*.lnk'
$version = (Select-String -Path (Join-Path $PSScriptRoot '../Cargo.toml') -Pattern '^version = "(.+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value

function Invoke-Setup([string]$Exe, [string[]]$Arguments, [string]$Name) {
    $log = Join-Path $LogDir "sweet-setup-$Name.log"
    Remove-Item -LiteralPath $log -ErrorAction SilentlyContinue
    $all = $Arguments + @('--log', "`"$log`"")
    Write-Host "> $Exe $($all -join ' ')"
    $p = Start-Process -FilePath $Exe -ArgumentList $all -PassThru
    if (-not $p.WaitForExit($TimeoutSeconds * 1000)) {
        $p | Stop-Process -Force
        throw "$Name did not finish within $TimeoutSeconds seconds (it may be waiting for input)"
    }
    if (Test-Path -LiteralPath $log) {
        Get-Content -LiteralPath $log | ForEach-Object { Write-Host "  $_" }
    } else {
        throw "$Name wrote no log at $log"
    }
    if ($p.ExitCode -ne 0) {
        throw "$Name exited with $($p.ExitCode)"
    }
    if (-not (Select-String -LiteralPath $log -Pattern '^\[result\] success' -Quiet)) {
        throw "$Name did not log a successful result"
    }
}

function Assert-Installed([string]$Name) {
    foreach ($file in 'x64\sweet_tsf.dll', 'x86\sweet_tsf.dll', 'sweet-settings.exe', 'uninstall.exe', 'system.dict') {
        if (-not (Test-Path -LiteralPath (Join-Path $target $file))) {
            throw "${Name}: $file is missing"
        }
    }
    $arp = Get-ItemProperty -LiteralPath $arpKey
    if ($arp.DisplayVersion -ne $version) {
        throw "${Name}: DisplayVersion is '$($arp.DisplayVersion)', expected '$version'"
    }
    if ($arp.QuietUninstallString -ne "`"$target\uninstall.exe`" --uninstall --silent") {
        throw "${Name}: unexpected QuietUninstallString '$($arp.QuietUninstallString)'"
    }
    if (-not (Test-Path -LiteralPath $clsidKey)) {
        throw "${Name}: the text service is not registered"
    }
    if (-not (Test-Path -Path $shortcuts)) {
        throw "${Name}: the Start menu shortcut is missing"
    }
}

Write-Host "Sweet IME $version"

# 1. Fresh install with no window (winget --silent).
Invoke-Setup $Setup @('--silent') 'silent-install'
Assert-Installed 'silent install'

# 2. Install over it with progress only (winget's default mode), as an upgrade.
Invoke-Setup $Setup @('--passive') 'passive-upgrade'
Assert-Installed 'passive upgrade'

# 3. Uninstall with the registered quiet command, as `winget uninstall` does.
$quiet = (Get-ItemProperty -LiteralPath $arpKey).QuietUninstallString
if ($quiet -notmatch '^"([^"]+)"\s*(.*)$') {
    throw "cannot parse QuietUninstallString '$quiet'"
}
Invoke-Setup $Matches[1] ($Matches[2] -split '\s+') 'silent-uninstall'
foreach ($left in $arpKey, $clsidKey) {
    if (Test-Path -LiteralPath $left) {
        throw "uninstall left $left behind"
    }
}
if (Test-Path -Path $shortcuts) {
    throw 'uninstall left the Start menu shortcut behind'
}
# Files in use (uninstall.exe itself, DLLs loaded in running apps) go at the
# next restart; everything else must be gone now.
$pending = @((Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations -ErrorAction SilentlyContinue).PendingFileRenameOperations) |
    Where-Object { $_ } | ForEach-Object { $_ -replace '^\\\?\?\\', '' }
$left = @(Get-ChildItem -LiteralPath $target -Recurse -File -ErrorAction SilentlyContinue |
    Where-Object { $pending -notcontains $_.FullName })
if ($left) {
    throw "uninstall left files behind: $($left.FullName -join ', ')"
}

# 4. Install again with the optional steps turned off.
Invoke-Setup $Setup @('--silent', '--no-keyboard', '--no-shortcut') 'silent-install-minimal'
if (Test-Path -Path $shortcuts) {
    throw '--no-shortcut still added the Start menu shortcut'
}
if (-not (Test-Path -LiteralPath $arpKey)) {
    throw 'minimal install did not register the app'
}

Write-Host 'Unattended install checks passed'
