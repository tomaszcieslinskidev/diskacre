#requires -Version 7.0
param(
    [Parameter(Mandatory)] [string] $Scanner,
    [Parameter(Mandatory)] [string] $OutputDirectory
)

$ErrorActionPreference = 'Stop'
$scannerPath = (Resolve-Path -LiteralPath $Scanner).ProviderPath
if (![IO.File]::Exists($scannerPath)) { throw 'Scanner must be an executable file.' }
if (![IO.Path]::IsPathFullyQualified($OutputDirectory)) { throw 'Use an absolute fixture path on D:.' }
$root = [IO.Path]::GetFullPath($OutputDirectory)
if ([IO.Path]::GetPathRoot($root) -ne 'D:\' -or [IO.DriveInfo]::new('D:\').DriveFormat -ne 'NTFS') {
    throw 'The fixture requires drive D: formatted as NTFS.'
}
for ($parent = [IO.Directory]::GetParent($root); $null -ne $parent; $parent = $parent.Parent) {
    if ($parent.Exists -and ($parent.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'The fixture path crosses a reparse point.'
    }
}

function Invoke-Scan([string] $Directory) {
    $start = [Diagnostics.ProcessStartInfo]::new($scannerPath)
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    foreach ($arg in '--tree', '--workers', '4', $Directory) { $start.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(10000)) {
            $process.Kill()
            $process.WaitForExit()
            throw 'The scanner did not finish in ten seconds.'
        }
        [pscustomobject]@{ ExitCode = $process.ExitCode; Stdout = $stdout.Result; Stderr = $stderr.Result }
    } finally {
        $process.Dispose()
    }
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this test with a standard, non-elevated token.'
    }
    $rule = [Security.AccessControl.FileSystemAccessRule]::new(
        $identity.User, 'ListDirectory', 'None', 'None', 'Deny'
    )
} finally {
    $identity.Dispose()
}

$null = New-Item -ItemType Directory -Path $root
$denied = Join-Path $root 'denied'
$null = New-Item -ItemType Directory -Path $denied
[IO.File]::WriteAllBytes((Join-Path $root 'visible.bin'), [byte[]]::new(4096))
[IO.File]::WriteAllBytes((Join-Path $denied 'hidden.bin'), [byte[]]::new(137))
$original = Get-Acl -LiteralPath $denied
$testAcl = Get-Acl -LiteralPath $denied
$testAcl.AddAccessRule($rule)
try {
    Set-Acl -LiteralPath $denied -AclObject $testAcl
    try {
        $null = [IO.Directory]::GetFiles($denied)
        throw 'Windows allowed direct enumeration of the denied folder.'
    } catch [UnauthorizedAccessException] {}

    $scan = Invoke-Scan $root
    if ($scan.ExitCode -ne 0) { throw 'Scanning the parent failed.' }
    $result = $scan.Stdout | ConvertFrom-Json
    $issue = $result.tree.coverage_issues | Select-Object -First 1
    $entry = $result.tree.largest_children | Where-Object name -eq 'denied'
    if ($result.files -ne 1 -or $result.bytes -ne 4096 -or $result.tree.known_bytes -ne 4096 -or
        $result.issues -ne 1 -or !$result.tree.incomplete -or $result.tree.overflow -or
        $issue.kind -ne 'access_denied' -or $issue.os_code -ne 5 -or $issue.path -cne $denied -or
        !$entry.directory -or !$entry.incomplete -or $null -ne $entry.known_bytes) {
        throw 'The parent scan did not report the expected partial result.'
    }
    $scan = Invoke-Scan $denied
    if ($scan.ExitCode -ne 1 -or $scan.Stdout.Trim() -or !$scan.Stderr.Trim()) {
        throw 'The scanner did not reject the inaccessible root.'
    }
} finally {
    Set-Acl -LiteralPath $denied -AclObject $original
    $restored = Get-Acl -LiteralPath $denied
    $ruleProperties = 'IdentityReference', 'FileSystemRights', 'AccessControlType', 'IsInherited', 'InheritanceFlags', 'PropagationFlags'
    $ruleChanges = Compare-Object @($original.Access) @($restored.Access) -Property $ruleProperties
    if ($ruleChanges -or $restored.AreAccessRulesProtected -ne $original.AreAccessRulesProtected -or
        $restored.Owner -cne $original.Owner -or [IO.Directory]::GetFiles($denied).Count -ne 1) {
        throw 'ACL restoration or restored enumeration failed.'
    }
}

[pscustomobject]@{
    fixture = $root; elevated = $false; workers = 4; known_bytes = 4096
    issue = 'access_denied'; os_code = 5; denied_root_exit = 1; acl_restored = $true
} | ConvertTo-Json -Compress
