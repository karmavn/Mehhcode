# Performance baseline for the mehh CLI. Run unchanged before and after changes.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1
# All commands are offline and deterministic (faux provider, no session).

$ErrorActionPreference = "Stop"
$exe = (Resolve-Path (Join-Path $PSScriptRoot "target\debug\mehh.exe")).Path
$env:MEHH_FAUX_SCRIPT = '[{"text":"pong"}]'

function Get-MedianMs([scriptblock]$Action) {
    $samples = @()
    for ($i = 0; $i -lt 7; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $Action | Out-Null
        $sw.Stop()
        $samples += $sw.Elapsed.TotalMilliseconds
    }
    $sorted = @($samples | Sort-Object)
    return [math]::Round($sorted[3], 2)
}

function Get-Sha256([string]$Text) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($Text)
    $hash = [System.Security.Cryptography.SHA256]::Create().ComputeHash($bytes)
    return -join ($hash | ForEach-Object { $_.ToString("x2") })
}

$versionOut = & $exe --version 2>&1 | Out-String
$modelOut = & $exe --list-models 2>&1 | Out-String
$promptOut = & $exe --provider faux -p --no-session --no-tools --no-mcp --no-skills --no-context-files --no-themes "ping" 2>&1 | Out-String

$binary = Get-Item $exe
"binary_bytes=$($binary.Length)"
"version_ms_median=$(Get-MedianMs { & $exe --version 2>&1 })"
"list_models_ms_median=$(Get-MedianMs { & $exe --list-models 2>&1 })"
"faux_prompt_ms_median=$(Get-MedianMs { & $exe --provider faux -p --no-session --no-tools --no-mcp --no-skills --no-context-files --no-themes 'ping' 2>&1 })"
"sha_version=$(Get-Sha256 $versionOut)"
"sha_list_models=$(Get-Sha256 $modelOut)"
"sha_faux_prompt=$(Get-Sha256 $promptOut)"
"machine=$($env:COMPUTERNAME) os=$([System.Environment]::OSVersion.VersionString) user=$(whoami)"
"runs=7"
