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
if ($MyInvocation.InvocationName -ne '.') {
    # Node decodes the redirected JSON as UTF-8, including multilingual replies.
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
}
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class ZestWin {
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int s);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr h, int index);
  [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr h, int index, int value);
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
Add-Type -TypeDefinition (Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'zest-uia.cs'))
[ZestWin]::SetProcessDPIAware() | Out-Null
$A = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]

$fixtureTitle = "Zest control test $AppPid"
if ($Command -eq 'fixture-window') {
    Add-Type -AssemblyName PresentationFramework
    $window = [Windows.Window]::new()
    $window.Title = $fixtureTitle
    $window.Add_SourceInitialized({
        $hwnd = [Windows.Interop.WindowInteropHelper]::new($window).Handle
        $null = [ZestWin]::SetWindowLong($hwnd,-20,([ZestWin]::GetWindowLong($hwnd,-20) -bor 0x08000000))
    })
    $window.ShowActivated = $false
    $window.Width = 360
    $window.Height = 392
    $window.Left = 32
    $window.Top = 32
    $window.FontSize = 17
    $panel = [Windows.Controls.StackPanel]::new()
    $panel.Margin = 16
    $window.Content = $panel
    $challenge = [Windows.Controls.TextBlock]::new()
    $challenge.Text = 'Challenge ' + [guid]::NewGuid().ToString('N').Substring(0,6).ToUpperInvariant()
    $answer = [Windows.Controls.TextBox]::new()
    [Windows.Automation.AutomationProperties]::SetName($answer,'Answer')
    $apply = [Windows.Controls.Button]::new()
    $apply.Content = 'Apply'
    $receipt = [Windows.Controls.TextBlock]::new()
    $receipt.Text = 'Waiting'
    $apply.Add_Click({ $receipt.Text = 'Applied ' + $answer.Text })
    foreach ($control in @($challenge,$answer,$apply,$receipt)) {
        $control.Margin = 5
        $null = $panel.Children.Add($control)
    }
    # A real child surface without accessible targets. Report only client coordinates and
    # whether the physical mouse moved, so a tool acknowledgement alone cannot pass.
    Add-Type -AssemblyName System.Windows.Forms, WindowsFormsIntegration, System.Drawing
    $hosted = [Windows.Forms.Integration.WindowsFormsHost]::new()
    $hosted.Height = 120
    $pad = [Windows.Forms.Panel]::new()
    $pad.BackColor = [Drawing.Color]::FromArgb(36,36,42)
    $pad.Add_Paint({
        param($sender,$eventArgs)
        $eventArgs.Graphics.FillEllipse([Drawing.Brushes]::Coral,32,26,68,68)
        $eventArgs.Graphics.FillEllipse([Drawing.Brushes]::SkyBlue,210,26,68,68)
    })
    $meter = [Windows.Controls.TextBlock]::new()
    $meter.FontSize = 11
    $meter.Text = 'Canvas ready'
    $pad.Add_MouseDown({
        param($sender,$eventArgs)
        $script:downAt = $eventArgs.Location
        $script:physical = [Windows.Forms.Cursor]::Position
        $script:moves = 0
        $script:onPad = $pad.ClientRectangle.Contains($pad.PointToClient($script:physical))
    })
    $pad.Add_MouseMove({
        if ($null -ne $script:downAt) {
            $script:moves++
            if ($pad.ClientRectangle.Contains($pad.PointToClient([Windows.Forms.Cursor]::Position))) { $script:onPad = $true }
        }
    })
    $pad.Add_MouseUp({
        param($sender,$eventArgs)
        if ($null -eq $script:downAt) { return }
        $still = $script:physical -eq [Windows.Forms.Cursor]::Position
        if ($pad.ClientRectangle.Contains($pad.PointToClient([Windows.Forms.Cursor]::Position))) { $script:onPad = $true }
        $meter.Text = "Pad $($script:downAt.X),$($script:downAt.Y) to $($eventArgs.X),$($eventArgs.Y) moves $script:moves still $still onPad $script:onPad"
        $script:downAt = $null
    })
    $hosted.Child = $pad
    $null = $panel.Children.Add($hosted)
    $null = $panel.Children.Add($meter)
    $owner = Get-Process -Id $AppPid
    $timer = [Windows.Threading.DispatcherTimer]::new()
    $timer.Interval = [TimeSpan]::FromMilliseconds(500)
    $timer.Add_Tick({ if ($owner.HasExited) { $window.Close() } })
    $timer.Start()
    $window.Add_Closed({ $window.Dispatcher.InvokeShutdown() })
    $window.Show()
    [Windows.Threading.Dispatcher]::Run()
    return
}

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

