# Draws diskacre.ico: the three tiles of the product page, in every size Windows uses.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

function New-Brush([string]$Color) {
    return New-Object System.Drawing.SolidBrush ([System.Drawing.ColorTranslator]::FromHtml($Color))
}

$tiles = @(
    @{ color = '#d9a760'; edges = @(6, 6, 17, 26) },
    @{ color = '#90c8f5'; edges = @(19, 6, 26, 17) },
    @{ color = '#5e8f55'; edges = @(19, 19, 26, 26) }
)
$images = New-Object System.Collections.ArrayList
foreach ($size in 16, 20, 24, 32, 40, 48, 64, 128, 256) {
    $bitmap = New-Object System.Drawing.Bitmap $size, $size
    $canvas = [System.Drawing.Graphics]::FromImage($bitmap)
    $canvas.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $scale = $size / 32.0
    $corner = [single](14 * $scale)
    $far = [single]($size - $corner)
    $back = New-Object System.Drawing.Drawing2D.GraphicsPath
    $back.AddArc([single]0, [single]0, $corner, $corner, [single]180, [single]90)
    $back.AddArc($far, [single]0, $corner, $corner, [single]270, [single]90)
    $back.AddArc($far, $far, $corner, $corner, [single]0, [single]90)
    $back.AddArc([single]0, $far, $corner, $corner, [single]90, [single]90)
    $back.CloseFigure()
    $canvas.FillPath((New-Brush '#262b31'), $back)
    # Tiles sit on whole pixels, so small sizes stay sharp.
    $canvas.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::None
    foreach ($tile in $tiles) {
        $e = @($tile.edges | ForEach-Object { [int][Math]::Round($_ * $scale, [MidpointRounding]::AwayFromZero) })
        $canvas.FillRectangle((New-Brush $tile.color), $e[0], $e[1], $e[2] - $e[0], $e[3] - $e[1])
    }
    $canvas.Dispose()
    $data = New-Object System.IO.MemoryStream
    if ($size -eq 256) {
        $bitmap.Save($data, [System.Drawing.Imaging.ImageFormat]::Png)
    } else {
        # Older programs read only plain bitmaps in the small sizes.
        $dib = New-Object System.IO.BinaryWriter $data
        foreach ($value in 40, $size, (2 * $size)) { $dib.Write([int]$value) }
        $dib.Write([uint16]1)
        $dib.Write([uint16]32)
        foreach ($value in 1..6) { $dib.Write([int]0) }
        for ($y = $size - 1; $y -ge 0; $y--) {
            for ($x = 0; $x -lt $size; $x++) { $dib.Write([int]$bitmap.GetPixel($x, $y).ToArgb()) }
        }
        $dib.Write((New-Object byte[] ([int][Math]::Ceiling($size / 32.0) * 4 * $size)))
        $dib.Flush()
    }
    $bitmap.Dispose()
    [void]$images.Add(@{ size = $size; bytes = $data.ToArray() })
}

$out = New-Object System.IO.MemoryStream
$writer = New-Object System.IO.BinaryWriter $out
$writer.Write([uint16]0)
$writer.Write([uint16]1)
$writer.Write([uint16]$images.Count)
$offset = 6 + 16 * $images.Count
foreach ($image in $images) {
    $side = [byte]($image.size % 256)
    $writer.Write($side)
    $writer.Write($side)
    $writer.Write([uint16]0)
    $writer.Write([uint16]1)
    $writer.Write([uint16]32)
    $writer.Write([uint32]$image.bytes.Length)
    $writer.Write([uint32]$offset)
    $offset += $image.bytes.Length
}
foreach ($image in $images) {
    $writer.Write([byte[]]$image.bytes)
}
[System.IO.File]::WriteAllBytes((Join-Path $PSScriptRoot 'diskacre.ico'), $out.ToArray())
