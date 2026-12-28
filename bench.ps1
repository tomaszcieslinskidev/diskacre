#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Scanner,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [ValidateScript({ $_ -ge 4 -and $_ % 4 -eq 0 })][int]$Runs = 8,
    [ValidateRange(1, 1000000)][int]$SmallFilesPerDirectory = 250,
    [ValidateRange(1, 1000000)][int]$Directories = 400,
    [ValidateRange(1, 1000000)][int]$FlatFiles = 30000
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-DefaultWorkers {
    # Mirrors default_workers() in src/main.rs: the largest power of two that
    # fits in 80% of the logical processors to leave headroom for the UI.
    $available = [Environment]::ProcessorCount
    if ($null -eq $available -or $available -lt 1) { $available = 4 }
    $budget = [Math]::Max(1, [int][Math]::Floor($available * 4 / 5))
    $workers = 1
    while ($workers * 2 -le $budget) { $workers *= 2 }
    return [Math]::Min(256, [Math]::Max(1, $workers))
}

$scannerPath = (Resolve-Path -LiteralPath $Scanner).Path
$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
New-Item -ItemType Directory -Path $outputPath -ErrorAction Stop | Out-Null
$payloads = @([byte[]](0..63), [byte[]]::new(0))
$defaultWorkers = Get-DefaultWorkers
$workerCounts = @((1, 2, 4, 8, $defaultWorkers) | Sort-Object -Unique)

function New-Fixture([string]$Name, [int]$DirectoryCount, [int]$FilesPerDirectory) {
    $root = Join-Path $outputPath $Name
    [void][IO.Directory]::CreateDirectory($root)
    $files = 0L
    $bytes = 0L
    for ($dirIndex = 0; $dirIndex -lt [Math]::Max(1, $DirectoryCount); $dirIndex++) {
        $directory = $root
        if ($DirectoryCount -gt 0) {
            $directory = Join-Path $root ('dir_{0:D5}' -f $dirIndex)
            [void][IO.Directory]::CreateDirectory($directory)
        }
        for ($fileIndex = 0; $fileIndex -lt $FilesPerDirectory; $fileIndex++) {
            $file = Join-Path $directory ('file_{0:D5}.bin' -f $fileIndex)
            $payload = $payloads[($files % 2)]
            [IO.File]::WriteAllBytes($file, $payload)
            $files++
            $bytes += $payload.Length
        }
    }

    [pscustomobject]@{
        name = $Name
        root = $root
        files = $files
        directories = 1L + $DirectoryCount
        bytes = $bytes
    }
}

function Invoke-Sample($Fixture, [int]$Workers, [int]$Round) {
    $json = & $scannerPath --workers $Workers $Fixture.root
    if ($LASTEXITCODE -ne 0) {
        throw "Scanner exited with $LASTEXITCODE (fixture=$($Fixture.name), workers=$Workers, round=$Round)."
    }
    $sample = $json | ConvertFrom-Json
    if ($sample.workers -ne $Workers -or $sample.files -ne $Fixture.files -or
        $sample.directories -ne $Fixture.directories -or $sample.bytes -ne $Fixture.bytes -or
        $sample.issues -ne 0 -or $sample.cancelled -or $null -eq $sample.first_file_ms -or
        $sample.first_file_ms -lt 0 -or $sample.elapsed_ms -lt $sample.first_file_ms) {
        throw "Sample differs from the fixture manifest or has invalid timing (fixture=$($Fixture.name), workers=$Workers, round=$Round): $json"
    }

    [pscustomobject]@{
        fixture = $Fixture.name
        rep = $Round
        workers = $Workers
        files = $sample.files
        directories = $sample.directories
        bytes = $sample.bytes
        issues = $sample.issues
        elapsed_ms = $sample.elapsed_ms
        first_file_ms = $sample.first_file_ms
        queries = $sample.queries
        delegated = $sample.delegated
        workers_used = $sample.workers_used
        max_local_depth = $sample.max_local_depth
    }
}

Write-Host "Worker counts: $($workerCounts -join ', ') (default for this host=$defaultWorkers)"
Write-Host 'Creating fixtures...'
$fixtures = @(
    New-Fixture -Name 'branched' -DirectoryCount $Directories -FilesPerDirectory $SmallFilesPerDirectory
    New-Fixture -Name 'flat' -DirectoryCount 0 -FilesPerDirectory $FlatFiles
)
$rows = foreach ($fixture in $fixtures) {
    Write-Host "Warming and measuring $($fixture.name)..."
    foreach ($workers in $workerCounts) {
        $null = Invoke-Sample -Fixture $fixture -Workers $workers -Round 0
    }
    for ($round = 1; $round -le $Runs; $round++) {
        for ($position = 0; $position -lt $workerCounts.Length; $position++) {
            $workers = $workerCounts[($round - 1 + $position) % $workerCounts.Length]
            Invoke-Sample -Fixture $fixture -Workers $workers -Round $round
        }
    }
}

$csvPath = Join-Path $outputPath 'benchmark.csv'
$rows | Export-Csv -LiteralPath $csvPath -Encoding utf8
[ordered]@{
    scanner = $scannerPath
    runs_per_fixture_and_worker_count = $Runs
    warmups_per_fixture_and_worker_count = 1
    worker_counts = $workerCounts
    logical_processors = [Environment]::ProcessorCount
    default_workers = $defaultWorkers
    memory_measured = $false
    memory_note = 'bench.ps1 nie mierzy pamieci procesu; uzyj profile.ps1 (--profile) lub DISK_RAM_LOG.'
    sample_order = 'cyclic rotation by round'
    fixtures = $fixtures
    measured_rows = $rows.Count
} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $outputPath 'manifest.json') -Encoding utf8
Write-Host "Saved $($rows.Count) verified measurements to $csvPath"