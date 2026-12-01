param([int]$Owner, [ValidateSet('close','tray','memory','frame','restore','narrow')] [string]$Action)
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
    [DllImport("user32.dll")] static extern bool IsIconic(IntPtr window);
    [DllImport("user32.dll")] static extern bool IsZoomed(IntPtr window);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr window, out Bounds rect);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern bool ShowWindowAsync(IntPtr window, int command);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string windowClass, string title);
    [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr w, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, StringBuilder output, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder output, int size);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr window, uint message, IntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] struct IconId { public uint size; public IntPtr window; public uint id; public Guid guid; }
    [StructLayout(LayoutKind.Sequential)] struct Bounds { public int left, top, right, bottom; }
    [DllImport("shell32.dll")] static extern int Shell_NotifyIconGetRect(ref IconId id, out Bounds rect);
    [DllImport("user32.dll")] static extern bool GetCursorPos(out long point);
    static IntPtr Find(int owner, bool tray) {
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
        return match;
    }
    public static string Frame(int owner) {
        var window = Find(owner, false);
        if (window == IntPtr.Zero) throw new InvalidOperationException("Main window unavailable");
        var hitTarget = FindWindowEx(window, IntPtr.Zero, "AINotifySnapButton", null);
        var hit = hitTarget == IntPtr.Zero ? -1 : SendMessage(hitTarget, 0x84, IntPtr.Zero, IntPtr.Zero).ToInt32();
        Bounds client;
        if (!GetClientRect(window, out client)) throw new InvalidOperationException("Missing client rectangle");
        return String.Format("{{\"maximized\":{0},\"minimized\":{1},\"snap_hit\":{2},\"width\":{3},\"dpi\":{4}}}",
            IsZoomed(window).ToString().ToLowerInvariant(), IsIconic(window).ToString().ToLowerInvariant(), hit, client.right, GetDpiForWindow(window));
    }
    public static bool Resize(int owner, bool narrow) {
        var window = Find(owner, false);
        if (window == IntPtr.Zero) return false;
        if (!narrow) return ShowWindowAsync(window, 9);
        SetThreadDpiAwarenessContext((IntPtr)(-4)); // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
        uint dpi = GetDpiForWindow(window);
        return SetWindowPos(window, IntPtr.Zero, 0, 0, (int)(500 * dpi / 96), (int)(500 * dpi / 96), 0x16);
    }
    public static bool Send(int owner, bool tray) {
        var match = Find(owner, tray);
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
if ($Action -eq 'frame') { [AINotifySmokeWindow]::Frame($Owner); exit }
if ($Action -in 'restore','narrow') {
    if (![AINotifySmokeWindow]::Resize($Owner, $Action -eq 'narrow')) { throw "Could not $Action AINotify process $Owner." }
    exit
}
if (-not [AINotifySmokeWindow]::Send($Owner, $Action -eq 'tray')) {
    throw "Could not send $Action to AINotify process $Owner."
}
