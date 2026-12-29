[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Scanner,
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [Parameter(Mandatory = $true)][string]$FixtureDirectory,
    [string[]]$Scales = @('10000', '100000'),
    [int]$Repeats = 5,
    [int]$Workers = 4,
    [switch]$IncludeMillion,
    [switch]$KeepFixtures
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Repeats -lt 1) { throw 'Repeats must be at least 1.' }
if ($Workers -lt 1 -or $Workers -gt 64) { throw 'Workers must be between 1 and 64.' }

$scannerPath = (Resolve-Path -LiteralPath $Scanner).Path
if (-not (Test-Path -LiteralPath $scannerPath -PathType Leaf)) {
    throw "Scanner not found: $Scanner"
}
if (-not (Test-Path -LiteralPath $FixtureDirectory -PathType Container)) {
    throw "FixtureDirectory does not exist: $FixtureDirectory"
}
$fixtureRoot = (Resolve-Path -LiteralPath $FixtureDirectory).Path

$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
if (Test-Path -LiteralPath $outputPath) {
    if (-not (Test-Path -LiteralPath $outputPath -PathType Container)) {
        throw "OutputDirectory exists and is not a directory: $outputPath"
    }
    if (@(Get-ChildItem -LiteralPath $outputPath -Force).Count -gt 0) {
        throw "OutputDirectory must be new or empty: $outputPath"
    }
} else {
    [void](New-Item -ItemType Directory -Path $outputPath -ErrorAction Stop)
}

$scaleList = New-Object System.Collections.Generic.List[string]
foreach ($scale in $Scales) {
    $trimmed = ([string]$scale).Trim()
    if ($trimmed.Length -eq 0) { continue }
    if (-not $scaleList.Contains($trimmed)) { $scaleList.Add($trimmed) }
}
if ($IncludeMillion -and -not $scaleList.Contains('1000000')) {
    $scaleList.Add('1000000')
}
if ($scaleList.Count -eq 0) { throw 'No scales to measure.' }
foreach ($scale in $scaleList) {
    $parsedScale = [int64]0
    if (-not [int64]::TryParse($scale, [ref]$parsedScale) -or $parsedScale -le 0) {
        throw "Invalid scale: $scale"
    }
}

function Invoke-Scanner {
    param([string[]]$Arguments)
    $output = & $scannerPath @Arguments
    $code = $LASTEXITCODE
    return [pscustomobject]@{
        ExitCode = $code
        Output = ($output -join "`n")
    }
}

function Get-Median {
    param([double[]]$Values)
    if ($null -eq $Values -or $Values.Count -eq 0) {
        return $null
    }
    $sorted = @($Values | Sort-Object)
    $count = $sorted.Count
    $middle = [int][Math]::Floor($count / 2)
    if ($count % 2 -eq 1) {
        return [double]$sorted[$middle]
    }
    return ([double]$sorted[$middle - 1] + [double]$sorted[$middle]) / 2.0
}

Write-Host "Profiling scales: $($scaleList -join ', ') (repeats=$Repeats, workers=$Workers)"

$scaleResults = New-Object System.Collections.Generic.List[object]
$allGood = $true

foreach ($scale in $scaleList) {
    $base = Join-Path $fixtureRoot "scale-$scale"
    try {
        if (-not (Test-Path -LiteralPath $base)) {
            $created = Invoke-Scanner -Arguments @('--scale', $base, $scale, '--seed', '7')
            if ($created.ExitCode -ne 0) {
                throw "scale fixture creation failed for $scale (exit $($created.ExitCode)): $($created.Output)"
            }
            $scaleInfo = $created.Output | ConvertFrom-Json
        } else {
            $manifestPath = Join-Path $base 'scale-manifest.json'
            if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
                throw "Existing fixture directory has no scale-manifest.json: $base"
            }
            $scaleInfo = [IO.File]::ReadAllText($manifestPath) | ConvertFrom-Json
            if ([int64]$scaleInfo.entries -ne [int64]$scale) {
                throw "Existing fixture $base has entries=$($scaleInfo.entries), expected $scale"
            }
            $treePath = Join-Path $base 'tree'
            if (-not (Test-Path -LiteralPath $treePath -PathType Container)) {
                throw "Existing fixture has no tree directory: $base"
            }
            $scaleInfo | Add-Member -NotePropertyName 'root' -NotePropertyValue ((Resolve-Path -LiteralPath $treePath).Path) -Force
        }
        $root = [string]$scaleInfo.root

        $ramLogName = "ram-$scale.csv"
        $ramLogPath = Join-Path $outputPath $ramLogName
        $previousRamLog = [Environment]::GetEnvironmentVariable('DISK_RAM_LOG')
        try {
            [Environment]::SetEnvironmentVariable('DISK_RAM_LOG', $ramLogPath)
            $profileRun = Invoke-Scanner -Arguments @('--profile', $root, '--repeats', [string]$Repeats, '--workers', [string]$Workers)
        }
        finally {
            [Environment]::SetEnvironmentVariable('DISK_RAM_LOG', $previousRamLog)
        }
        if ($profileRun.ExitCode -ne 0 -and $profileRun.ExitCode -ne 1) {
            throw "profile failed for $scale (exit $($profileRun.ExitCode)): $($profileRun.Output)"
        }
        $profileInfo = $profileRun.Output | ConvertFrom-Json

        $countsMatch = ([int64]$profileInfo.files -eq [int64]$scaleInfo.files) -and
            ([int64]$profileInfo.directories -eq [int64]$scaleInfo.directories) -and
            ([int64]$profileInfo.known_bytes -eq [int64]$scaleInfo.known_bytes)

        $samples = @($profileInfo.scan_ms)
        $firstMs = if ($samples.Count -ge 1) { [double]$samples[0] } else { $null }
        $warmSamples = if ($samples.Count -gt 1) { [double[]]@($samples[1..($samples.Count - 1)]) } else { [double[]]@() }
        $warmMedianMs = Get-Median -Values $warmSamples

        $cancelRun = Invoke-Scanner -Arguments @('--profile-cancel', $root, '--workers', [string]$Workers, '--after-entries', '500')
        if ($cancelRun.ExitCode -ne 0 -and $cancelRun.ExitCode -ne 1) {
            throw "profile-cancel failed for $scale (exit $($cancelRun.ExitCode)): $($cancelRun.Output)"
        }
        $cancelInfo = $cancelRun.Output | ConvertFrom-Json

        if (-not [bool]$profileInfo.all_complete -or -not $countsMatch -or $cancelInfo.terminal_status -ne 'canceled') {
            $allGood = $false
        }

        $scaleResults.Add([pscustomobject]@{
            scale = [int64]$scale
            fixture = [pscustomobject]@{
                root = $root
                entries = [int64]$scaleInfo.entries
                files = [int64]$scaleInfo.files
                directories = [int64]$scaleInfo.directories
                known_bytes = [int64]$scaleInfo.known_bytes
            }
            first_ms = $firstMs
            warm_median_ms = $warmMedianMs
            apply_ms = [double]$profileInfo.apply_ms
            finalize_ms = [double]$profileInfo.finalize_ms
            finalize_count = [int64]$profileInfo.finalize_count
            drain_ms = [double]$profileInfo.drain_ms
            join_ms = [double]$profileInfo.join_ms
            batches = [int64]$profileInfo.batches
            counts_match = $countsMatch
            ram_log = if (Test-Path -LiteralPath $ramLogPath -PathType Leaf) { $ramLogName } else { $null }
            profile = $profileInfo
            cancel = $cancelInfo
        })
    }
    finally {
        if (-not $KeepFixtures -and (Test-Path -LiteralPath $base)) {
            Remove-Item -LiteralPath $base -Recurse -Force
        }
    }
}

