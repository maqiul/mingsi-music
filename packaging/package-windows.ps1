# Stage release binaries + license docs, then build the Windows installer (NSIS),
# a portable zip and a standalone plugin zip. Pure ASCII body: cmd/Node fallback
# mangles non-ASCII arguments, and this file is invoked with -File.
#
# Linux and macOS have their own sibling scripts (package-linux.sh,
# package-macos.sh); the payload list is kept in sync by hand.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File packaging\package-windows.ps1
param(
    [switch]$SkipSetup
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$rel = Join-Path $root 'target\release'
$dist = Join-Path $root 'dist'
$stage = Join-Path $dist 'stage'

# -- version comes from the workspace manifest --
$toml = Get-Content (Join-Path $root 'Cargo.toml') -Raw
$ver = [regex]::Match($toml, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
if (-not $ver) { throw 'cannot read workspace version from Cargo.toml' }
$slug = 'mingsi-music-' + $ver
Write-Output ('version=' + $ver)

# -- inputs must exist: run `cargo build --release --workspace` first --
$app = Join-Path $rel 'mingsi-app.exe'
$plugin = Join-Path $rel 'mingsi-source-huawei.exe'
foreach ($f in @($app, $plugin)) {
    if (-not (Test-Path $f)) { throw ('missing release binary: ' + $f) }
}

# Antivirus often holds a fresh .exe open for a second or two, so a plain
# Remove-Item on the previous output can fail with a sharing violation.
function Remove-Stale {
    param([string]$Path)
    if (-not (Test-Path $Path)) { return }
    for ($i = 0; $i -lt 10; $i++) {
        try { Remove-Item $Path -Force -ErrorAction Stop; return } catch {
            Start-Sleep -Milliseconds 500
        }
    }
    throw ('cannot delete stale output: ' + $Path)
}

if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
$pack = Join-Path $stage $slug
$plug = Join-Path $stage ('huawei-' + $ver + '-windows-x64')
New-Item -ItemType Directory -Force -Path (Join-Path $plug 'bin') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $pack 'docs') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $pack 'plugins\huawei\bin') | Out-Null

# -- payload: host, bundled source plugin, and the license paperwork --
Copy-Item $app (Join-Path $pack 'mingsi-app.exe')
Copy-Item $plugin (Join-Path $pack 'plugins\huawei\bin\mingsi-source-huawei.exe')
Copy-Item (Join-Path $root 'crates\mingsi-source-huawei\source.json') `
    (Join-Path $pack 'plugins\huawei\source.json')
Copy-Item (Join-Path $root 'LICENSE') (Join-Path $pack 'LICENSE')
Copy-Item (Join-Path $root 'NOTICE') (Join-Path $pack 'NOTICE')
Copy-Item (Join-Path $root 'docs\DISCLAIMER.md') (Join-Path $pack 'docs\DISCLAIMER.md')
Copy-Item (Join-Path $root 'docs\icons.LICENSE.txt') (Join-Path $pack 'docs\icons.LICENSE.txt')
Copy-Item (Join-Path $pack 'plugins\huawei\source.json') (Join-Path $plug 'source.json')
Copy-Item $plugin (Join-Path $plug 'bin\mingsi-source-huawei.exe')

# -- portable + plugin archives (each keeps a top level folder) --
$portable = Join-Path $dist ($slug + '-win64-portable.zip')
$plugzip = Join-Path $dist ('huawei-' + $ver + '-windows-x64.zip')
Remove-Stale $portable
Remove-Stale $plugzip
Compress-Archive -Path $pack -DestinationPath $portable
Compress-Archive -Path $plug -DestinationPath $plugzip
Write-Output ('portable=' + $portable)
Write-Output ('plugin-zip=' + $plugzip)

# -- installer: makensis is not on PATH by default, so probe the usual homes --
$nsis = $null
$cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
if ($cmd) { $nsis = $cmd.Source }
if (-not $nsis) {
    foreach ($c in @(
            'C:\Program Files (x86)\NSIS\makensis.exe',
            'C:\Program Files\NSIS\makensis.exe',
            (Join-Path $env:LOCALAPPDATA 'Programs\NSIS\makensis.exe'))) {
        if (Test-Path $c) { $nsis = $c; break }
    }
}
if ($SkipSetup) { $nsis = $null }
if (-not $nsis) {
    Write-Warning 'makensis.exe not found: skipped the setup.exe build (portable zip is ready)'
} else {
    $kb = [int]((Get-ChildItem $pack -Recurse -File | Measure-Object Length -Sum).Sum / 1024)
    $setup = Join-Path $dist ($slug + '-win64-setup.exe')
    Remove-Stale $setup
    # NSIS only reads a UTF-8 script when it carries a BOM, otherwise every Chinese
    # label lands as mojibake. Copy the bytes and prepend the BOM: Get-Content would
    # decode this BOM-less UTF-8 file as GBK and swallow a closing quote in the process.
    $nsi = Join-Path $dist 'mingsi.bom.nsi'
    $raw = [IO.File]::ReadAllBytes((Join-Path $root 'packaging\mingsi.nsi'))
    if ($raw.Length -ge 3 -and $raw[0] -eq 0xEF -and $raw[1] -eq 0xBB -and $raw[2] -eq 0xBF) {
        [IO.File]::WriteAllBytes($nsi, $raw)
    } else {
        $bom = [byte[]](0xEF, 0xBB, 0xBF)
        $all = New-Object byte[] ($bom.Length + $raw.Length)
        [Array]::Copy($bom, 0, $all, 0, $bom.Length)
        [Array]::Copy($raw, 0, $all, $bom.Length, $raw.Length)
        [IO.File]::WriteAllBytes($nsi, $all)
    }
    Write-Output ('makensis=' + $nsis + ' estimated_kb=' + $kb)
    & $nsis ('/DVERSION=' + $ver) ('/DSTAGE=' + $pack) ('/DOUTFILE=' + $setup) `
        ('/DESTSIZE=' + $kb) $nsi | Out-Host
    if ($LASTEXITCODE -ne 0) { throw ('makensis failed with code ' + $LASTEXITCODE) }
    Remove-Item $nsi -Force
    Write-Output ('setup=' + $setup)
}

# -- checksums, same as the reference layout ships --
$rows = @()
foreach ($f in (Get-ChildItem $dist -File | Where-Object { $_.Name -like ($slug + '*') -or $_.Name -like ('huawei-' + $ver + '*') })) {
    $rows += ((Get-FileHash -Algorithm SHA256 $f.FullName).Hash.ToLower() + '  ' + $f.Name)
}
Set-Content -Path (Join-Path $dist 'SHA256SUMS.txt') -Value $rows -Encoding ascii
Write-Output ('sha256sums=' + (Join-Path $dist 'SHA256SUMS.txt'))
