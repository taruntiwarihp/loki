# One-time setup for the GPU voice (Kokoro on CUDA). Downloads ~2.5 GB into ~/.loki/gpu:
#   engine : sherpa-onnx v2.0.4 CUDA 12 build (+ a generated onnxruntime.lib import stub)
#   cudnn  : cuDNN 9 DLLs (NVIDIA redistributable)
#   cuda   : cudart 12.9 (the engine needs >= 12.5; cuBLAS/cuFFT come from your CUDA 12 toolkit)
# Needs: NVIDIA driver, CUDA 12 toolkit on PATH, VS Build Tools (C++). Then run build-gpu.ps1.
$ErrorActionPreference = 'Stop'
$home_ = if ($env:LOKI_HOME) { $env:LOKI_HOME } else { Join-Path $env:USERPROFILE '.loki' }
$gpu = Join-Path $home_ 'gpu'
New-Item -ItemType Directory -Force "$gpu\engine", "$gpu\cudnn", "$gpu\cuda" | Out-Null

function Get-Archive($url, $out) {
  if (-not (Test-Path $out)) { Write-Host "get   $(Split-Path $url -Leaf)"; Invoke-WebRequest $url -OutFile $out }
}

# 1. engine
$engineName = 'sherpa-onnx-v2.0.4-cuda-12.x-cudnn-9.x-onnxruntime1.28.2-win-x64-cuda'
if (-not (Test-Path "$gpu\engine\$engineName")) {
  $t = "$gpu\engine.tar.bz2"
  Get-Archive "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/$engineName.tar.bz2" $t
  tar -xjf $t -C "$gpu\engine"; Remove-Item $t
}

# 2. cuDNN 9 (keep only the DLLs)
if (-not (Test-Path "$gpu\cudnn\cudnn64_9.dll")) {
  $z = "$gpu\cudnn.zip"; $x = "$gpu\cudnn-x"
  Get-Archive 'https://developer.download.nvidia.com/compute/cudnn/redist/cudnn/windows-x86_64/cudnn-windows-x86_64-9.29.0.40_cuda12-archive.zip' $z
  New-Item -ItemType Directory -Force $x | Out-Null
  tar -xf $z -C $x
  Get-ChildItem $x -Recurse -Filter *.dll | Copy-Item -Destination "$gpu\cudnn"
  if (-not (Test-Path "$gpu\cudnn\cudnn64_9.dll")) { throw 'cuDNN DLLs not found in archive' }
  Remove-Item -Recurse -Force $x, $z
}

# 3. cudart 12.9
if (-not (Test-Path "$gpu\cuda\cudart64_12.dll")) {
  $z = "$gpu\cudart.zip"; $x = "$gpu\cudart-x"
  Get-Archive 'https://developer.download.nvidia.com/compute/cuda/redist/cuda_cudart/windows-x86_64/cuda_cudart-windows-x86_64-12.9.79-archive.zip' $z
  New-Item -ItemType Directory -Force $x | Out-Null
  tar -xf $z -C $x
  Get-ChildItem $x -Recurse -Filter *.dll | Copy-Item -Destination "$gpu\cuda"
  Remove-Item -Recurse -Force $x, $z
}

# 4. import library for onnxruntime.dll (the archive ships none)
$lib = "$gpu\engine\$engineName\lib"
if (-not (Test-Path "$lib\onnxruntime.lib")) {
  $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
  $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
  $msvc = Get-ChildItem "$vs\VC\Tools\MSVC" | Sort-Object Name | Select-Object -Last 1
  $bin = "$($msvc.FullName)\bin\Hostx64\x64"
  $exports = & "$bin\dumpbin.exe" /nologo /exports "$lib\onnxruntime.dll"
  $names = $exports | Where-Object { $_ -match '^\s+\d+\s+[0-9A-F]+\s+[0-9A-F]+\s+(\S+)' } | ForEach-Object { $Matches[1] }
  @('LIBRARY onnxruntime', 'EXPORTS') + ($names | ForEach-Object { "    $_" }) | Set-Content -Encoding ascii "$lib\onnxruntime.def"
  & "$bin\lib.exe" /nologo "/def:$lib\onnxruntime.def" "/out:$lib\onnxruntime.lib" /machine:x64
}
Write-Host "GPU runtime ready in $gpu. Next: .\scripts\build-gpu.ps1"
