# Windows UI Automation driver for scripts/gpui-control.mjs. It reads and drives the native
# GPUI window through accessibility patterns only, never simulated keystrokes, so nothing can
# land in another window. Prints one JSON object.
param(
    [Parameter(Mandatory)][string]$Command,
    [Parameter(Mandatory)][int]$AppPid,
    [string]$Name = '',
    [string]$Text = '',
    [string]$Out = '',
    [int]$Nth = 0,
    [int]$TimeoutSeconds = 60
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class ZestWin {
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int s);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  public struct RECT { public int L, T, R, B; }
}
'@
# Records every change of the foreground window from a background thread, so a command can show
# that it left the user's window in front, even if something took it for a moment.
Add-Type @'
using System; using System.Collections.Generic; using System.Runtime.InteropServices;
using System.Text; using System.Threading;
public class ZestForegroundWindow {
  public long Hwnd; public int Pid; public int ParentPid; public string Process; public string Class; public long AtMs;
}
public static class ZestForeground {
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder name, int size);
  [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr h, uint command);
  [DllImport("kernel32.dll")] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
  [DllImport("ntdll.dll")] static extern int NtQueryInformationProcess(IntPtr h, int infoClass, ref BasicInfo info, int size, out int written);
  [StructLayout(LayoutKind.Sequential)] struct BasicInfo {
    public IntPtr ExitStatus; public IntPtr PebBaseAddress; public IntPtr AffinityMask; public IntPtr BasePriority;
    public IntPtr UniqueProcessId; public IntPtr InheritedFromUniqueProcessId;
  }
  static readonly List<ZestForegroundWindow> changes = new List<ZestForegroundWindow>();
  static readonly System.Diagnostics.Stopwatch clock = new System.Diagnostics.Stopwatch();
  static volatile bool running;
  static Thread thread;
  public static ZestForegroundWindow Before;

  static int ParentOf(uint pid) {
    IntPtr process = OpenProcess(0x1000, false, pid);
    if (process == IntPtr.Zero) return 0;
    BasicInfo info = new BasicInfo(); int written;
    int status = NtQueryInformationProcess(process, 0, ref info, Marshal.SizeOf(info), out written);
    CloseHandle(process);
    return status == 0 ? (int)info.InheritedFromUniqueProcessId : 0;
  }

  // Looked up at once: a window that takes the foreground for a moment may be gone by the end.
  static ZestForegroundWindow Describe(IntPtr h) {
    ZestForegroundWindow w = new ZestForegroundWindow();
    w.Hwnd = (long)h; w.AtMs = clock.ElapsedMilliseconds;
    if (h == IntPtr.Zero) return w;
    uint pid; GetWindowThreadProcessId(h, out pid);
    w.Pid = (int)pid; w.ParentPid = ParentOf(pid);
    StringBuilder name = new StringBuilder(256); GetClassNameW(h, name, name.Capacity); w.Class = name.ToString();
    try { w.Process = System.Diagnostics.Process.GetProcessById((int)pid).ProcessName; } catch (Exception) { w.Process = null; }
    return w;
  }

  public static void Start() {
    clock.Restart();
    IntPtr first = GetForegroundWindow();
    Before = Describe(first);
    running = true;
    thread = new Thread(delegate() {
      IntPtr last = first;
      while (running) {
        IntPtr now = GetForegroundWindow();
        if (now != last) { last = now; ZestForegroundWindow w = Describe(now); lock (changes) changes.Add(w); }
        Thread.Sleep(15);
      }
    });
    thread.IsBackground = true;
    thread.Start();
  }

  public static ZestForegroundWindow[] Stop() {
    running = false;
    if (thread != null) thread.Join();
    lock (changes) return changes.ToArray();
  }

  public static long Current() { return (long)GetForegroundWindow(); }

  // Whether `upper` comes before `lower` in the z-order, that is, covers it where they overlap.
  public static bool IsAbove(long upper, long lower) {
    IntPtr next = new IntPtr(upper);
    while ((next = GetWindow(next, 2)) != IntPtr.Zero) { if ((long)next == lower) return true; }
    return false;
  }
}
'@
# Pattern methods (Invoke, SetValue, Select, Toggle, Expand, Collapse) go through UI Automation's
# COM client with AutoSetFocus off. By default every one of them first sets focus to its element,
# and that brings the element's window to the foreground; the managed client cannot turn it off.
# Vtable slots follow UIAutomationClient.h.
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class ZestUia {
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int PutBool(IntPtr self, int value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetBool(IntPtr self, out int value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int FromHandle(IntPtr self, IntPtr hwnd, out IntPtr element);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int PropertyCondition(IntPtr self, int property, [MarshalAs(UnmanagedType.Struct)] object value, out IntPtr condition);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Find(IntPtr self, int scope, IntPtr condition, out IntPtr found);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Pattern(IntPtr self, int pattern, out IntPtr result);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Call(IntPtr self);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CallText(IntPtr self, [MarshalAs(UnmanagedType.BStr)] string value);
  [DllImport("ole32.dll")] static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, int context, ref Guid iid, out IntPtr result);

  // The method at `index` in an interface's own list, after IUnknown's three.
  static T Method<T>(IntPtr com, int index) where T : class {
    IntPtr table = Marshal.ReadIntPtr(com);
    return (T)(object)Marshal.GetDelegateForFunctionPointer(Marshal.ReadIntPtr(table, (3 + index) * IntPtr.Size), typeof(T));
  }
  static void Check(int hr) { if (hr < 0) Marshal.ThrowExceptionForHR(hr); }

  static IntPtr automation;
  // CUIAutomation8 as IUIAutomation2, with put_AutoSetFocus (method 56) set to FALSE.
  public static IntPtr Automation() {
    if (automation != IntPtr.Zero) return automation;
    Guid clsid = new Guid("e22ad333-b25f-460c-83d0-0581107395c9");
    Guid iid = new Guid("34723aff-0c9d-49d0-9896-7ab52df8cd8a");
    IntPtr created;
    Check(CoCreateInstance(ref clsid, IntPtr.Zero, 1, ref iid, out created));
    Check(Method<PutBool>(created, 56)(created, 0));
    automation = created;
    return automation;
  }
  public static bool AutoSetFocus() { IntPtr a = Automation(); int value; Check(Method<GetBool>(a, 55)(a, out value)); return value != 0; }

  // The element with this runtime id in the window: ElementFromHandle (3), CreatePropertyCondition
  // (20) on UIA_RuntimeIdPropertyId, then IUIAutomationElement::FindFirst (2) over the subtree.
  public static IntPtr Element(IntPtr hwnd, int[] runtimeId) {
    IntPtr a = Automation(), root, condition, found;
    Check(Method<FromHandle>(a, 3)(a, hwnd, out root));
    try {
      Check(Method<PropertyCondition>(a, 20)(a, 30000, runtimeId, out condition));
      try { Check(Method<Find>(root, 2)(root, 7, condition, out found)); }
      finally { Marshal.Release(condition); }
    } finally { Marshal.Release(root); }
    if (found == IntPtr.Zero) throw new InvalidOperationException("The element is no longer in the window.");
    return found;
  }

  // IUIAutomationElement::GetCurrentPattern (13), as the pattern's own interface.
  static IntPtr PatternOf(IntPtr element, int pattern, string iid) {
    IntPtr unknown;
    Check(Method<Pattern>(element, 13)(element, pattern, out unknown));
    if (unknown == IntPtr.Zero) throw new InvalidOperationException("The element does not support that pattern.");
    try { Guid id = new Guid(iid); IntPtr typed; Check(Marshal.QueryInterface(unknown, ref id, out typed)); return typed; }
    finally { Marshal.Release(unknown); }
  }

  public static void Act(IntPtr hwnd, int[] runtimeId, string action, string value) {
    IntPtr element = Element(hwnd, runtimeId);
    try {
      IntPtr pattern;
      int index = 0;
      switch (action) {
        case "invoke": pattern = PatternOf(element, 10000, "fb377fbe-8ea6-46d5-9c73-6499642d3059"); break;
        case "setvalue": pattern = PatternOf(element, 10002, "a94cd8b1-0844-4cd6-9d2d-640537ab39e9"); break;
        case "expand": pattern = PatternOf(element, 10005, "619be086-1f4e-4ee4-bafa-210128738730"); break;
        case "collapse": pattern = PatternOf(element, 10005, "619be086-1f4e-4ee4-bafa-210128738730"); index = 1; break;
        case "select": pattern = PatternOf(element, 10010, "a8efa66a-0fda-421a-9194-38021f3578ea"); break;
        case "toggle": pattern = PatternOf(element, 10015, "94cf8058-9b8d-4ab9-8bfd-4cd0a33c8c70"); break;
        default: throw new ArgumentException("Unknown action: " + action);
      }
      try {
        if (action == "setvalue") Check(Method<CallText>(pattern, 0)(pattern, value));
        else Check(Method<Call>(pattern, index)(pattern));
      } finally { Marshal.Release(pattern); }
    } finally { Marshal.Release(element); }
  }
}
'@
[ZestWin]::SetProcessDPIAware() | Out-Null
$A = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]