$scannerHash = (Get-FileHash -LiteralPath $scannerPath -Algorithm SHA256).Hash.ToLowerInvariant()
$report = [ordered]@{
    generated_at_utc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    scanner = $scannerPath
    scanner_sha256 = $scannerHash
    measurement_note = 'first_ms = scan_ms[0] (pierwszy/zimny przebieg), warm_median_ms = mediana pozostalych probek; counts_match porownuje profile z manifestem fixture.'
    scales = $scaleResults.ToArray()
    hypotheses = [ordered]@{
        note = 'Wartosci w hypotheses to cele hipotetyczne do porownania z pomiarami, a nie zmierzone wyniki.'
        first_map_ms_100k = 1000
        p95_frame_ms_2000_tiles = 16.7
        enter_view_ms = 100
        peak_working_set_bytes_1m = 629145600
        cancel_status_ms = 100
        cancel_terminal_ms = 500
    }
}
$reportPath = Join-Path $outputPath 'profile-report.json'
$jsonText = $report | ConvertTo-Json -Depth 10
[IO.File]::WriteAllText($reportPath, $jsonText + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))

$rows = foreach ($entry in $scaleResults) {
    if ([bool]$entry.profile.all_complete -and [bool]$entry.counts_match) {
        $profileStatus = 'complete'
    } elseif ([bool]$entry.profile.all_complete) {
        $profileStatus = 'counts_mismatch'
    } else {
        $profileStatus = 'incomplete'
    }
    $firstText = if ($null -eq $entry.first_ms) { '' } else { [Math]::Round([double]$entry.first_ms, 2) }
    $warmText = if ($null -eq $entry.warm_median_ms) { '' } else { [Math]::Round([double]$entry.warm_median_ms, 2) }
    [pscustomobject]@{
        scale = $entry.scale
        first_ms = $firstText
        warm_median_ms = $warmText
        median_ms = [Math]::Round([double]$entry.profile.median_ms, 2)
        min_ms = [Math]::Round([double]$entry.profile.min_ms, 2)
        max_ms = [Math]::Round([double]$entry.profile.max_ms, 2)
        peak_ws_mib = [Math]::Round([double]$entry.profile.peak_working_set_bytes / 1MB, 2)
        private_mib = [Math]::Round([double]$entry.profile.private_bytes / 1MB, 2)
        peak_private_mib = [Math]::Round([double]$entry.profile.peak_private_bytes / 1MB, 2)
        counts_ok = [bool]$entry.counts_match
        cancel_ms = [Math]::Round([double]$entry.cancel.cancel_to_terminal_ms, 2)
        profile_status = $profileStatus
        cancel_status = [string]$entry.cancel.terminal_status
        batches = [int64]$entry.profile.batches
        apply_ms = [Math]::Round([double]$entry.profile.apply_ms, 2)
        finalize_ms = [Math]::Round([double]$entry.profile.finalize_ms, 2)
        finalize_count = [int64]$entry.profile.finalize_count
        drain_ms = [Math]::Round([double]$entry.profile.drain_ms, 2)
        join_ms = [Math]::Round([double]$entry.profile.join_ms, 2)
    }
}
$rows | Format-Table -AutoSize | Out-String -Width 200 | Write-Host
$rows |
    Select-Object scale, batches, apply_ms, finalize_ms, finalize_count, drain_ms, join_ms |
    Format-Table -AutoSize |
    Out-String -Width 200 |
    Write-Host
Write-Host "Report saved to $reportPath"

if ($allGood) {
    exit 0
} else {
    exit 1
}
