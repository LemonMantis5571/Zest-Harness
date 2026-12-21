# Install Zest's private, offline speech worker for this Windows account.
param([Parameter(Mandatory)][string]$ModelDirectory, [switch]$Cuda)
$ErrorActionPreference = 'Stop'
$model = (Resolve-Path -LiteralPath $ModelDirectory).Path
foreach ($file in 'model.bin','config.json','tokenizer.json') {
    if (-not (Test-Path -LiteralPath (Join-Path $model $file) -PathType Leaf)) {
        throw "Missing $file in the Faster Whisper model directory."
    }
}
$voice = Join-Path $env:LOCALAPPDATA 'Zest\voice'
$python = Join-Path $voice 'Scripts\python.exe'
if (-not (Test-Path -LiteralPath $python)) {
    python -m venv $voice
    if ($LASTEXITCODE -ne 0) { throw 'Could not create the voice environment.' }
}
# PyAV 19 dropped the metadata_errors argument used by faster-whisper 1.2.1.
& $python -I -m pip install --only-binary=:all: 'faster-whisper==1.2.1' 'av==16.1.0'
if ($LASTEXITCODE -ne 0) { throw 'Could not install local speech dependencies.' }
if ($Cuda) {
    & $python -I -m pip install --only-binary=:all: 'nvidia-cublas-cu12==12.9.2.10'
    if ($LASTEXITCODE -ne 0) { throw 'Could not install CUDA support.' }
}
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'zest_voice.py') -Destination $voice -Force
Set-Content -LiteralPath (Join-Path $voice 'model.txt') -Encoding UTF8 -Value $model
Write-Output 'Local Whisper is ready. Reopen Computer use and select Whisper.'
