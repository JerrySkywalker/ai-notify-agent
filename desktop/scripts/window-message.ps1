param([int]$Owner, [ValidateSet('close','tray','memory')] [string]$Action)
$ErrorActionPreference = 'Stop'
if ($Action -eq 'memory') {
    $processes = Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId
    $owned = [Collections.Generic.HashSet[int]]::new()
    [void]$owned.Add($Owner)
    do {
        $count = $owned.Count
        foreach ($entry in $processes) {
            if ($owned.Contains($entry.ParentProcessId)) { [void]$owned.Add($entry.ProcessId) }
        }
    } while ($count -ne $owned.Count)
    $active = @(Get-Process -Id @($owned) -ErrorAction SilentlyContinue)
    [pscustomobject]@{processes=$active.Count; working_set_bytes=($active | Measure-Object WorkingSet64 -Sum).Sum} | ConvertTo-Json -Compress
    exit
}
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class AINotifySmokeWindow {
    delegate bool Visit(IntPtr window, IntPtr extra);
    [DllImport("user32.dll")] static extern bool EnumWindows(Visit visit, IntPtr extra);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint owner);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, StringBuilder output, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder output, int size);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr window, uint message, IntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] struct IconId { public uint size; public IntPtr window; public uint id; public Guid guid; }
    [StructLayout(LayoutKind.Sequential)] struct Bounds { public int left, top, right, bottom; }
    [DllImport("shell32.dll")] static extern int Shell_NotifyIconGetRect(ref IconId id, out Bounds rect);
    [DllImport("user32.dll")] static extern bool GetCursorPos(out long point);
    public static bool Send(int owner, bool tray) {
        IntPtr match = IntPtr.Zero;
        EnumWindows((window, extra) => {
            uint actual;
            GetWindowThreadProcessId(window, out actual);
            if (actual != owner) return true;
            var text = new StringBuilder(256);
            if (tray) GetClassName(window, text, text.Capacity);
            else GetWindowText(window, text, text.Capacity);
            if (text.ToString() != (tray ? "tray_icon_app" : "AINotify") ||
                (!tray && !IsWindowVisible(window))) return true;
            match = window;
            return false;
        }, IntPtr.Zero);
        if (tray && match != IntPtr.Zero) {
            long point;
            var cursor = GetCursorPos(out point);
            int visibleId = 0;
            for (uint n = 1; n < 8; n++) {
                var id = new IconId { size = (uint)Marshal.SizeOf(typeof(IconId)), id = n, window = match };
                Bounds bounds;
                if (Shell_NotifyIconGetRect(ref id, out bounds) == 0) { visibleId = (int)n; break; }
            }
            Console.WriteLine("Shell tray icon ID {0}, cursor available: {1}", visibleId, cursor);
        }
        return match != IntPtr.Zero && PostMessage(match, tray ? 6002u : 0x10u, IntPtr.Zero, tray ? (IntPtr)0x202 : IntPtr.Zero);
    }
}
'@
if (-not [AINotifySmokeWindow]::Send($Owner, $Action -eq 'tray')) {
    throw "Could not send $Action to AINotify process $Owner."
}
