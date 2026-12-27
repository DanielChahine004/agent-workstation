param([string]$tag)
Add-Type -AssemblyName UIAutomationClient
$procs = @(Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -like "*$tag*" } | ForEach-Object { $_.ProcessId })
$root=[System.Windows.Automation.AutomationElement]::RootElement
$pc=New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty,[System.Windows.Automation.ControlType]::Button)
$nc=New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty,"Cancel")
$both=New-Object System.Windows.Automation.AndCondition($pc,$nc)
$pid0=0
$win=$null
$prev=$false
$sw=[System.Diagnostics.Stopwatch]::StartNew()
$epoch=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()-$sw.ElapsedMilliseconds
[Console]::Out.WriteLine("READY")
while($true){
  if($win -eq $null){
    $procs = @(Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -like "*$tag*" } | ForEach-Object { $_.ProcessId })
    if($procs.Count -eq 0){ Start-Sleep -Milliseconds 200; continue }
    foreach($w in $root.FindAll([System.Windows.Automation.TreeScope]::Children,[System.Windows.Automation.Condition]::TrueCondition)){ if($procs -contains $w.Current.ProcessId -and $w.Current.ClassName -eq 'Chrome_WidgetWin_1'){ $win=$w; break } }
  }
  $now=$false
  if($win -ne $null){ try { $now = ($win.FindFirst([System.Windows.Automation.TreeScope]::Descendants,$both) -ne $null) } catch { $win=$null } }
  if($now -ne $prev){ [Console]::Out.WriteLine(("{0} {1}" -f ($epoch+$sw.ElapsedMilliseconds), [int]$now)); $prev=$now }
}