# Watch the foreground window for the whole command, from before the window is looked up.
if ($MyInvocation.InvocationName -ne '.') {
    [ZestForeground]::Start()
    if ($Command -eq 'start') {
        # gpui-control.mjs launches the app once this line is out, then sends its process id.
        [Console]::Out.WriteLine('watching')
        [Console]::Out.Flush()
        $AppPid = [int][Console]::In.ReadLine()
    }
}

function Format-Window($w) {
    [ordered]@{ process = $w.Process; pid = $w.Pid; class = $w.Class; atMs = $w.AtMs; app = ($w.Pid -ne 0 -and ($w.Pid -eq $AppPid -or $w.ParentPid -eq $AppPid)) }
}

# What happened to the foreground window during the command. Actions wait a moment first, so a
# window that the app or one of its child processes shows afterwards is caught too.
function Get-ForegroundReport {
    $settle = @{ start = 1500; send = 750; click = 750; type = 750 }[$Command]
    if ($settle) { Start-Sleep -Milliseconds $settle }
    $changes = @([ZestForeground]::Stop() | ForEach-Object { Format-Window $_ })
    $main = [long](Get-Process -Id $AppPid -ErrorAction SilentlyContinue).MainWindowHandle
    $now = [ZestForeground]::Current()
    [ordered]@{
        kept = $changes.Count -eq 0
        takenByApp = @($changes | Where-Object { $_.app }).Count -gt 0
        appInFront = if ($main -and $now -and $now -ne $main) { [ZestForeground]::IsAbove($main, $now) } else { $null }
        before = Format-Window ([ZestForeground]::Before)
        changes = $changes
    }
}

