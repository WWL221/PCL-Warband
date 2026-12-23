# Build helper for the local Rust workspace (x86_64-pc-windows-gnu).
# It loads E:\ai\rust\env.ps1 (or PCL_RUST_ROOT) and prepends MinGW-w64 binutils
# (as.exe/dlltool.exe) needed by rustc for raw-dylib import libraries.
$rustRoot = if ($env:PCL_RUST_ROOT) { $env:PCL_RUST_ROOT } else { 'E:\ai\rust' }
$envScript = Join-Path $rustRoot 'env.ps1'
if (Test-Path $envScript) { . $envScript }

$projectRoot = Split-Path -Parent $PSScriptRoot
$mingwBin = Join-Path $projectRoot '.toolchain\mingw-binutils\mingw64\bin'
if (Test-Path (Join-Path $mingwBin 'as.exe')) {
    if (($env:Path -split ';') -notcontains $mingwBin) { $env:Path = "$mingwBin;$env:Path" }
} else {
    Write-Warning "MinGW-w64 binutils not found at $mingwBin. Run scripts\fetch-mingw-binutils.ps1 first."
}
$sysroot = (& rustc --print sysroot).Trim()
$selfContained = Join-Path $sysroot 'lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
if ((Test-Path $selfContained) -and (($env:Path -split ';') -notcontains $selfContained)) { $env:Path = "$env:Path;$selfContained" }
