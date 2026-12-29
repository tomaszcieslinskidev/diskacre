#requires -Version 5.1
<#
Builds the portable release package for disk-dfs:
runs gate.ps1 (unless -SkipGates), stages a single friendly-named
AnalizatorDysku.exe with README.txt, manifest.json and SHA256SUMS.txt,
creates a portable ZIP, copies the standalone EXE next to it and writes
package-report.json.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [string]$GuiDebugTargetDir = "target\gpui-debug",
    [string]$GuiReleaseTargetDir = "target\gpui-release",
    [string]$Version = "",
    [switch]$SkipGates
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

function Stop-Packaging([string]$Message) {
    Write-Host "ERROR: $Message"
    exit 1
}

function Get-Sha256Lower([string]$FilePath) {
    return (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Sort-Ordinal([string[]]$Values) {
    $copy = [string[]]$Values.Clone()
    [Array]::Sort($copy, [StringComparer]::OrdinalIgnoreCase)
    return ,$copy
}

function Get-ToolVersion([string]$Tool, [string]$Flag) {
    if (-not (Get-Command $Tool -ErrorAction SilentlyContinue)) {
        return 'unknown'
    }
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    $output = & $Tool $Flag 2>$null
    $code = $LASTEXITCODE
    $ErrorActionPreference = $previous
    if ($code -eq 0 -and $null -ne $output) {
        $text = (($output | ForEach-Object { [string]$_ }) -join "`n").Trim()
        if ($text.Length -gt 0) {
            return $text
        }
    }
    return 'unknown'
}

function Get-GitCommit {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        return 'uncommitted'
    }
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    $output = & git rev-parse HEAD 2>$null
    $code = $LASTEXITCODE
    $ErrorActionPreference = $previous
    if ($code -eq 0 -and $null -ne $output) {
        $text = (($output | ForEach-Object { [string]$_ }) -join "`n").Trim()
        if ($text.Length -gt 0) {
            return $text
        }
    }
    return 'uncommitted'
}

# 1. Resolve and create the output directory (must not exist or be empty).
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    Stop-Packaging "OutputDirectory must not be empty."
}
$outputPath = Resolve-RepoPath $OutputDirectory
if ([IO.File]::Exists($outputPath)) {
    Stop-Packaging "OutputDirectory is an existing file: $outputPath"
}
if ([IO.Directory]::Exists($outputPath)) {
    if ([IO.Directory]::GetFileSystemEntries($outputPath).Length -gt 0) {
        Stop-Packaging "OutputDirectory must not exist or must be empty: $outputPath"
    }
} else {
    $parent = [IO.Path]::GetDirectoryName($outputPath)
    if (-not [string]::IsNullOrEmpty($parent)) {
        [void][IO.Directory]::CreateDirectory($parent)
    }
    [void][IO.Directory]::CreateDirectory($outputPath)
}

# 2. Run the quality gate unless skipped.
$logsDir = Join-Path $outputPath 'logs'
$gatesPassed = $null
if (-not $SkipGates) {
    $gatePath = Join-Path $repoRoot 'gate.ps1'
    if (-not [IO.File]::Exists($gatePath)) {
        Stop-Packaging "gate.ps1 was not found next to package.ps1: $gatePath"
    }
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    & $gatePath -LogDirectory $logsDir -GuiDebugTargetDir $GuiDebugTargetDir -GuiReleaseTargetDir $GuiReleaseTargetDir
    $gateExit = $LASTEXITCODE
    $ErrorActionPreference = $previous
    if ($gateExit -ne 0) {
        Write-Host "ERROR: gate.ps1 failed (exit code $gateExit). Logs remain in: $logsDir"
        exit 1
    }
    $gatesPassed = $true
} else {
    [void][IO.Directory]::CreateDirectory($logsDir)
}

# 3. Resolve the version and package name.
if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
    if (-not [IO.File]::Exists($cargoTomlPath)) {
        Stop-Packaging "Cargo.toml was not found: $cargoTomlPath"
    }
    $cargoToml = [IO.File]::ReadAllText($cargoTomlPath, [Text.Encoding]::UTF8)
    $versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $versionMatch.Success) {
        Stop-Packaging "Cannot determine version from Cargo.toml; pass -Version explicitly."
    }
    $Version = $versionMatch.Groups[1].Value
}
$packageName = "AnalizatorDysku-$Version-x64"
$zipName = "$packageName-portable.zip"
$standaloneExeName = 'AnalizatorDysku.exe'

# 4. Verify that the required release build exists.
$releaseExe = Join-Path (Resolve-RepoPath $GuiReleaseTargetDir) 'release\disk-dfs.exe'
if (-not [IO.File]::Exists($releaseExe)) {
    Stop-Packaging "Release executable not found: $releaseExe (build with --features gui first)."
}

# 5. Stage the package contents: one portable EXE plus README.txt.
$stagingRoot = Join-Path $outputPath 'staging'
$packageRoot = Join-Path $stagingRoot $packageName
[void][IO.Directory]::CreateDirectory($packageRoot)

$exeDest = Join-Path $packageRoot $standaloneExeName
Copy-Item -LiteralPath $releaseExe -Destination $exeDest -Force

$readmeDest = Join-Path $packageRoot 'README.txt'
$readmeText = @'
Analizator dysku - wersja portable (Windows 11 x64)

Uruchamianie
- Kliknij dwukrotnie AnalizatorDysku.exe - otworzy sie okno programu.
- Program nie wymaga instalacji ani uprawnien administratora.
- Wszystko jest w jednym pliku EXE (statyczne CRT), wiec nie potrzebujesz
  zadnych dodatkowych bibliotek ani pakietu VC++ Redistributable.