function Get-Root {
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        $h = (Get-Process -Id $AppPid -ErrorAction Stop).MainWindowHandle
        if ($h -ne 0) { $script:Hwnd = $h; return $A::FromHandle($h) }
        Start-Sleep -Milliseconds 200
    }
    throw 'The Zest window did not appear.'
}

function Get-All($root) {
    # AccessKit builds its tree on the first client query.
    $root.FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
}

function Describe($el) {
    $c = $el.Current
    $node = [ordered]@{ role = $c.ControlType.ProgrammaticName -replace '^ControlType\.', ''; name = $c.Name }
    $patterns = $el.GetSupportedPatterns()
    foreach ($p in $patterns) {
        switch ($p.ProgrammaticName) {
            'ValuePatternIdentifiers.Pattern' { $node.value = $el.GetCurrentPattern($p).Current.Value }
            'TogglePatternIdentifiers.Pattern' { $node.toggled = "$($el.GetCurrentPattern($p).Current.ToggleState)" }
            'SelectionItemPatternIdentifiers.Pattern' { $node.selected = $el.GetCurrentPattern($p).Current.IsSelected }
            'ExpandCollapsePatternIdentifiers.Pattern' { $node.expanded = "$($el.GetCurrentPattern($p).Current.ExpandCollapseState)" }
        }
    }
    if (-not $c.IsEnabled) { $node.disabled = $true }
    $node
}

