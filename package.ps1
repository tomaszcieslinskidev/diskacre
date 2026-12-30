#requires -Version 5.1
<#
Builds the public release of DiskAcre:
runs gate.ps1 (unless -SkipGates), builds the program without local paths in
it, and writes the files to publish: DiskAcre.exe, a ZIP with the program,
README.txt and all licences, THIRD-PARTY-LICENSES.txt and SHA256SUMS.txt.
Gate logs and package-report.json go to a separate "internal" folder.
Needs cargo-about for the licences of the libraries.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [string]$GuiDebugTargetDir = "target\gpui-debug",
    [string]$GuiReleaseTargetDir = "target\gpui-release",
    [string]$PublicTargetDir = "target\public",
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
$internalDir = Join-Path $outputPath 'internal'
$logsDir = Join-Path $internalDir 'logs'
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
$packageName = "DiskAcre-$Version-x64"
$zipName = "$packageName.zip"
$exeName = 'DiskAcre.exe'
$licencesName = 'THIRD-PARTY-LICENSES.txt'

# 4. Build the windowed program. The flags replace the ones of .cargo/config.toml,
# so the static CRT is repeated here. Later prefixes win over earlier ones.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$publicTarget = Resolve-RepoPath $PublicTargetDir
$flags = @(
    '-C', 'target-feature=+crt-static',
    "--remap-path-prefix=$env:USERPROFILE=home",
    "--remap-path-prefix=$cargoHome=cargo",
    "--remap-path-prefix=$repoRoot=diskacre",
    "--remap-path-prefix=$publicTarget=target"
)
$sources = Join-Path $cargoHome 'registry\src'
if ([IO.Directory]::Exists($sources)) {
    foreach ($index in [IO.Directory]::GetDirectories($sources)) {
        $flags += "--remap-path-prefix=$index=crates"
    }
}
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previous = $ErrorActionPreference
$ErrorActionPreference = 'Continue'
$buildLog = Join-Path $logsDir 'public-build.log'
$licencesPath = Join-Path $outputPath $licencesName
try {
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
    & cargo build --locked --release --features gui --bin diskacre-gui --target-dir $publicTarget 2>&1 |
        ForEach-Object { [string]$_ } | Out-File -FilePath $buildLog -Encoding utf8
    $buildExit = $LASTEXITCODE
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
}
if ($buildExit -ne 0) {
    Stop-Packaging "The release build failed (exit code $buildExit). Log: $buildLog"
}
& cargo about generate about.hbs --features gui --fail -o $licencesPath 2>&1 |
    ForEach-Object { [string]$_ } | Out-File -FilePath (Join-Path $logsDir 'licences.log') -Encoding utf8
$aboutExit = $LASTEXITCODE
$ErrorActionPreference = $previous
if ($aboutExit -ne 0 -or -not [IO.File]::Exists($licencesPath)) {
    Stop-Packaging "cargo about failed (exit code $aboutExit). Install it with: cargo install --locked cargo-about --features cli"
}
$exePath = Join-Path $outputPath $exeName
Copy-Item -LiteralPath (Join-Path $publicTarget 'release\diskacre-gui.exe') -Destination $exePath

# 5. Add the parts that cargo-about does not list.
$rule = '=' * 80
$licences = [IO.File]::ReadAllText($licencesPath).Replace("`r`n", "`n").TrimEnd()
$licences += "`n`n$rule`nRust standard library (https://github.com/rust-lang/rust)`n" +
    "Copyright (c) The Rust Project Contributors. Used under the MIT License or`n" +
    "the Apache License 2.0; the texts of both are above.`n"
foreach ($font in @('OFL-IBMPlexSans.txt', 'OFL-JetBrainsMono.txt')) {
    $text = [IO.File]::ReadAllText((Join-Path $repoRoot "assets\fonts\$font")).Replace("`r`n", "`n").Trim()
    $licences += "`n$rule`nFont: $($font.Substring(4).Replace('.txt', ''))`n$('-' * 80)`n`n$text`n"
}
[IO.File]::WriteAllText($licencesPath, $licences.Replace("`n", "`r`n"), $utf8NoBom)

# 6. Refuse to publish a program that names this account or this folder.
$bytes = [IO.File]::ReadAllBytes($exePath)
$searched = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
foreach ($private in @($env:USERPROFILE, $env:USERNAME, $env:COMPUTERNAME, $repoRoot)) {
    foreach ($form in @($private, $private.Replace('\', '/'), $private.Replace('\', '\\'))) {
        $wide = [Text.Encoding]::GetEncoding(28591).GetString([Text.Encoding]::Unicode.GetBytes($form))
        if ($searched.IndexOf($form, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
            $searched.IndexOf($wide, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            Stop-Packaging "The program contains a private name: $form"
        }
    }
}
$details = (Get-Item -LiteralPath $exePath).VersionInfo
if ($details.ProductName -ne 'DiskAcre' -or $details.ProductVersion -ne $Version) {
    Stop-Packaging "Wrong file details: '$($details.ProductName)' '$($details.ProductVersion)'."
}

# 7. Create the ZIP with one folder inside.
$stagingRoot = Join-Path $internalDir 'staging'
$packageRoot = Join-Path $stagingRoot $packageName
[void][IO.Directory]::CreateDirectory($packageRoot)
Copy-Item -LiteralPath $exePath, $licencesPath -Destination $packageRoot
foreach ($own in @('LICENSE-MIT', 'LICENSE-APACHE')) {
    Copy-Item -LiteralPath (Join-Path $repoRoot $own) -Destination (Join-Path $packageRoot "$own.txt")
}
$readme = [IO.File]::ReadAllText((Join-Path $repoRoot 'assets\release\README.txt'), [Text.Encoding]::UTF8)
$readme = $readme.Replace("`r`n", "`n").Replace('{VERSION}', $Version).Replace("`n", "`r`n")
[IO.File]::WriteAllText((Join-Path $packageRoot 'README.txt'), $readme, (New-Object System.Text.UTF8Encoding($true)))
$zipPath = Join-Path $outputPath $zipName
Compress-Archive -Path $packageRoot -DestinationPath $zipPath
Remove-Item -LiteralPath $stagingRoot -Recurse -Force

# 8. Checksums to publish and a report to keep.
$published = @($exeName, $zipName, $licencesName)
$sums = $published | ForEach-Object { "{0}  {1}" -f (Get-Sha256Lower (Join-Path $outputPath $_)), $_ }
[IO.File]::WriteAllText((Join-Path $outputPath 'SHA256SUMS.txt'), ($sums -join "`n") + "`n", $utf8NoBom)

$changes = @(& git status --porcelain)
$report = [ordered]@{
    name = $packageName
    version = $Version
    target = 'x86_64-pc-windows-msvc'
    rustc = (Get-ToolVersion 'rustc' '-V')
    cargo = (Get-ToolVersion 'cargo' '-V')
    git_commit = (Get-GitCommit)
    uncommitted_changes = $changes.Count
    signed = ((Get-AuthenticodeSignature -LiteralPath $exePath).Status -eq 'Valid')
    gates_passed = $gatesPassed
    files = @($published | ForEach-Object {
        [ordered]@{
            name = $_
            bytes = [long](Get-Item -LiteralPath (Join-Path $outputPath $_)).Length
            sha256 = (Get-Sha256Lower (Join-Path $outputPath $_))
        }
    })
    created_at_utc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
}
$reportJson = $report | ConvertTo-Json -Depth 4
[IO.File]::WriteAllText((Join-Path $internalDir 'package-report.json'), $reportJson + "`n", $utf8NoBom)
Write-Output $reportJson
exit 0
