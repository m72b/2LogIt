# Installs, updates and uninstalls 2LogIt for real, with its engine running.
#   test-install.ps1 -Installer <2LogIt_x.y.z_x64-setup.exe> [-Picture <file.png>]
# Only for the throwaway Windows machines of GitHub Actions: it installs into this Windows
# account and deletes the 2LogIt data in it.
param([Parameter(Mandatory)][string]$Installer, [string]$Picture)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
  throw 'This test deletes 2LogIt data. It only runs on a GitHub-hosted machine.'
}

$dir = "$env:LOCALAPPDATA\2LogIt"
$config = "$env:APPDATA\2LogIt"
$engine = "$dir\2logit-engine.exe"
$database = "$dir\2logit.db"
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$appKey = 'HKCU:\Software\2LogIt'
$chromeKey = 'HKCU:\Software\Google\Chrome\NativeMessagingHosts\app.twologit.browser'
$edgeKey = 'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\app.twologit.browser'
if (Test-Path $dir) { throw "$dir exists already" }

function Check([bool]$ok, [string]$what) {
  if (-not $ok) { throw "FAILED: $what" }
  Write-Host "ok   $what"
}
function Invoke-Setup([string]$program, [string]$arguments) {
  $p = Start-Process $program -ArgumentList $arguments -PassThru
  $null = $p.Handle # or ExitCode stays empty
  if (-not $p.WaitForExit(120000)) { throw "$program $arguments did not finish" }
  if ($null -eq $p.ExitCode) { throw "$program $arguments gave no exit code" }
  $p.ExitCode
}
function Wait-Until([scriptblock]$condition, [int]$seconds = 20) {
  $end = (Get-Date).AddSeconds($seconds)
  while (-not (& $condition)) {
    if ((Get-Date) -gt $end) { return $false }
    Start-Sleep -Milliseconds 200
  }
  $true
}
function Get-Engine { Get-Process 2logit-engine -ErrorAction SilentlyContinue | Where-Object Path -eq $engine }
function Get-Dashboard { Get-Process 2logit-dashboard -ErrorAction SilentlyContinue | Where-Object Path -eq "$dir\2logit-dashboard.exe" }
function Get-LogText {
  (Get-ChildItem "$dir\logs" -File -ErrorAction SilentlyContinue | ForEach-Object {
    $s = [IO.File]::Open($_.FullName, 'Open', 'Read', 'ReadWrite,Delete')
    try { (New-Object IO.StreamReader($s)).ReadToEnd() } finally { $s.Dispose() }
  }) -join "`n"
}
function Get-Count([string]$text) { [regex]::Matches((Get-LogText), [regex]::Escape($text)).Count }
function Start-Engine {
  $before = Get-Count 'IPC server listening'
  Start-Process $engine
  Check (Wait-Until { (Get-Count 'IPC server listening') -gt $before }) 'the engine runs'
}
function Read-Database([string]$sql) {
  $script = 'const {DatabaseSync}=require("node:sqlite");const d=new DatabaseSync(process.argv[1],{readOnly:true});console.log(Object.values(d.prepare(process.argv[2]).get())[0])'
  $value = node --no-warnings -e $script $database $sql
  if ($LASTEXITCODE -ne 0) { throw 'could not read the database' }
  $value
}
# As the app sets them up on its first start.
function Set-Registrations {
  if (-not (Test-Path $runKey)) { New-Item $runKey -Force | Out-Null } # missing on a fresh account
  Set-ItemProperty $runKey '2LogIt' "`"$engine`" --autostart"
  New-Item $appKey -Force | Out-Null
  Set-ItemProperty $appKey 'AutostartInitialized' 1 -Type DWord
  Set-ItemProperty $appKey 'UpdateCheckDaily' 1 -Type DWord
  Set-ItemProperty $appKey 'UpdateLastCheck' ([DateTimeOffset]::UtcNow.ToUnixTimeSeconds().ToString())
  New-Item $chromeKey -Force -Value "$dir\browser\native-chrome.json" | Out-Null
  New-Item $edgeKey -Force -Value 'C:\someone\else.json' | Out-Null
  New-Item "$dir\browser" -ItemType Directory -Force | Out-Null
  Set-Content "$dir\browser\native-chrome.json" '{}'
}
function Get-Run { (Get-ItemProperty $runKey).'2LogIt' }

Write-Host "explorer: $([bool](Get-Process explorer -ErrorAction SilentlyContinue)); session: $((Get-Process -Id $PID).SessionId)"
whoami /groups | Select-String 'Mandatory Label' | ForEach-Object { Write-Host $_.Line }

Write-Host '--- first installation'
Check ((Invoke-Setup $Installer '/S') -eq 0) 'installs'
Check ((Test-Path $engine) -and (Test-Path "$dir\2logit-dashboard.exe")) 'both programs are there'
Check ((Test-Path "$dir\LICENSE.txt") -and (Test-Path "$dir\THIRD-PARTY-NOTICES.txt")) 'with the licences'
Check (-not (Get-Engine)) 'a first installation starts nothing by itself'
Set-Registrations
Start-Engine
$device = Read-Database 'SELECT id FROM devices LIMIT 1'
Check ([bool]$device) 'the database is in use'

Write-Host '--- installing over the running copy'
$old = (Get-Engine).Id
$stops = Get-Count 'IPC shutdown request received'
$ends = Get-Count 'engine stopped'
Check ((Invoke-Setup $Installer '/S') -eq 0) 'installs over a running engine'
Check (-not (Get-Process -Id $old -ErrorAction SilentlyContinue)) 'the old engine ended'
Check ((Get-Count 'IPC shutdown request received') -eq $stops + 1) 'it was asked to stop'
Check ((Get-Count 'engine stopped') -eq $ends + 1) 'it saved its entries and closed the database'
Check (Wait-Until { [bool](Get-Engine) }) 'the engine runs again'
Check ((Get-Run) -eq "`"$engine`" --autostart") 'it still starts at sign-in'
Check ((Read-Database 'SELECT id FROM devices LIMIT 1') -eq $device) 'the history is the same'

Write-Host '--- a file that stays in use'
Check (Wait-Until { (Get-Count 'IPC server listening') -ge 2 }) 'the new engine is ready'
Get-Engine | Stop-Process -Force
Check (Wait-Until { -not (Get-Engine) }) 'no engine'
# The installer writes this one anew every time.
$before = (Get-Item "$dir\uninstall.exe").LastWriteTimeUtc
$lock = [IO.File]::Open($engine, 'Open', 'Read', 'Read')
try { $code = Invoke-Setup $Installer '/S' } finally { $lock.Dispose() }
Check ($code -ne 0) 'the installer reports the failure'
Check ((Get-Item "$dir\uninstall.exe").LastWriteTimeUtc -eq $before) 'and replaces nothing'
Check (Wait-Until { [bool](Get-Engine) }) 'the engine is started again after the failure'

Write-Host '--- the same version again without questions: Tauri uninstalls it first'
Check (Wait-Until { (Get-Count 'IPC server listening') -ge 3 }) 'the engine is ready'
$old = (Get-Engine).Id
$before = (Get-Item "$dir\uninstall.exe").LastWriteTimeUtc
Check ((Invoke-Setup $Installer '/P') -eq 0) 'installs'
Check ((Get-Item "$dir\uninstall.exe").LastWriteTimeUtc -ne $before) 'the programs are replaced'
Check (-not (Get-Process -Id $old -ErrorAction SilentlyContinue)) 'the old engine ended'
Check (Wait-Until { [bool](Get-Engine) }) 'the engine runs again'
Check ([bool](Get-Run) -and [bool](Get-ItemProperty $appKey).AutostartInitialized -and (Test-Path $chromeKey) -and (Test-Path "$dir\browser")) 'the settings stay'
Check ((Read-Database 'SELECT id FROM devices LIMIT 1') -eq $device) 'the history is the same'
Check (Wait-Until { (Get-Count 'IPC server listening') -ge 4 }) 'the new engine is ready'

Write-Host '--- as the app starts it for an update, after copying the database'
$copy = Start-Process $engine -ArgumentList '--setup-backup' -PassThru
$null = $copy.Handle
Check ($copy.WaitForExit(60000) -and $copy.ExitCode -eq 0) 'the database is copied beside the running engine'
Check (@(Get-ChildItem "$dir\2logit.db.before-app-update-*").Count -eq 1) 'there is one copy'
$old = (Get-Engine).Id
$starts = Get-Count 'IPC server listening'
Check ((Invoke-Setup $Installer '/P /UPDATE /R') -eq 0) 'installs'
Check (-not (Get-Process -Id $old -ErrorAction SilentlyContinue)) 'the old engine ended'
Check (Wait-Until { (Get-Count 'IPC server listening') -gt $starts }) 'the engine runs again'
Check (Wait-Until { [bool](Get-Dashboard) }) 'the dashboard opens again'
Check ([bool](Get-Run) -and (Get-ItemProperty $appKey).UpdateCheckDaily -eq 1) 'the settings stay'
Check (Wait-Until { (Get-Dashboard).MainWindowTitle -eq '2LogIt' }) 'its window is open'
# What a screen reader sees, so the page itself is there and not only a window.
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
function Get-WindowNames {
  $window = [Windows.Automation.AutomationElement]::FromHandle((Get-Dashboard).MainWindowHandle)
  @($window.FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
}
$loaded = Wait-Until { $names = Get-WindowNames; ($names -contains 'Home') -and ($names -contains 'Settings') } 40
Write-Host "in the window: $((Get-WindowNames | Select-Object -Unique -First 40) -join ' | ')"
Check $loaded 'the page is loaded'
Start-Sleep -Seconds 4
Check ([bool](Get-Dashboard) -and (Get-Dashboard).Responding) 'and it stays open and answers'
if ($Picture) {
  Add-Type -AssemblyName System.Windows.Forms, System.Drawing
  $screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
  $image = [Drawing.Bitmap]::new($screen.Width, $screen.Height)
  [Drawing.Graphics]::FromImage($image).CopyFromScreen($screen.Location, [Drawing.Point]::Empty, $screen.Size)
  $image.Save($Picture, [Drawing.Imaging.ImageFormat]::Png)
}
Get-Dashboard | Stop-Process -Force
Check (Wait-Until { -not (Get-Dashboard) }) 'the dashboard is closed for the next step'

Write-Host '--- the old version uninstalled first, as part of an update'
$env:TWOLOGIT_SETUP_UPGRADE = '1'
# With _?= the uninstaller runs in place, so its end can be awaited.
try { $code = Invoke-Setup "$dir\uninstall.exe" "/S _?=$dir" } finally { Remove-Item Env:TWOLOGIT_SETUP_UPGRADE }
Check ($code -eq 0) 'uninstalls'
Check (-not (Get-Engine) -and -not (Test-Path $engine)) 'the engine is stopped and gone'
Check ([bool](Get-Run) -and (Test-Path $appKey) -and (Test-Path $chromeKey)) 'the settings stay for the new version'
Check (Test-Path $database) 'the history stays'
Check ((Invoke-Setup $Installer '/S') -eq 0) 'installs again'
Start-Engine

Write-Host '--- uninstalling'
$null = New-Item -ItemType Directory -Force "$dir\pictures"
Set-Content "$dir\pictures\o-test" 'a saved cover'
Check ((Invoke-Setup "$dir\uninstall.exe" "/S _?=$dir") -eq 0) 'uninstalls a running copy'
Check (-not (Get-Engine)) 'the engine is stopped'
Check (-not (Test-Path $engine) -and -not (Test-Path "$dir\2logit-dashboard.exe") -and -not (Test-Path "$dir\LICENSE.txt")) 'the programs are gone'
Check (-not (Get-Run) -and -not (Test-Path $appKey) -and -not (Test-Path $chromeKey)) 'the registrations are gone'
Check (Test-Path $edgeKey) "somebody else's registration stays"
Check (-not (Test-Path "$dir\browser")) 'the browser helper is gone'
Check (-not (Test-Path "$dir\pictures")) 'the saved pictures are gone'
Check ((Read-Database 'SELECT id FROM devices LIMIT 1') -eq $device) 'the history stays'
Check ((Read-Database 'PRAGMA integrity_check') -eq 'ok') 'and is intact'

Write-Host '--- uninstalling with the data'
Check ((Invoke-Setup $Installer '/S') -eq 0) 'installs again'
Start-Engine
Check ((Read-Database 'SELECT id FROM devices LIMIT 1') -eq $device) 'the kept history is used again'
Check ((Invoke-Setup "$dir\uninstall.exe" "/S /DELETEAPPDATA _?=$dir") -eq 0) 'uninstalls'
Check (-not (Get-Engine) -and -not (Test-Path $database) -and -not (Test-Path $config)) 'programs, history and settings are gone'
Write-Host 'All installer checks passed.'
