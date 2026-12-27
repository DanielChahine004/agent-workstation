param([string]$chrome="C:\Program Files\Google\Chrome\Application\chrome.exe", [string]$cases="enter,space,click-cancel,click-gap,click-body,click-open")
# 6a.7 + Away 4: with Chrome's own "Open handler?" dialog up (plain Chrome, scratch profile, the helper is NOT involved), what lands on Open?
# Input is made with SendInput (as Chrome Remote Desktop's touch-as-click and on-screen Enter would arrive); Chrome Remote Desktop itself is never opened.
$ErrorActionPreference='Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type @"
using System; using System.Runtime.InteropServices;
public class SI {
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx, dy; public uint mouseData, dwFlags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT { public ushort wVk, wScan; public uint dwFlags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Explicit)] public struct U { [FieldOffset(0)] public MOUSEINPUT mi; [FieldOffset(0)] public KEYBDINPUT ki; }
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public U u; }
  [DllImport("user32.dll", SetLastError=true)] static extern uint SendInput(uint n, INPUT[] i, int size);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] static extern int GetSystemMetrics(int i);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [StructLayout(LayoutKind.Sequential)] public struct PT { public int x, y; }
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(PT p);
  [DllImport("user32.dll")] static extern IntPtr GetAncestor(IntPtr h, uint f);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] static extern bool GetCursorPos(out PT p);
  [DllImport("user32.dll")] static extern bool SetCursorPos(int x,int y);
  static uint PidOf(IntPtr h){ uint p; GetWindowThreadProcessId(h, out p); return p; }
  /// true only if the foreground window belongs to the test Chrome (pid) -- input goes to the foreground window
  public static bool ForegroundIs(uint pid){ return PidOf(GetForegroundWindow())==pid; }
  /// true only if the top-level window under the point belongs to the test Chrome
  public static bool PointIs(int x,int y,uint pid){ PT p; p.x=x; p.y=y; IntPtr w=WindowFromPoint(p); return w!=IntPtr.Zero && PidOf(GetAncestor(w,2))==pid; }
  [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a, uint b, bool attach);
  [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
  [DllImport("user32.dll")] static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr h, int cmd);
  /// asks Windows to bring the test window to the front (attaching to the current foreground thread for the call)
  public static void Front(IntPtr h){
    uint fp; uint ft=GetWindowThreadProcessId(GetForegroundWindow(), out fp); uint me=GetCurrentThreadId();
    AttachThreadInput(me, ft, true); ShowWindow(h, 9); BringWindowToTop(h); SetForegroundWindow(h); AttachThreadInput(me, ft, false); }
  public static PT Cursor(){ PT p; GetCursorPos(out p); return p; }
  public static void Restore(PT p){ SetCursorPos(p.x,p.y); }
  public static void Key(ushort vk){ var a=new INPUT[2]; a[0].type=1; a[0].u.ki.wVk=vk; a[1].type=1; a[1].u.ki.wVk=vk; a[1].u.ki.dwFlags=2; if(SendInput(2,a,Marshal.SizeOf(typeof(INPUT)))!=2) throw new Exception("SendInput key failed"); }
  public static void Click(int x,int y){
    int w=GetSystemMetrics(0), h=GetSystemMetrics(1);
    var a=new INPUT[3];
    a[0].type=0; a[0].u.mi.dx=(int)((x+0.5)*65535.0/w); a[0].u.mi.dy=(int)((y+0.5)*65535.0/h); a[0].u.mi.dwFlags=0x8001; // move, absolute
    a[1].type=0; a[1].u.mi.dwFlags=0x0002; a[2].type=0; a[2].u.mi.dwFlags=0x0004;
    if(SendInput(3,a,Marshal.SizeOf(typeof(INPUT)))!=3) throw new Exception("SendInput mouse failed"); }
}
"@
[SI]::SetProcessDPIAware() | Out-Null
$base="$env:TEMP\h6akeys-$PID"; New-Item -ItemType Directory -Force $base | Out-Null
$scheme="f5-vpn-keys"; $key="HKCU:\Software\Classes\$scheme"
if(Test-Path $key){ throw "$key exists: not this test's" }
$log="$base\opened.txt"
Set-Content "$base\handler.cmd" "@echo %1>>`"$log`"" -Encoding ascii
New-Item $key -Force | Out-Null; Set-ItemProperty $key "(default)" "URL:$scheme"; Set-ItemProperty $key "URL Protocol" ""
New-Item "$key\shell\open\command" -Force | Out-Null; Set-ItemProperty "$key\shell\open\command" "(default)" "`"$base\handler.cmd`" `"%1`""
Set-Content "$base\keys.html" "<html><body><script>setTimeout(function(){location.href='${scheme}://x/?a=1'},700)</script>keys</body></html>" -Encoding ascii
$root=[System.Windows.Automation.AutomationElement]::RootElement
function Btns($win){
  $pc=New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty,[System.Windows.Automation.ControlType]::Button)
  $win.FindAll([System.Windows.Automation.TreeScope]::Descendants,$pc)
}
$results=@()
try {
 foreach($case in $cases.Split(',')){
  if(Test-Path $log){ Remove-Item $log }
  $prof="$base\prof-$case"
  $p=Start-Process $chrome -ArgumentList "--user-data-dir=`"$prof`"","--no-first-run","--no-default-browser-check","--window-position=50,50","--window-size=900,600","file:///$($base.Replace('\','/'))/keys.html" -PassThru
  $win=$null; $cancel=$null; $open=$null
  $t=[Diagnostics.Stopwatch]::StartNew()
  while($t.Elapsed.TotalSeconds -lt 25 -and $cancel -eq $null){
    Start-Sleep -Milliseconds 150
    $pids=@(Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -like "*h6akeys-$PID*prof-$case*" } | ForEach-Object { $_.ProcessId })
    foreach($w in $root.FindAll([System.Windows.Automation.TreeScope]::Children,[System.Windows.Automation.Condition]::TrueCondition)){
      if($pids -contains $w.Current.ProcessId -and $w.Current.ClassName -eq 'Chrome_WidgetWin_1'){
        foreach($b in (Btns $w)){ $n=$b.Current.Name; if($n -eq 'Cancel'){ $cancel=$b; $win=$w } elseif($n -like 'Open*' -and $n -notlike '*menu*'){ $open=$b } }
      }
    }
  }
  if($cancel -eq $null){ $results+="$case : NO DIALOG within 25 s (nothing was sent)" }
  else {
   Start-Sleep -Milliseconds 500
   $names=(Btns $win | ForEach-Object { $_.Current.Name + "@" + $_.Current.BoundingRectangle + " en=" + $_.Current.IsEnabled }) -join " ; "
   $focus = if($cancel.Current.HasKeyboardFocus){'Cancel'} elseif($open -and $open.Current.HasKeyboardFocus){'Open'} else {'neither'}
   [SI]::Front([IntPtr]$win.Current.NativeWindowHandle); Start-Sleep -Milliseconds 400
   $rc=$cancel.Current.BoundingRectangle; $ro= if($open){$open.Current.BoundingRectangle}else{$null}
   $mypid=[uint32]$win.Current.ProcessId
   $cur=[SI]::Cursor()
   $send={ param($kind,$x,$y)
     if(-not [SI]::ForegroundIs($mypid)){ return 'NOT SENT: the test Chrome is not the foreground window' }
     if($kind -eq 'click' -and -not [SI]::PointIs($x,$y,$mypid)){ return "NOT SENT: the window at $x,$y is not the test Chrome" }
     if($kind -eq 'click'){ [SI]::Click($x,$y); [SI]::Restore($cur) } else { [SI]::Key($x) }
     return 'sent' }
   $sent='n/a'
   switch($case){
    'enter' { $sent=& $send 'key' 0x0D 0 }
    'space' { $sent=& $send 'key' 0x20 0 }
    'click-cancel' { $sent=& $send 'click' ([int]($rc.X+$rc.Width/2)) ([int]($rc.Y+$rc.Height/2)) }
    'click-gap' { if($ro){ $gx=[int](($rc.X+$rc.Width+$ro.X)/2); if($ro.X -gt $rc.X){ $gx=[int](($rc.X+$rc.Width+$ro.X)/2) } else { $gx=[int](($ro.X+$ro.Width+$rc.X)/2) }; $sent=& $send 'click' $gx ([int]($rc.Y+$rc.Height/2)) } }
    'click-body' { $r=$win.Current.BoundingRectangle; $sent=& $send 'click' ([int]($rc.X+$rc.Width/2)) ([int]($rc.Y-60)) }
    'click-open' { if($ro){ $sent=& $send 'click' ([int]($ro.X+$ro.Width/2)) ([int]($ro.Y+$ro.Height/2)) } }
   }
   Start-Sleep -Seconds 2
   if($env:KEYS_SHOT){ & powershell -NoProfile -File "$PSScriptRoot\shot.ps1" | Out-Null }
   Start-Sleep -Seconds 2
   $started = if(Test-Path $log){ (Get-Content $log) -join ' ' } else { '' }
   $still = ($root.FindAll([System.Windows.Automation.TreeScope]::Children,[System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.ProcessId -eq $win.Current.ProcessId } | ForEach-Object { Btns $_ } | Where-Object { $_.Current.Name -eq 'Cancel' } | Measure-Object).Count
   $results+="$case : buttons=[$names] focus_at_sight=$focus input=$sent handler_started='$started' dialog_still_up=$($still -gt 0)"
  }
  Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -like "*h6akeys-$PID*prof-$case*" } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Seconds 2
 }
} finally {
  Remove-Item $key -Recurse -Force -ErrorAction SilentlyContinue
}
$results
"key gone: " + (-not (Test-Path $key))