function Find-Named($root, [string]$name, [int]$nth) {
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
        $matches = @(Get-All $root | Where-Object { $_.Current.Name -eq $name })
        if ($matches.Count -gt $nth) { return $matches[$nth] }
        Start-Sleep -Milliseconds 250
    }
    $buttons = @(Get-All $root | Where-Object { $_.Current.ControlType.ProgrammaticName -match 'Button|TabItem|RadioButton|CheckBox' } |
        ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique)
    throw "No element named '$name'. Controls on screen: $($buttons -join ', ')"
}

# Runs a pattern method without setting focus first (see ZestUia), so Zest stays behind.
function Invoke-Pattern($el, [string]$action, [string]$value = $null) {
    [ZestUia]::Act([IntPtr]$script:Hwnd, $el.GetRuntimeId(), $action, $value)
    $action
}

function Set-Value($el, [string]$value) { $null = Invoke-Pattern $el 'setvalue' $value }

function Activate($el) {
    $patterns = $el.GetSupportedPatterns().ProgrammaticName
    if ($patterns -contains 'InvokePatternIdentifiers.Pattern') { return Invoke-Pattern $el 'invoke' }
    if ($patterns -contains 'SelectionItemPatternIdentifiers.Pattern') { return Invoke-Pattern $el 'select' }
    if ($patterns -contains 'TogglePatternIdentifiers.Pattern') { return Invoke-Pattern $el 'toggle' }
    # Transcript rows that open and close (a tool step, a "Worked for ..." fold).
    if ($patterns -contains 'ExpandCollapsePatternIdentifiers.Pattern') {
        $pattern = $el.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
        if ($pattern.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Collapsed) {
            return Invoke-Pattern $el 'expand'
        }
        return Invoke-Pattern $el 'collapse'
    }
    throw "'$($el.Current.Name)' cannot be activated through UI Automation."
}

function Get-Composer($root) {
    $edit = Get-All $root | Where-Object {
        $_.Current.ControlType.ProgrammaticName -eq 'ControlType.Edit' -and ($_.Current.Name -eq 'Message' -or $_.Current.Name -like 'Ask about this project*')
    } | Select-Object -First 1
    if (-not $edit) { throw 'The message box is not on screen. Open a chat first.' }
    $edit
}

function Get-State($root) {
    $all = @(Get-All $root)
    $rows = @($all | Where-Object { $_.Current.ControlType.ProgrammaticName -eq 'ControlType.ListItem' } | ForEach-Object { $_.Current.Name })
    $names = @($all | ForEach-Object { $_.Current.Name })
    $composer = $all | Where-Object { $_.Current.ControlType.ProgrammaticName -eq 'ControlType.Edit' -and $_.Current.Name -eq 'Message' } | Select-Object -First 1
    [ordered]@{
        turnRunning = $names -contains 'Stop response'
        needsInput = ($names -contains 'Allow once') -or ($names -contains 'Dismiss question')
        messageCount = $rows.Count
        lastMessage = if ($rows.Count) { $rows[-1] } else { $null }
        composer = if ($composer) { $composer.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value } else { $null }
        tabs = @($all | Where-Object { $_.Current.ControlType.ProgrammaticName -eq 'ControlType.TabItem' } | ForEach-Object { $_.Current.Name })
    }
}

