<#
.SYNOPSIS
  Downloads a zenz model (by Miwa Keita, CC BY-SA 4.0) from Hugging Face
  and converts it for Sweet IME. Optional: without it Sweet IME converts
  with the dictionary lattice only.

  The result is written to %LOCALAPPDATA%\SweetIME\zenz.swz. Each app loads
  the model once, so restart the apps you type in. No administrator rights
  needed.

.PARAMETER Model
  Hugging Face repository. zenz-v3.1-xsmall (~100 MB, fastest) or
  zenz-v3.1-small (~380 MB, more accurate, ~4x slower).

.PARAMETER File
  A GPT-2 .gguf file in that repository to convert instead of the
  safetensors model, such as ggml-model-Q8_0.gguf.
#>
param(
    [string]$Model = 'Miwa-Keita/zenz-v3.1-xsmall',
    [string]$Out = (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'SweetIME\zenz.swz'),
    [string]$File = '',
    [switch]$AllowUnverified
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ($Model -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$' -or ($Model.Split('/') | Where-Object { $_ -in '.', '..' })) {
    throw "Invalid model identifier: $Model"
}

$tool = @(
    "$PSScriptRoot\tools\sweet-zenz-pack.exe",
    "$PSScriptRoot\..\target\release\sweet-zenz-pack.exe"
) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $tool) { throw 'sweet-zenz-pack.exe not found' }

# Pinned commit revisions and SHA-256 hashes for built-in models.
$pinned = @{
    'Miwa-Keita/zenz-v3.1-xsmall' = @{
        Rev = 'a728931c8b4867a53ca33d1ff3fe7360b0f15cd5'
        Hashes = @{
            'config.json'       = 'f793a49ae5da26a64d24c832e63fa0418181e91e4e3df8f5586a0156a70b93dc'
            'vocab.json'        = '67fd752abb091e649a9bb08bcb2b52b27cd6e3893ff5ee6e391e5555c0a90e0f'
            'merges.txt'        = 'dde8cf4cc72f4d6eb7461a1c7dde6847916f0ad405395238aaf67501e2803ca7'
            'model.safetensors' = '83d614498cd4cffead7c030539e37e802559db25843e8caf7a551e8549653210'
        }
    }
    'Miwa-Keita/zenz-v3.1-small' = @{
        Rev = '344612e331bf3ba752a9bfef6633c93c6b933ebb'
        Hashes = @{
            'config.json'       = '1d8a326f5f6d20036467e37391239bf32d23e8a52c651242c6518bc5b85b17cd'
            'vocab.json'        = '67fd752abb091e649a9bb08bcb2b52b27cd6e3893ff5ee6e391e5555c0a90e0f'
            'merges.txt'        = 'dde8cf4cc72f4d6eb7461a1c7dde6847916f0ad405395238aaf67501e2803ca7'
            'model.safetensors' = 'e167291de8e276ec30c5753a58fa5de39222a3829ff3ff433d347499f17b5e8f'
        }
    }
    'haruuuuu-1256/sweet-zenz-v1-small-gguf' = @{
        Rev = '834fef186f409e1e256b8798dc2d5991a96b2a46'
        Hashes = @{
            'ggml-model-Q8_0.gguf' = 'd9a7f0f50ab9a8ba9961db9044e96ed5053c3b37525210fb080dba5b595c4a48'
        }
    }
    'haruuuuu-1256/sweet-zenz-v1.2-small-gguf' = @{
        Rev = 'a95969b5333420bde1fc2d4a2a4afe4494575ad1'
        Hashes = @{
            'ggml-model-Q8_0.gguf' = '1d2c4ce15ef2d097e7ede009457164d2173b74b4646c5141c1c48e720fe1776f'
        }
    }
}

function Get-Sha256Hex([string]$Path) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $fs = [IO.File]::OpenRead($Path)
    try {
        $hash = $sha.ComputeHash($fs)
        return ([BitConverter]::ToString($hash) -replace '-', '').ToLowerInvariant()
    } finally {
        $fs.Dispose()
        $sha.Dispose()
    }
}

Write-Host "The model is licensed under CC BY-SA 4.0:"
Write-Host "  https://huggingface.co/$Model"
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("sweet-zenz-" + [Guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
    if ($File) {
        if ($File -notmatch '^[\w.-]+\.gguf$') { throw "not a .gguf file name: $File" }
        $files = @($File)
        $source = Join-Path $tmp $File
    } else {
        $files = @('config.json', 'vocab.json', 'merges.txt', 'model.safetensors')
        $source = $tmp
    }
    $pin = $pinned[$Model]
    $rev = if ($pin) { $pin.Rev } else { 'main' }
    foreach ($f in $files) {
        $hasPinnedHash = $pin -and $pin.Hashes.ContainsKey($f)
        if (-not $hasPinnedHash -and -not $AllowUnverified) {
            throw "No pinned SHA-256 hash for $Model/$f; re-run with -AllowUnverified to permit unverified downloads."
        }
        Write-Host "downloading $f"
        $dest = Join-Path $tmp $f
        Invoke-WebRequest "https://huggingface.co/$Model/resolve/$rev/$f" `
            -OutFile $dest -TimeoutSec 900 -MaximumRedirection 5
        if ($hasPinnedHash) {
            $got = Get-Sha256Hex $dest
            $want = $pin.Hashes[$f]
            if ($got -ne $want) {
                throw "SHA-256 mismatch for ${f}: expected $want, got $got"
            }
        }
    }
    $outParent = Split-Path -Parent $Out
    New-Item -ItemType Directory -Force $outParent | Out-Null
    $parentItem = Get-Item -LiteralPath $outParent -Force
    if ($parentItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Output directory cannot be a reparse point: $outParent"
    }
    if (Test-Path -LiteralPath $Out) {
        $outItem = Get-Item -LiteralPath $Out -Force
        if ($outItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Output path cannot be a reparse point: $Out"
        }
    }
    $staging = "$Out.new"
    $errLog = Join-Path $tmp 'pack-stderr.log'
    & $tool $source $staging 2> $errLog
    if ($LASTEXITCODE) {
        if (Test-Path -LiteralPath $errLog) {
            Get-Content -LiteralPath $errLog -ErrorAction SilentlyContinue | ForEach-Object { Write-Host $_ }
        }
        Remove-Item -LiteralPath $staging -Force -ErrorAction SilentlyContinue
        throw "conversion failed (exit code $LASTEXITCODE)"
    }
    if (Test-Path -LiteralPath $Out) {
        # The IME may have the old file mapped; move it aside.
        $old = "$Out.$([DateTime]::Now.ToString('yyyyMMddHHmmss')).old"
        Move-Item -LiteralPath $Out -Destination $old
        try { Remove-Item -LiteralPath $old -ErrorAction Stop } catch { }
    }
    Move-Item -LiteralPath $staging -Destination $Out
    # v2.0.0: release builds require a sidecar hash for the model.
    $hash = Get-Sha256Hex $Out
    [IO.File]::WriteAllText("$Out.sha256", "$hash`n")
    Write-Host "installed $Out"
} finally {
    if (Test-Path -LiteralPath $tmp) {
        $tmpItem = Get-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        if ($tmpItem -and -not ($tmpItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
