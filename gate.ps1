#requires -Version 5.1
<#
Runs the full quality gate for disk-dfs:
fmt, clippy/test (default and gui features) and debug/release gui builds.
Every step is executed even if an earlier one fails; results go to
gate-summary.json and one log file per step.
#>
[CmdletBinding()]
param(
    [string]$LogDirectory = "",
    [string]$GuiDebugTargetDir = "target\gpui-debug",
    [string]$GuiReleaseTargetDir = "target\gpui-release"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = $PSScriptRoot
Set-Location -LiteralPath $repoRoot

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Resolve-RepoPath([string]$Path) {
    if ([IO.Path]::IsPathRooted($Path)) {
        return [IO.Path]::GetFullPath($Path)
    }
    return [IO.Path]::GetFullPath((Join-Path $repoRoot $Path))
}

function Stop-Gate([string]$Message) {
    Write-Host "ERROR: $Message"
    exit 1
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Stop-Gate "cargo was not found on PATH."
}

# Resolve and prepare the log directory.
if ([string]::IsNullOrWhiteSpace($LogDirectory)) {
    $tempRoot = $env:TEMP
    if ([string]::IsNullOrWhiteSpace($tempRoot)) {
        $tempRoot = [IO.Path]::GetTempPath()
    }
    $stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmss')
    $logDir = Join-Path $tempRoot "disk-dfs-gate-$stamp"
    [void][IO.Directory]::CreateDirectory($logDir)
} else {
    $logDir = Resolve-RepoPath $LogDirectory
    if ([IO.File]::Exists($logDir)) {
        Stop-Gate "Log directory path is an existing file: $logDir"
    }
    if ([IO.Directory]::Exists($logDir)) {
        $existing = [IO.Directory]::GetFileSystemEntries($logDir)
        if ($existing.Length -gt 0) {
            Stop-Gate "Log directory must be new or empty: $logDir"
        }
    } else {
        [void][IO.Directory]::CreateDirectory($logDir)
    }
}

$steps = @(
    @{ name = 'fmt';               log = '01-fmt.log';               cargo = @('fmt', '--all', '--', '--check') },
    @{ name = 'clippy-default';    log = '02-clippy-default.log';    cargo = @('clippy', '--locked', '--all-targets', '--', '-D', 'warnings') },
    @{ name = 'test-default';      log = '03-test-default.log';      cargo = @('test', '--locked') },
    @{ name = 'clippy-gui';        log = '04-clippy-gui.log';        cargo = @('clippy', '--locked', '--features', 'gui', '--all-targets', '--target-dir', $GuiDebugTargetDir, '--', '-D', 'warnings') },
    @{ name = 'test-gui';          log = '05-test-gui.log';          cargo = @('test', '--locked', '--features', 'gui', '--target-dir', $GuiDebugTargetDir) },
    @{ name = 'build-debug-gui';   log = '06-build-debug-gui.log';   cargo = @('build', '--locked', '--features', 'gui', '--target-dir', $GuiDebugTargetDir) },
    @{ name = 'build-release-gui'; log = '07-build-release-gui.log'; cargo = @('build', '--locked', '--features', 'gui', '--release', '--target-dir', $GuiReleaseTargetDir) }
)

$summarySteps = New-Object System.Collections.ArrayList
$failed = New-Object System.Collections.ArrayList
$stopwatch = New-Object System.Diagnostics.Stopwatch

foreach ($step in $steps) {
    $logPath = [IO.Path]::GetFullPath((Join-Path $logDir $step.log))
    $cargoArgs = @($step.cargo)

    $exitCode = 1
    $stopwatch.Restart()
    try {
        # Native commands write progress to stderr; capture both streams without
        # turning messages into terminating errors on Windows PowerShell 5.1.
        $ErrorActionPreference = 'Continue'
        $global:LASTEXITCODE = $null
        & cargo @cargoArgs 2>&1 | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) {
                $_.Exception.Message
            } else {
                [string]$_
            }
        } | Out-File -FilePath $logPath -Encoding utf8
        if ($null -ne $LASTEXITCODE) {
            $exitCode = [int]$LASTEXITCODE
        }
    } catch {
        $exitCode = 1
        Add-Content -LiteralPath $logPath -Value ("gate.ps1: failed to run cargo: " + $_.Exception.Message) -Encoding utf8
    } finally {
        $ErrorActionPreference = 'Stop'
        $stopwatch.Stop()
    }

    $durationMs = [long]$stopwatch.ElapsedMilliseconds
    if ($exitCode -ne 0) {
        [void]$failed.Add($step.name)
    }

    [void]$summarySteps.Add([ordered]@{
        name = $step.name
        exit_code = $exitCode
        duration_ms = $durationMs
        log = $logPath
    })

    $resultLabel = if ($exitCode -eq 0) { 'PASS' } else { 'FAIL' }
    Write-Output ("{0} | {1} | {2} ms | {3}" -f $step.name, $resultLabel, $durationMs, $logPath)
}

$passed = ($failed.Count -eq 0)
$createdAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
$summary = [ordered]@{
    passed = $passed
    failed = @($failed.ToArray())
    steps = @($summarySteps.ToArray())
    created_at_utc = $createdAt
}
$summaryPath = Join-Path $logDir 'gate-summary.json'
$summaryJson = $summary | ConvertTo-Json -Depth 5
[IO.File]::WriteAllText($summaryPath, $summaryJson + "`n", $utf8NoBom)

Write-Output ""
Write-Output ("Gate summary: passed={0}, failed={1}, summary={2}" -f $passed, $failed.Count, $summaryPath)
if ($passed) {
    exit 0
}
Write-Output ("Failed steps: " + ($failed -join ', '))
exit 1