- Program nic nie instaluje. Ustawienia, ulubione, historie skanow i migawki
  zapisuje w folderze %APPDATA%\AnalizatorDysku.
- Skaner czyta wylacznie metadane systemu plikow (nazwy, rozmiary, daty)
  i niczego nie modyfikuje.
- Zawartosc plikow jest czytana tylko w wyszukiwaniu duplikatow, ktore
  uruchamiasz samodzielnie.
- Przeniesienie do Kosza wymaga potwierdzenia w osobnym oknie.

Wymagania
- Windows 11 x64.

Parametry wiersza polecen (opcjonalnie)
- AnalizatorDysku.exe --help - lista dostepnych trybow (skan w konsoli,
  --golden, --scale, --profile, --smoke, --gui i inne).
'@
[IO.File]::WriteAllText($readmeDest, $readmeText + "`n", $utf8NoBom)

# Payload files listed in manifest.json (everything except manifest.json and SHA256SUMS.txt).
$payloadEntries = @(
    @{ rel = 'AnalizatorDysku.exe'; full = $exeDest },
    @{ rel = 'README.txt'; full = $readmeDest }
)
$payloadRels = @($payloadEntries | ForEach-Object { $_.rel })
$sortedPayloadRels = Sort-Ordinal $payloadRels
$manifestFiles = New-Object System.Collections.ArrayList
foreach ($rel in $sortedPayloadRels) {
    $entry = $payloadEntries | Where-Object { $_.rel -ceq $rel } | Select-Object -First 1
    $fileInfo = Get-Item -LiteralPath $entry.full
    [void]$manifestFiles.Add([ordered]@{
        path = $rel
        bytes = [long]$fileInfo.Length
        sha256 = (Get-Sha256Lower $entry.full)
    })
}

$builtAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
$manifest = [ordered]@{
    name = $packageName
    version = $Version
    built_at_utc = $builtAt
    target = 'x86_64-pc-windows-msvc'
    rustc = (Get-ToolVersion 'rustc' '-V')
    cargo = (Get-ToolVersion 'cargo' '-V')
    git_commit = (Get-GitCommit)
    portable = $true
    static_crt = $true
    entry_point = $standaloneExeName
    launch = 'double-click opens the GUI window'
    windows = 'Windows 11 x64'
    files = @($manifestFiles.ToArray())
    automated_gates_passed = $gatesPassed
    notes = 'Portable single-file EXE with static CRT (no VC++ Redistributable required); Windows 11 x64; double-click opens the GUI.'
}
$manifestPath = Join-Path $packageRoot 'manifest.json'
$manifestJson = $manifest | ConvertTo-Json -Depth 6
[IO.File]::WriteAllText($manifestPath, $manifestJson + "`n", $utf8NoBom)

# SHA256SUMS.txt covers every staged file except itself.
$sumEntries = @(
    @{ rel = 'AnalizatorDysku.exe'; full = $exeDest },
    @{ rel = 'manifest.json'; full = $manifestPath },
    @{ rel = 'README.txt'; full = $readmeDest }
)
$sumRels = Sort-Ordinal @($sumEntries | ForEach-Object { $_.rel })
$sumLines = New-Object System.Collections.ArrayList
foreach ($rel in $sumRels) {
    $entry = $sumEntries | Where-Object { $_.rel -ceq $rel } | Select-Object -First 1
    [void]$sumLines.Add(("{0}  {1}" -f (Get-Sha256Lower $entry.full), $rel))
}
$sumsContent = (($sumLines.ToArray()) -join "`n") + "`n"
[IO.File]::WriteAllText((Join-Path $packageRoot 'SHA256SUMS.txt'), $sumsContent, $utf8NoBom)

$packagedFileCount = [int]([IO.Directory]::GetFiles($packageRoot, '*', [IO.SearchOption]::AllDirectories).Length)

# 6. Create the portable ZIP (root folder <packageName> inside the archive),
# copy the standalone EXE next to it and remove staging.
$zipPath = Join-Path $outputPath $zipName
Compress-Archive -Path $packageRoot -DestinationPath $zipPath
$zipItem = Get-Item -LiteralPath $zipPath
$zipSha256 = Get-Sha256Lower $zipPath

$standaloneExePath = Join-Path $outputPath $standaloneExeName
Copy-Item -LiteralPath $releaseExe -Destination $standaloneExePath -Force
$standaloneExeItem = Get-Item -LiteralPath $standaloneExePath
$standaloneExeSha256 = Get-Sha256Lower $standaloneExePath

Remove-Item -LiteralPath $stagingRoot -Recurse -Force

# 7. Write the package report.
$report = [ordered]@{
    zip = $zipName
    zip_path = $zipPath
    zip_bytes = [long]$zipItem.Length
    zip_sha256 = $zipSha256
    exe = $standaloneExeName
    exe_path = $standaloneExePath
    exe_bytes = [long]$standaloneExeItem.Length
    exe_sha256 = $standaloneExeSha256
    version = $Version
    files = $packagedFileCount
    gates_passed = $gatesPassed
    created_at_utc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
}
$reportPath = Join-Path $outputPath 'package-report.json'
$reportJson = $report | ConvertTo-Json -Depth 4
[IO.File]::WriteAllText($reportPath, $reportJson + "`n", $utf8NoBom)
Write-Output $reportJson
exit 0
