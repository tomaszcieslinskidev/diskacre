# Run in an elevated PowerShell. Settings are local to this process.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z]:$')][string]$Drive,
    [string]$Exe = (Join-Path $PSScriptRoot 'target\release\diskacre.exe'),
    [ValidateRange(1, 20)][int]$Repeats = 1
)
$ErrorActionPreference = 'Stop'
$previous = $env:DISK_MFT_IO
try {
    for ($i = 1; $i -le $Repeats; $i++) {
        foreach ($k in 1024, 256, 2048, 512, 4096) {
            foreach ($q in 1, 2, 4, 6, 8, 16, 32, 64) {
                if (($k -ne 1024 -and $q -lt 8) -or ($k -ge 2048 -and $q -gt 32)) { continue }
                $env:DISK_MFT_IO = "$k,$q"
                $json = & $Exe --mft-read $Drive
                if ($LASTEXITCODE -ne 0) { throw "MFT read failed ($LASTEXITCODE)" }
                $result = $json | ConvertFrom-Json
                if ($result.block_kib -ne $k -or $result.depth -ne $q) { throw 'Unexpected MFT read configuration' }
                $result | Select-Object @{n='run';e={$i}},volume,block_kib,depth,bytes,requests,elapsed_ms,gb_s,peak_working_set_bytes
            }
        }
    }
} finally {
    $env:DISK_MFT_IO = $previous
}