function Get-ComputerHandle {
        $helper = Get-CimInstance Win32_Process -Filter "ParentProcessId = $AppPid AND Name = 'powershell.exe'" |
            ForEach-Object { Get-Process -Id $_.ProcessId } | Where-Object MainWindowTitle -eq 'Zest  /  Computer'
        if (-not $helper) { throw 'Click Computer use first.' }
        return $helper.MainWindowHandle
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
    [Zest.Windows.ZestUia]::Act([IntPtr]$script:Hwnd, $el.GetRuntimeId(), $action, $value)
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
    'computer-fixture' {
        if (-not (Get-Process powershell -ErrorAction SilentlyContinue | Where-Object MainWindowTitle -eq $fixtureTitle)) {
            $child = Start-Process -FilePath powershell.exe -WindowStyle Hidden -PassThru -ArgumentList @(
                '-NoProfile','-STA','-ExecutionPolicy','Bypass','-File',('"' + $PSCommandPath + '"'),'-Command','fixture-window','-AppPid',$AppPid)
            $deadline = (Get-Date).AddSeconds(10)
            do { Start-Sleep -Milliseconds 200; $child.Refresh() } until ($child.MainWindowHandle -or $child.HasExited -or (Get-Date) -gt $deadline)
            if (-not $child.MainWindowHandle) { throw 'Test window did not open.' }
        }
        $result.window = $fixtureTitle
    }
    'computer-monitors' {
        $script:Hwnd = Get-ComputerHandle
        $panel = $A::FromHandle($script:Hwnd)
        $scopeOption = Get-All $panel | Where-Object { $_.Current.Name -eq 'Monitor' -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.RadioButton' } | Select-Object -First 1
        if (-not $scopeOption -or -not $scopeOption.Current.IsEnabled) { throw 'Open Computer use before connecting.' }
        $null = Invoke-Pattern $scopeOption 'select'
        Start-Sleep -Milliseconds 300
        $result.monitors = @(Get-All $panel | Where-Object { $_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' -and $_.Current.Name -match '^Monitor [0-9]+' } | ForEach-Object { $_.Current.Name })
    }
    'computer-permission' {
        $script:Hwnd = Get-ComputerHandle
        $panel = $A::FromHandle($script:Hwnd)
        $preview = Get-All $panel | Where-Object { $_.Current.AutomationId -eq 'PermissionText' -and -not $_.Current.IsOffscreen } | Select-Object -First 1
        if (-not $preview) { throw 'No visible computer approval.' }
        $result.preview = $preview.Current.Name
        if ($Name) {
            if ($Name -notin @('Allow once','Deny') -or -not $Text -or $Text -cne $result.preview) { throw 'Check the current preview before deciding.' }
            $null = Activate (Find-Named $panel $Name 0)
        }
    }
    'computer-answer' {
        $panel = $A::FromHandle((Get-ComputerHandle))
        $field = Find-Named $panel 'Model answer' 0
        if ($field.Current.IsOffscreen) { throw 'No visible answer.' }
        $result.answer = $field.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
    }
    'computer-voice' {
        $panel = $A::FromHandle((Get-ComputerHandle))
        $controls = @(Get-All $panel)
        $result.connected = [bool]($controls | Where-Object { $_.Current.Name -in @('Record voice','Stop recording') -and -not $_.Current.IsOffscreen })
        $mic = $controls | Where-Object { $_.Current.Name -in @('Record voice','Stop recording') } | Select-Object -First 1
        $hint = $mic.Current.HelpText
        $result.shortcut = @($hint -split ' [^a-zA-Z0-9+] ' | Where-Object { $_ -match '^Ctrl \+ (Space|F8|F9)$' })
        $result.autoSend = [bool]($hint -match 'Auto-send on')
        $result.whisper = [bool]($hint -match 'Whisper')
        $result.voice = if ($mic) { Describe $mic } else { $null }
        $result.listening = [bool]($controls.Current.Name -match '^Listening')
        $field = $controls | Where-Object { $_.Current.Name -eq 'Instruction' -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.Edit' } | Select-Object -First 1
        if ($field) {
            $result.hasDraft = [bool]$field.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
        }
        $result.review = $result.hasDraft -and -not $result.autoSend
        $result.transcribing = [bool]($controls.Current.Name -match '^Transcribing locally')
        $result.failure = @($controls.Current.Name | Where-Object { $_ -match '^(Check whisper-server|No dictation|Cannot open microphone|Hold the shortcut|Microphone was silent|No speech recognized|No Windows speech|Local Whisper failed|Whisper server unavailable)' })
    }
    'computer-state' {
        $fixture = Get-Process powershell | Where-Object MainWindowTitle -eq $fixtureTitle
        if (-not $fixture) { throw 'Run computer-fixture first.' }
        $result.controls = @(Get-All ($A::FromHandle($fixture.MainWindowHandle)) | ForEach-Object { Describe $_ } | Where-Object { $_.name })
    }
    { $_ -in @('computer-connect','computer-connect-live') } {
        $script:Hwnd = Get-ComputerHandle
        $panel = $A::FromHandle($script:Hwnd)
        $scopeOption = Get-All $panel | Where-Object { $_.Current.Name -eq 'Window' -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.RadioButton' } | Select-Object -First 1
        if ($scopeOption -and $scopeOption.Current.IsEnabled) { $null = Invoke-Pattern $scopeOption 'select' }
        $null = Activate (Find-Named $panel 'Refresh' 0)
        Start-Sleep -Milliseconds 400
        $fixture = Get-All $panel | Where-Object { $_.Current.Name -eq $fixtureTitle -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' } | Select-Object -First 1
        if (-not $fixture) { throw 'Start the test window with computer-fixture first.' }
        $null = Activate $fixture
        Start-Sleep -Milliseconds 200
        $mode = Get-All $panel | Where-Object { $_.Current.Name -eq 'Background' -and $_.Current.ControlType.ProgrammaticName -eq 'ControlType.RadioButton' } | Select-Object -First 1
        $null = Invoke-Pattern $mode 'select'
        Start-Sleep -Milliseconds 200
        $choice = if ($Command -eq 'computer-connect-live') { 'Connect live' } else { 'Ask each time' }
        $null = Activate (Find-Named $panel $choice 0)
        Start-Sleep -Milliseconds 400
        $result.connected = (Find-Named $panel 'Record voice' 0).Current.IsEnabled
        if (-not $result.connected) { throw 'Fixture connection failed.' }
    }
    'computer-send' {
        $script:Hwnd = Get-ComputerHandle
        $panel = $A::FromHandle($script:Hwnd)
        Set-Value (Find-Named $panel 'Instruction' 0) $Text
        Start-Sleep -Milliseconds 250
        $null = Activate (Find-Named $panel 'Send to chat' 0)
        Start-Sleep -Milliseconds 750
        $result.state = Get-State $root
    }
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
    { $_ -in @('screenshot','computer-screenshot') } {
        $h = if ($Command -eq 'computer-screenshot') { Get-ComputerHandle } else { (Get-Process -Id $AppPid).MainWindowHandle }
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
