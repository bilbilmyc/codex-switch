$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
$tauri = Join-Path $root 'v2/src-tauri'
$config = Get-Content -Raw -LiteralPath (Join-Path $tauri 'tauri.conf.json') | ConvertFrom-Json
$release = Join-Path $tauri 'target/x86_64-pc-windows-msvc/release'
$baseName = "$($config.productName)_$($config.version)_x64"
$app = Join-Path $release "$($config.mainBinaryName).exe"
$installer = Join-Path $release "bundle/nsis/$baseName-setup.exe"

& "$PSScriptRoot/check_windows_subsystem.ps1" -Path @($app, $installer)
foreach ($file in $app, $installer) {
    $version = (Get-Item -LiteralPath $file).VersionInfo.ProductVersion
    if ($version -ne $config.version) {
        throw "Expected version $($config.version), found $version in $file"
    }
}

$outputDir = Join-Path $root 'dist/windows'
New-Item -ItemType Directory -Path $outputDir -Force | Out-Null
$prefix = Join-Path $outputDir $baseName.Replace(' ', '-')
$portable = "$prefix-portable.zip"
Copy-Item -LiteralPath $installer -Destination "$prefix-setup.exe" -Force

# Only ship the application and notices, never the entire build directory.
$files = @(
    $app
    Join-Path $root 'LICENSE'
    Join-Path $root 'LICENSE.zh-CN.txt'
    Join-Path $root 'THIRD_PARTY_LICENSES.md'
)
Compress-Archive -LiteralPath $files -DestinationPath $portable -Force

$zip = [IO.Compression.ZipFile]::OpenRead($portable)
try {
    if ($zip.Entries.Count -ne $files.Count) { throw "Unexpected contents in $portable" }
    foreach ($file in $files) {
        $entry = $zip.GetEntry([IO.Path]::GetFileName($file))
        if (-not $entry) { throw "Missing $file in $portable" }
        $stream = $entry.Open()
        try {
            if ((Get-FileHash -InputStream $stream).Hash -ne (Get-FileHash -LiteralPath $file).Hash) {
                throw "Checksum mismatch for $file in $portable"
            }
        } finally {
            $stream.Dispose()
        }
    }
} finally {
    $zip.Dispose()
}
Write-Output "Windows packages verified: $prefix-setup.exe, $portable"
