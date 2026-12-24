# Fetch the MSYS2 mingw-w64 binutils + runtime DLLs into .toolchain.
#
# Why: rustc's raw-dylib support on x86_64-pc-windows-gnu calls dlltool.exe,
# which in turn needs as.exe from a full GNU binutils install. The rust-mingw
# self-contained component only ships dlltool/ld, so builds fail without this.
# Run this once after cloning; scripts/dev-env.ps1 then puts these tools on PATH.
param([switch]$Force)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$base = Join-Path $root '.toolchain'
$pkgs = Join-Path $base 'pkgs'
$binutilsDest = Join-Path $base 'mingw-binutils'
$runtimeDest = Join-Path $base 'mingw-runtime'
$binDir = Join-Path $binutilsDest 'mingw64\bin'

if ((Test-Path (Join-Path $binDir 'as.exe')) -and -not $Force) {
    Write-Host 'MinGW-w64 binutils already present:' $binDir
    exit 0
}

$repo = 'https://repo.msys2.org/mingw/mingw64/'
$binutilsPkg = 'mingw-w64-x86_64-binutils-2.47-5-any.pkg.tar.zst'
$runtimePkgs = @(
    'mingw-w64-x86_64-zlib-1.4-3-any.pkg.tar.zst',
    'mingw-w64-x86_64-zstd-1.6.0-1-any.pkg.tar.zst',
    'mingw-w64-x86_64-gettext-runtime-1.0-1-any.pkg.tar.zst',
    'mingw-w64-x86_64-libiconv-1.19.1-1-any.pkg.tar.zst'
)

$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $pkgs | Out-Null
$allPkgs = @($binutilsPkg) + $runtimePkgs
foreach ($name in $allPkgs) {
    $dest = Join-Path $pkgs $name
    if (-not (Test-Path $dest) -or $Force) {
        Write-Host "Downloading $name ..."
        Invoke-WebRequest -Uri ($repo + $name) -OutFile $dest -UseBasicParsing -TimeoutSec 180
    }
}

$pyCheck = & python -c 'import zstandard; print(1)' 2>$null
if ($LASTEXITCODE -ne 0 -or $pyCheck.Trim() -ne '1') {
    throw 'Python with the zstandard module is required: pip install zstandard'
}
$pyCode = @'
import pathlib, sys, zstandard
for name in sys.argv[1:]:
    src = pathlib.Path(name)
    dst = src.with_name(src.name[:-4] + '.tar')
    if dst.exists() and dst.stat().st_size > 0:
        continue
    dctx = zstandard.ZstdDecompressor()
    with src.open('rb') as f, dst.open('wb') as g:
        with dctx.stream_reader(f) as reader:
            while True:
                chunk = reader.read(1024 * 1024)
                if not chunk:
                    break
                g.write(chunk)
    print('decompressed', dst.name)
'@
$pyFile = Join-Path $pkgs 'decompress-zstd.py'
Set-Content -LiteralPath $pyFile -Value $pyCode -Encoding UTF8
$tarFiles = $allPkgs | ForEach-Object { Join-Path $pkgs ($_ -replace '\.zst$', '.tar') }
& python $pyFile @tarFiles
if ($LASTEXITCODE -ne 0) { throw 'zstd decompression failed' }

New-Item -ItemType Directory -Force $binutilsDest, $runtimeDest | Out-Null
& tar -xf (Join-Path $pkgs ($binutilsPkg -replace '\.zst$', '.tar')) -C $binutilsDest
if ($LASTEXITCODE -ne 0) { throw 'failed to extract binutils' }
foreach ($name in $runtimePkgs) {
    & tar -xf (Join-Path $pkgs ($name -replace '\.zst$', '.tar')) -C $runtimeDest
    if ($LASTEXITCODE -ne 0) { throw "failed to extract $name" }
}
Copy-Item (Join-Path $runtimeDest 'mingw64\bin\*.dll') $binDir -Force
& (Join-Path $binDir 'as.exe') --version | Select-Object -First 1
Write-Host 'Done. Run: . .\scripts\dev-env.ps1'
