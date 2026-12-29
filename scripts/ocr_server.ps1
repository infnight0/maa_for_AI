# Persistent Windows.Media.Ocr helper for battle snapshots (P2).
# Reads one JSON request per line on stdin:
#   {"id":1,"path":"frame.png","lang":"zh-Hans-CN","full":false,"crops":[{"name":"dp2","x":..,"y":..,"w":..,"h":..,"scale":4}]}
# Writes one JSON response per line: {"id":1,"width":..,"height":..,"lines":[],"crops":{...},"lang":".."}
# or {"id":1,"error":"..."}. The OCR engine is created once at startup so per-frame cost does
# not include PowerShell/.NET/engine initialization (~7s measured on the test machine).
param([string]$Lang = 'zh-Hans-CN')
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
function Get-OcrEngine([string]$lang) {
  if ($script:engine) { return $script:engine }
  $e = $null
  try { $e = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage([Windows.Globalization.Language]::new($lang)) } catch { }
  if (-not $e) { $e = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages() }
  if (-not $e) { return $null }
  $script:engine = $e
  return $e
}
function Invoke-BitmapOcr($bmp, [string]$lang) {
  $engine = Get-OcrEngine $lang
  if (-not $engine) { throw 'NO_OCR_ENGINE' }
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
$null = Get-OcrEngine $Lang
[Console]::Out.WriteLine('{"ready":true}')
[Console]::Out.Flush()
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  if ($line.Trim().Length -eq 0) { continue }
  $id = 0
  try {
    $req = $line | ConvertFrom-Json
    $id = [int]$req.id
    $lang = if ($req.lang) { [string]$req.lang } else { $Lang }
    $src = [System.Drawing.Image]::FromFile([string]$req.path)
    try {
      if ($req.full) { $full = Invoke-BitmapOcr $src $lang } else { $full = @() }
      $crops = [ordered]@{}
      if ($req.crops) {
        foreach ($c in $req.crops) {
          $cb = Get-CropBitmap $src ([int]$c.x) ([int]$c.y) ([int]$c.w) ([int]$c.h) ([double]$c.scale)
          try { $crops[[string]$c.name] = Invoke-BitmapOcr $cb $lang } finally { $cb.Dispose() }
        }
      }
      $out = [ordered]@{ id = $id; width = [int]$src.Width; height = [int]$src.Height; lines = $full; crops = $crops; lang = $lang }
      $json = $out | ConvertTo-Json -Depth 8 -Compress
    } finally { $src.Dispose() }
  } catch {
    $msg = $_.Exception.Message
    $json = ([ordered]@{ id = $id; error = $msg } | ConvertTo-Json -Compress)
  }
  [Console]::Out.WriteLine($json)
  [Console]::Out.Flush()
}
