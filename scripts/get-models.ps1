# Download Loki's offline speech models into ~/.loki/models (about 470 MB).
#   wake word  : sherpa-onnx KWS zipformer (gigaspeech, 3.3M)
#   speech→text: NeMo streaming fast-conformer CTC (int8)
#   VAD        : Silero
#   voice      : Kokoro v1.0 (fp32, includes English lexicons)
$ErrorActionPreference = 'Stop'
$home_ = if ($env:LOKI_HOME) { $env:LOKI_HOME } else { Join-Path $env:USERPROFILE '.loki' }
$dir = Join-Path $home_ 'models'
New-Item -ItemType Directory -Force $dir | Out-Null
$base = 'https://github.com/k2-fsa/sherpa-onnx/releases/download'
$archives = @(
  "$base/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
  "$base/asr-models/sherpa-onnx-nemo-streaming-fast-conformer-ctc-en-80ms-int8.tar.bz2",
  "$base/tts-models/kokoro-multi-lang-v1_0.tar.bz2"
)
foreach ($url in $archives) {
  $name = Split-Path $url -Leaf
  $folder = Join-Path $dir ($name -replace '\.tar\.bz2$', '')
  if (Test-Path $folder) { Write-Host "have  $name"; continue }
  Write-Host "get   $name"
  $tmp = Join-Path $dir $name
  Invoke-WebRequest $url -OutFile $tmp
  tar -xjf $tmp -C $dir
  Remove-Item $tmp
}
$vad = Join-Path $dir 'silero_vad.onnx'
if (-not (Test-Path $vad)) { Invoke-WebRequest "$base/asr-models/silero_vad.onnx" -OutFile $vad }
Write-Host "models ready in $dir"
