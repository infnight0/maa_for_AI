# Windows.Media.Ocr helper used by maa-agent's Observe reader.
# ASCII-only on purpose: Windows PowerShell 5.1 reads BOM-less files as the ANSI code page.
# Output: one JSON object { width, height, lines:[{x,y,w,h,text}], crops:{name:[...]}, lang }
param([string]$Path = '', [string]$Lang = 'zh-Hans-CN', [string]$CropsJson = '', [switch]$ProbeOnly, [switch]$SkipFull)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.Runtime.WindowsRuntime
Add-Type -AssemblyName System.Drawing
$null = [Windows.Media.Ocr.OcrEngine,Windows.Media,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Globalization.Language,Windows.Globalization,ContentType=WindowsRuntime]

$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name.StartsWith('IAsyncOperation') })[0]
function Await($op, $type) {
  $task = $asTaskGeneric.MakeGenericMethod($type).Invoke($null, @($op))
  $task.Wait(-1) | Out-Null
  return $task.Result
}

$script:engine = $null
function Get-OcrEngine {
  if ($script:engine) { return $script:engine }
  $e = $null
  try { $e = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage([Windows.Globalization.Language]::new($Lang)) } catch { }
  if (-not $e) { $e = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages() }
  if (-not $e) { Write-Output 'NO_OCR_ENGINE'; exit 2 }
  $script:engine = $e
  return $e
}

function Invoke-BitmapOcr($bmp) {
  $engine = Get-OcrEngine
  $ms = New-Object System.IO.MemoryStream
  $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
  $ms.Position = 0
  $ras = [System.IO.WindowsRuntimeStreamExtensions]::AsRandomAccessStream($ms)
  $decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($ras)) ([Windows.Graphics.Imaging.BitmapDecoder])
  $software = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
  $result = Await ($engine.RecognizeAsync($software)) ([Windows.Media.Ocr.OcrResult])
  $lines = @()
  foreach ($line in $result.Lines) {
    $words = @($line.Words)
    if ($words.Count -eq 0) { continue }
    $minX = 1e9; $minY = 1e9; $maxX = -1e9; $maxY = -1e9
    foreach ($wd in $words) {
      $r = $wd.BoundingRect
      if ($r.X -lt $minX) { $minX = $r.X }
      if ($r.Y -lt $minY) { $minY = $r.Y }
      if (($r.X + $r.Width) -gt $maxX) { $maxX = $r.X + $r.Width }
      if (($r.Y + $r.Height) -gt $maxY) { $maxY = $r.Y + $r.Height }
    }
    $lines += [pscustomobject]@{ x = [int]$minX; y = [int]$minY; w = [int]($maxX - $minX); h = [int]($maxY - $minY); text = $line.Text }
  }
  $ms.Dispose()
  return ,$lines
}

function Get-CropBitmap($src, [int]$x, [int]$y, [int]$w, [int]$h, [double]$scale) {
  $ow = [int]($w * $scale); $oh = [int]($h * $scale)
  $bmp = New-Object System.Drawing.Bitmap $ow, $oh
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
  $srcRect = New-Object System.Drawing.Rectangle $x, $y, $w, $h
  $dstRect = New-Object System.Drawing.Rectangle 0, 0, $ow, $oh
  $g.DrawImage($src, $dstRect, $srcRect, [System.Drawing.GraphicsUnit]::Pixel)
  $g.Dispose()
  return $bmp
}

if ($ProbeOnly) {
  $engine = Get-OcrEngine
  $probe = [ordered]@{ probe = 'ok'; lang = $Lang; engine = $true; max_dimension = [int][Windows.Media.Ocr.OcrEngine]::MaxImageDimension }
  $probe | ConvertTo-Json -Compress
  exit 0
}
if (-not $Path) { Write-Error 'Path is required'; exit 3 }
$src = [System.Drawing.Image]::FromFile($Path)
try {
  if ($SkipFull) { $full = @() } else { $full = Invoke-BitmapOcr $src }
  $crops = [ordered]@{}
  if ($CropsJson -and $CropsJson.Trim().Length -gt 0) {
    $specs = $CropsJson | ConvertFrom-Json  # array stays an array; do not wrap with @() (PS 5.1 would nest it)
    foreach ($c in $specs) {
      $cb = Get-CropBitmap $src ([int]$c.x) ([int]$c.y) ([int]$c.w) ([int]$c.h) ([double]$c.scale)
      try { $crops[[string]$c.name] = Invoke-BitmapOcr $cb } finally { $cb.Dispose() }
    }
  }
  $out = [ordered]@{ width = [int]$src.Width; height = [int]$src.Height; lines = $full; crops = $crops; lang = $Lang }
  $out | ConvertTo-Json -Depth 8 -Compress
} finally { $src.Dispose() }
