# Inf2Cat supplies Microsoft's PnP catalog hashes; signing stays on the builder.
param([string]$Package, [Parameter(Mandatory)][string]$Inf2Cat)
$ErrorActionPreference = 'Stop'
if (!$Package) { $Package = $PSScriptRoot }
$Package = (Resolve-Path -LiteralPath $Package).Path
& $Inf2Cat "/driver:$Package" /os:10_VB_ARM64,10_CO_ARM64,10_NI_ARM64 /uselocaltime
if ($LASTEXITCODE -ne 0) { throw "Inf2Cat failed: $LASTEXITCODE" }
# Only ARM64 ships the network miniport. Inf2Cat checks every INF it finds.
$x64 = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))
try {
    foreach ($name in 'thufur.inf', 'thufur-kmd-x64.sys', 'thufur-umd-x64.dll', 'thufur-umd32.dll') {
        Copy-Item (Join-Path $Package $name) $x64
    }
    & $Inf2Cat "/driver:$x64" /os:10_VB_X64,10_CO_X64,10_NI_X64 /uselocaltime
    if ($LASTEXITCODE -ne 0) { throw "Inf2Cat failed: $LASTEXITCODE" }
    Move-Item (Join-Path $x64 'thufur-x64.cat') $Package -Force
} finally {
    Remove-Item $x64 -Recurse -Force
}
Get-FileHash (Join-Path $Package 'thufur*.cat') -Algorithm SHA256
