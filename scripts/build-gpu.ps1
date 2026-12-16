# Build loki.exe with Kokoro on the NVIDIA GPU.
# Needs: ~/.loki/gpu/engine (sherpa-onnx v2.0.4 CUDA 12 build), ~/.loki/gpu/cudnn
# (cuDNN 9 DLLs), CUDA 12 toolkit on PATH.
$ErrorActionPreference = 'Stop'
$engine = Get-ChildItem "$env:USERPROFILE\.loki\gpu\engine" -Directory | Select-Object -First 1
$lib = Join-Path $engine.FullName 'lib'
if (-not (Test-Path (Join-Path $lib 'sherpa-onnx-c-api.lib'))) { throw "GPU engine not found in $lib" }
$env:SHERPA_ONNX_LIB_DIR = $lib
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
Set-Location (Join-Path $PSScriptRoot '..')
cargo build --release -p loki-cli --features gpu --target-dir target/gpu
Write-Host "built target/gpu/release/loki.exe (GPU voice)"
