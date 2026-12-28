$ErrorActionPreference = 'Stop'
$version = '1.31.0'
$archiveHash = '3958d8a44984160692c1b4ffd0de3cb48f8c39f9d34bb31e433db06e30b82195'
$dllHash = '0c42dc4e278f0968fdf9ebf1b1e54a74c657a9942e70803e453c91993451cf4c'
$dest = Join-Path $env:OUT_DIR 'onnxruntime.dll'
if ((Test-Path -LiteralPath $dest) -and (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash -eq $dllHash) { exit 0 }
$zip = [IO.Path]::GetTempFileName()
try {
    $name = "onnxruntime-win-x64-$version"
    $url = "https://github.com/microsoft/onnxruntime/releases/download/v$version/$name.zip"
    & curl.exe --fail --silent --show-error --location --retry 3 --max-time 300 --output $zip $url
    if ($LASTEXITCODE -ne 0 -or (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $archiveHash) {
        throw 'ONNX Runtime archive verification failed'
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::OpenRead($zip)
    try {
        $entry = $archive.GetEntry("$name/lib/onnxruntime.dll")
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest, $true)
    } finally {
        $archive.Dispose()
    }
    if ((Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash -ne $dllHash) { throw 'ONNX Runtime DLL verification failed' }
} finally {
    Remove-Item -LiteralPath $zip -Force
}
