param(
    [int]$Width = 1280,
    [int]$Height = 820,
    [string]$Out = "shot.png",
    [int]$WaitMs = 1500
)

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public class WinCapX {
    public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int t, bool repaint);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
"@
[WinCapX]::SetProcessDPIAware() | Out-Null

$pids = @(Get-Process easyimpact -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
if ($pids.Count -eq 0) { Write-Output "easyimpact is not running"; exit 1 }

# Выбираем окно приложения (заголовок EasyImpact), а не консоль процесса.
$script:best = [IntPtr]::Zero
$script:bestScore = -1
$cb = [WinCapX+EnumProc]{
    param($h, $l)
    $owner = 0
    [WinCapX]::GetWindowThreadProcessId($h, [ref]$owner) | Out-Null
    if ($script:pids -contains $owner -and [WinCapX]::IsWindowVisible($h)) {
        $rr = New-Object WinCapX+RECT
        [WinCapX]::GetWindowRect($h, [ref]$rr) | Out-Null
        $area = ($rr.Right - $rr.Left) * ($rr.Bottom - $rr.Top)
        $sb = New-Object System.Text.StringBuilder 256
        [WinCapX]::GetWindowText($h, $sb, 256) | Out-Null
        $title = $sb.ToString()
        $score = $area
        if ($title -eq "EasyImpact") { $score += 1000000000 }
        if ($score -gt $script:bestScore) {
            $script:bestScore = $score
            $script:best = $h
        }
    }
    return $true
}
[WinCapX]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null

$h = $script:best
if ($h -eq [IntPtr]::Zero) { Write-Output "no visible app window"; exit 1 }
[WinCapX]::ShowWindow($h, 9) | Out-Null
[WinCapX]::MoveWindow($h, 80, 60, $Width, $Height, $true) | Out-Null
[WinCapX]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds $WaitMs

$r = New-Object WinCapX+RECT
[WinCapX]::GetWindowRect($h, [ref]$r) | Out-Null
$w = $r.Right - $r.Left
$hgt = $r.Bottom - $r.Top
$bmp = New-Object System.Drawing.Bitmap $w, $hgt
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.Left, $r.Top, 0, 0, (New-Object System.Drawing.Size $w, $hgt))
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose()
$bmp.Dispose()
Write-Output "saved $Out (${w}x${hgt})"
