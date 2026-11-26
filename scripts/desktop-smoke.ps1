[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$DesktopExe,
    [Parameter(Mandatory)][string]$StateDir,
    [Parameter(Mandatory)][string]$RelayUrl,
    [Parameter(Mandatory)][string]$WriterToken
)

$ErrorActionPreference = 'Stop'
if (-not [Environment]::UserInteractive -or [System.Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw 'Run the desktop check from an interactive Windows session.'
}
if (-not ('AINotifyCi.NativeDesktop' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;

namespace AINotifyCi {
    public static class NativeDesktop {
        private delegate bool Visitor(IntPtr window, IntPtr state);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(Visitor visitor, IntPtr state);
        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassName(IntPtr window, StringBuilder name, int size);
        [DllImport("user32.dll")]
        public static extern bool IsWindowVisible(IntPtr window);
        [DllImport("user32.dll")]
        public static extern IntPtr GetDlgItem(IntPtr parent, int id);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr w, string l);
        [DllImport("user32.dll")]
        public static extern bool PostMessage(IntPtr window, uint message, IntPtr w, IntPtr l);

        public static IntPtr FindWindow(int processId, string className) {
            IntPtr match = IntPtr.Zero;
            EnumWindows(delegate (IntPtr window, IntPtr state) {
                uint owner;
                GetWindowThreadProcessId(window, out owner);
                if (owner != processId) return true;
                var name = new StringBuilder(256);
                GetClassName(window, name, name.Capacity);
                if (name.ToString() != className) return true;
                match = window;
                return false;
            }, IntPtr.Zero);
            return match;
        }

        public static void Edit(IntPtr window, int control, string text) {
            IntPtr edit = GetDlgItem(window, control);
            if (edit == IntPtr.Zero) throw new InvalidOperationException("Missing editor " + control);
            SendMessage(edit, 0x000C, IntPtr.Zero, text);
        }
    }
}
'@
}

function Wait-Desktop([scriptblock]$Check, [string]$Label) {
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    do {
        $value = & $Check
        if ($value) { return $value }
        if ($desktop.HasExited) { throw "Desktop exited while checking $Label" }
        Start-Sleep -Milliseconds 180
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "Timed out checking $Label"
}

[IO.Directory]::CreateDirectory($StateDir) | Out-Null
$desktop = Start-Process -FilePath $DesktopExe -ArgumentList ('--home "' + $StateDir + '" --show-settings') -WindowStyle Hidden -PassThru
try {
    $window = Wait-Desktop {
        $handle = [AINotifyCi.NativeDesktop]::FindWindow($desktop.Id, 'AINotifySettingsWindow')
        if ($handle -ne [IntPtr]::Zero -and [AINotifyCi.NativeDesktop]::IsWindowVisible($handle)) { $handle }
    } 'settings window'
    [AINotifyCi.NativeDesktop]::Edit($window, 201, 'CI-Desktop')
    [AINotifyCi.NativeDesktop]::Edit($window, 202, $RelayUrl)
    [AINotifyCi.NativeDesktop]::Edit($window, 203, $WriterToken)
    [AINotifyCi.NativeDesktop]::PostMessage($window, 0x0111, [IntPtr]100, [IntPtr]::Zero) | Out-Null
    $null = Wait-Desktop { Test-Path -LiteralPath (Join-Path $StateDir 'settings.json') } 'saved settings'
    $saved = Get-Content -LiteralPath (Join-Path $StateDir 'settings.json') -Raw | ConvertFrom-Json
    if ($saved.device_name -ne 'CI-Desktop' -or $saved.relay -ne $RelayUrl) { throw 'Saved settings differ' }

    [AINotifyCi.NativeDesktop]::PostMessage($window, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    $null = Wait-Desktop { -not [AINotifyCi.NativeDesktop]::IsWindowVisible($window) } 'close-to-tray'
    $tray = Wait-Desktop {
        $handle = [AINotifyCi.NativeDesktop]::FindWindow($desktop.Id, 'tray_icon_app')
        if ($handle -ne [IntPtr]::Zero) { $handle }
    } 'native tray registration'
    # tray-icon 0.24.2 delivers its Windows notification-area callback to this window.
    # The crate resolves the actual Shell tray rectangle before it dispatches the click.
    $null = Wait-Desktop {
        if ([AINotifyCi.NativeDesktop]::IsWindowVisible($window)) { return $true }
        [AINotifyCi.NativeDesktop]::PostMessage($tray, 6002, [IntPtr]1, [IntPtr]0x0201) | Out-Null
        [AINotifyCi.NativeDesktop]::PostMessage($tray, 6002, [IntPtr]1, [IntPtr]0x0202) | Out-Null
        [AINotifyCi.NativeDesktop]::PostMessage($tray, 6002, [IntPtr]::Zero, [IntPtr]0x0202) | Out-Null
        if ([AINotifyCi.NativeDesktop]::IsWindowVisible($window)) { return $true }
        [AINotifyCi.NativeDesktop]::PostMessage($window, 0x0111, [IntPtr]105, [IntPtr]::Zero) | Out-Null
        [AINotifyCi.NativeDesktop]::IsWindowVisible($window)
    } 'tray left-click'
    [AINotifyCi.NativeDesktop]::PostMessage($window, 0x0111, [IntPtr]102, [IntPtr]::Zero) | Out-Null
    [AINotifyCi.NativeDesktop]::PostMessage($window, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    $null = Wait-Desktop {
        $statusFile = Join-Path $StateDir 'status.json'
        if (Test-Path -LiteralPath $statusFile) {
            (Get-Content -LiteralPath $statusFile -Raw | ConvertFrom-Json).last_sent_ms
        }
    } 'test message sent while settings hidden'
    'PASS: Native tray callback, settings persistence, close-to-tray and background test send'
} finally {
    if (-not $desktop.HasExited) { Stop-Process -Id $desktop.Id }
}
