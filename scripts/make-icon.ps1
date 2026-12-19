# Generates assets/stocks.ico (16/32/48 BMP entries + 256 PNG entry) from the
# same geometry as assets/icon.svg, using only System.Drawing - no external tools.
#
# Usage:  powershell -ExecutionPolicy Bypass -File scripts/make-icon.ps1
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$root    = Split-Path -Parent $PSScriptRoot
$assets  = Join-Path $root 'assets'
$icoPath = Join-Path $assets 'stocks.ico'

# --- Design (256x256 canvas), mirrored from assets/icon.svg ----------------
$bgColor   = [System.Drawing.ColorTranslator]::FromHtml('#1C1C1E')
$lineColor = [System.Drawing.ColorTranslator]::FromHtml('#30D158')
$tileInset = 8.0
$tileSize  = 240.0
$tileRadius = 54.0
$lineWidth = 20.0
$points = @(
    @(50.0, 174.0),
    @(104.0, 122.0),
    @(142.0, 146.0),
    @(206.0, 78.0)
)

function New-RoundedRectPath {
    param([float]$X, [float]$Y, [float]$W, [float]$H, [float]$R)
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = 2.0 * $R
    $path.AddArc($X, $Y, $d, $d, 180, 90)
    $path.AddArc($X + $W - $d, $Y, $d, $d, 270, 90)
    $path.AddArc($X + $W - $d, $Y + $H - $d, $d, $d, 0, 90)
    $path.AddArc($X, $Y + $H - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

function New-IconBitmap {
    param([int]$Size)
    $k = $Size / 256.0
    $bmp = New-Object System.Drawing.Bitmap($Size, $Size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    try {
        $g.SmoothingMode     = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
        $g.PixelOffsetMode   = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $g.Clear([System.Drawing.Color]::Transparent)

        $tile = New-RoundedRectPath ($tileInset * $k) ($tileInset * $k) ($tileSize * $k) ($tileSize * $k) ($tileRadius * $k)
        $bgBrush = New-Object System.Drawing.SolidBrush($bgColor)
        try { $g.FillPath($bgBrush, $tile) } finally { $bgBrush.Dispose(); $tile.Dispose() }

        $pen = New-Object System.Drawing.Pen($lineColor, [float]($lineWidth * $k))
        try {
            $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
            $pen.EndCap   = [System.Drawing.Drawing2D.LineCap]::Round
            $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
            $pts = [System.Drawing.PointF[]]@(foreach ($p in $points) {
                New-Object System.Drawing.PointF([float]($p[0] * $k), [float]($p[1] * $k))
            })
            $g.DrawLines($pen, $pts)
        } finally { $pen.Dispose() }
    } finally { $g.Dispose() }
    return $bmp
}

# 32bpp BGRA DIB (XOR pixels, bottom-up) + 1bpp AND mask, as an ICO entry.
function Get-BmpEntryBytes {
    param([System.Drawing.Bitmap]$Bitmap)
    $w = $Bitmap.Width
    $h = $Bitmap.Height
    $rect = New-Object System.Drawing.Rectangle(0, 0, $w, $h)
    $data = $Bitmap.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $stride = $data.Stride
        $pixels = New-Object byte[] ($stride * $h)
        [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $pixels, 0, $pixels.Length)
    } finally { $Bitmap.UnlockBits($data) }

    $maskRowBytes = [int]([math]::Ceiling($w / 32.0) * 4)
    $xorSize = $w * $h * 4
    $andSize = $maskRowBytes * $h
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($ms)
    try {
        # BITMAPINFOHEADER
        $bw.Write([uint32]40)          # biSize
        $bw.Write([int32]$w)           # biWidth
        $bw.Write([int32]($h * 2))     # biHeight (XOR + AND)
        $bw.Write([uint16]1)           # biPlanes
        $bw.Write([uint16]32)          # biBitCount
        $bw.Write([uint32]0)           # biCompression = BI_RGB
        $bw.Write([uint32]($xorSize + $andSize)) # biSizeImage
        $bw.Write([int32]0); $bw.Write([int32]0) # ppm
        $bw.Write([uint32]0); $bw.Write([uint32]0) # clr used/important

        # XOR pixels, bottom-up
        for ($y = $h - 1; $y -ge 0; $y--) {
            $bw.Write($pixels, $y * $stride, $w * 4)
        }
        # AND mask, bottom-up; 1 = transparent
        $mask = New-Object byte[] $andSize
        for ($y = 0; $y -lt $h; $y++) {
            $srcRow = $y * $stride
            $dstRow = ($h - 1 - $y) * $maskRowBytes
            for ($x = 0; $x -lt $w; $x++) {
                $alpha = $pixels[$srcRow + $x * 4 + 3]
                if ($alpha -lt 128) {
                    $mask[$dstRow + [int][math]::Floor($x / 8)] = $mask[$dstRow + [int][math]::Floor($x / 8)] -bor (0x80 -shr ($x % 8))
                }
            }
        }
        $bw.Write($mask, 0, $mask.Length)
        $bw.Flush()
        return ,$ms.ToArray()
    } finally { $bw.Dispose(); $ms.Dispose() }
}

function Get-PngEntryBytes {
    param([System.Drawing.Bitmap]$Bitmap)
    $ms = New-Object System.IO.MemoryStream
    try {
        $Bitmap.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
        return ,$ms.ToArray()
    } finally { $ms.Dispose() }
}

# --- Build the four entries: 16/32/48 as BMP, 256 as PNG -------------------
$sizes = @(16, 32, 48, 256)
$entries = @()
foreach ($size in $sizes) {
    $bmp = New-IconBitmap $size
    try {
        if ($size -ge 256) {
            $entries += ,@{ Size = $size; Bytes = (Get-PngEntryBytes $bmp) }
        } else {
            $entries += ,@{ Size = $size; Bytes = (Get-BmpEntryBytes $bmp) }
        }
    } finally { $bmp.Dispose() }
}

# --- Assemble the ICO file ------------------------------------------------
$ico = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter($ico)
try {
    $w.Write([uint16]0)            # reserved
    $w.Write([uint16]1)            # type = icon
    $w.Write([uint16]$entries.Count)
    $offset = 6 + 16 * $entries.Count
    foreach ($e in $entries) {
        $dim = if ($e.Size -ge 256) { 0 } else { $e.Size }
        $w.Write([byte]$dim)       # width
        $w.Write([byte]$dim)       # height
        $w.Write([byte]0)          # color count
        $w.Write([byte]0)          # reserved
        $w.Write([uint16]1)        # planes
        $w.Write([uint16]32)       # bit count
        $w.Write([uint32]$e.Bytes.Length)
        $w.Write([uint32]$offset)
        $offset += $e.Bytes.Length
    }
    foreach ($e in $entries) { $w.Write($e.Bytes, 0, $e.Bytes.Length) }
    $w.Flush()
    [System.IO.File]::WriteAllBytes($icoPath, $ico.ToArray())
} finally { $w.Dispose(); $ico.Dispose() }

Write-Host ("Wrote {0} ({1:N0} bytes, sizes: {2})" -f $icoPath, (Get-Item $icoPath).Length, ($sizes -join '/'))