# The transcript is a virtualized list: UI Automation sees only the rows on screen, so in a chat
# longer than the window the row count stops growing. A sent turn has ended when it is not running
# and the last row changed, or when it was seen running and has stopped.
function Test-TurnEnded($before, $state, [bool]$sawRunning) {
    if ($state.turnRunning) { return $false }
    $sawRunning -or $state.messageCount -gt $before.messageCount -or $state.lastMessage -cne $before.lastMessage
}

# Dot-sourcing loads the functions above without a window, for scripts/gpui-control.test.mjs.
if ($MyInvocation.InvocationName -eq '.') { return }

$root = Get-Root
$null = Get-All $root
$result = [ordered]@{ ok = $true; command = $Command }
switch ($Command) {
    'snapshot' {
        $result.nodes = @(Get-All $root | ForEach-Object { Describe $_ } | Where-Object { $_.name })
    }
    'inspect' { $result.state = Get-State $root }
    'start' { $result.state = Get-State $root }
    'messages' {
        $result.messages = @(Get-All $root | Where-Object { $_.Current.ControlType.ProgrammaticName -eq 'ControlType.ListItem' } | ForEach-Object { $_.Current.Name })
    }
    'click' { $result.action = Activate (Find-Named $root $Name $Nth); Start-Sleep -Milliseconds 400; $result.state = Get-State $root }
    'type' {
        # With -Name, type into that field (matched by accessible name) instead of the message box.
        $field = if ($Name) { Find-Named $root $Name $Nth } else { Get-Composer $root }
        Set-Value $field $Text
        $result.state = Get-State $root
    }
    'send' {
        $before = Get-State $root
        Set-Value (Get-Composer $root) $Text
        Start-Sleep -Milliseconds 300
        $null = Activate (Find-Named $root 'Send' 0)
        $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
        $sawRunning = $false
        do {
            Start-Sleep -Milliseconds 400
            $state = Get-State $root
            if ($state.turnRunning) { $sawRunning = $true }
            $settled = Test-TurnEnded $before $state $sawRunning
        } until ($settled -or $state.needsInput -or (Get-Date) -gt $deadline)
        $result.state = $state
        if (-not $settled -and -not $state.needsInput) { $result.ok = $false; $result.error = "The turn did not finish within $TimeoutSeconds s." }
    }
    'wait-settle' {
        $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
        do { Start-Sleep -Milliseconds 400; $state = Get-State $root } until (-not $state.turnRunning -or (Get-Date) -gt $deadline)
        $result.state = $state
        if ($state.turnRunning) { $result.ok = $false; $result.error = "Still working after $TimeoutSeconds s." }
    }
    'screenshot' {
        $h = (Get-Process -Id $AppPid).MainWindowHandle
        $r = New-Object ZestWin+RECT
        [ZestWin]::DwmGetWindowAttribute($h, 9, [ref]$r, 16) | Out-Null
        $bmp = New-Object System.Drawing.Bitmap ($r.R - $r.L), ($r.B - $r.T)
        # PrintWindow renders Zest's own window, so other windows on top of it never appear in
        # the image. PW_RENDERFULLCONTENT (2) includes GPU-drawn content.
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        $dc = $g.GetHdc()
        $ok = [ZestWin]::PrintWindow($h, $dc, 2)
        $g.ReleaseHdc($dc)
        $g.Dispose()
        if (-not $ok) { throw 'PrintWindow could not render the Zest window.' }
        $bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
        $result.file = $Out
    }
    default { throw "Unknown command: $Command" }
}
$result.foreground = Get-ForegroundReport
if ($result.foreground.takenByApp) {
    $result.ok = $false
    $result.error = (@($result.error, 'Zest took the foreground window from the app in front; --no-focus must leave it alone.') | Where-Object { $_ }) -join ' '
}
$result | ConvertTo-Json -Depth 6 -Compress
