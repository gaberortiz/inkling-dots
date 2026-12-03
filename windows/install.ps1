<#
  Inkling Dots for Windows 10/11 (including Tiny11), through WSL2.

  Double-click install.cmd, or from an admin PowerShell:  .\windows\install.ps1
  Options: -Distro InklingDuet -Backend docker|kvm -Brains freebuff,local,agy -Uninstall

  It: turns on WSL2, imports a private Ubuntu 24.04 distro named InklingDuet (your other
  distros are untouched), enables systemd in it, copies this folder in, runs install.sh,
  starts WSL at logon so the services stay up, and puts an "Inkling Dots" link on the desktop.
#>
[CmdletBinding()]
param(
  [string]$Distro = 'InklingDuet',
  [ValidateSet('docker', 'kvm')][string]$Backend = 'docker',
  [string]$Brains = 'freebuff',
  [string]$InstallRoot = "$env:LOCALAPPDATA\InklingDuet",
  [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Repo = Split-Path -Parent $PSScriptRoot
$RootfsUrl = 'https://cloud-images.ubuntu.com/wsl/releases/24.04/current/ubuntu-noble-wsl-amd64-wsl.rootfs.tar.gz'
$SumsUrl = 'https://cloud-images.ubuntu.com/wsl/releases/24.04/current/SHA256SUMS'
$TaskName = 'Inkling Dots (keep WSL running)'

function Say($m) { Write-Host "==> $m" -ForegroundColor Cyan }
function Die($m) { Write-Host "xx $m" -ForegroundColor Red; exit 1 }

# Re-run elevated: enabling Windows features needs admin.
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
  $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"", '-Distro', $Distro, '-Backend', $Backend, '-Brains', $Brains)
  if ($Uninstall) { $argList += '-Uninstall' }
  Start-Process powershell.exe -Verb RunAs -ArgumentList $argList
  exit 0
}

# Windows PowerShell 5.1 turns any stderr line from a native program into a terminating error
# while $ErrorActionPreference is 'Stop'; run native tools through this and judge them by exit code.
function Native([scriptblock]$Block) {
  $saved = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try { & $Block } finally { $ErrorActionPreference = $saved }
}

function Invoke-Wsl([string]$User, [string]$Command) {
  Native { & wsl.exe -d $Distro -u $User -- bash -lc $Command }
  if ($LASTEXITCODE -ne 0) { Die "WSL command failed ($LASTEXITCODE): $Command" }
}

# Names used before the project was renamed from Inkling Duet.
$OldTaskName = 'Inkling Duet (keep WSL running)'
$OldShortcut = "$([Environment]::GetFolderPath('Desktop'))\Inkling Duet.url"

if ($Uninstall) {
  Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
  Unregister-ScheduledTask -TaskName $OldTaskName -Confirm:$false -ErrorAction SilentlyContinue
  Remove-Item "$([Environment]::GetFolderPath('Desktop'))\Inkling Dots.url" -ErrorAction SilentlyContinue
  Remove-Item $OldShortcut -ErrorAction SilentlyContinue
  Native { & wsl.exe --unregister $Distro }
  Say "Removed the $Distro distro, its data, the logon task and the shortcut."
  exit 0
}

# 1. WSL2 itself.
Native { $null = & wsl.exe --status 2>&1 }
if ($LASTEXITCODE -ne 0) {
  Say 'Turning on WSL2 (Virtual Machine Platform + WSL)'
  Native { & wsl.exe --install --no-distribution --web-download }
  if ($LASTEXITCODE -ne 0) {
    dism.exe /online /enable-feature /featurename:Microsoft-Windows-Subsystem-Linux /all /norestart | Out-Null
    dism.exe /online /enable-feature /featurename:VirtualMachinePlatform /all /norestart | Out-Null
  }
  $resume = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`" -Distro $Distro -Backend $Backend -Brains $Brains"
  $runOnce = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce'
  if (-not (Test-Path $runOnce)) { New-Item -Path $runOnce -Force | Out-Null }  # absent on Tiny11 and other trimmed builds
  New-ItemProperty -Path $runOnce -Name 'InklingDuetSetup' -Value $resume -Force | Out-Null
  Say 'Restart Windows to finish turning on WSL2; setup continues by itself after you sign in.'
  exit 0
}
Native { & wsl.exe --update --web-download 2>&1 | Out-Null }
Native { & wsl.exe --set-default-version 2 2>&1 | Out-Null }

# 2. A private Ubuntu 24.04 distro, imported from Canonical's WSL image (checksum verified).
$distros = Native { (& wsl.exe --list --quiet 2>$null) -replace "`0", '' | Where-Object { $_ -ne '' } }
if ($distros -notcontains $Distro) {
  Say "Downloading Ubuntu 24.04 for WSL"
  New-Item -ItemType Directory -Force -Path $InstallRoot | Out-Null
  $tar = Join-Path $InstallRoot 'ubuntu-noble.rootfs.tar.gz'
  Invoke-WebRequest -Uri $RootfsUrl -OutFile $tar -UseBasicParsing
  $resp = Invoke-WebRequest -Uri $SumsUrl -UseBasicParsing
  $sums = if ($resp.Content -is [byte[]]) { [System.Text.Encoding]::UTF8.GetString($resp.Content) } else { [string]$resp.Content }
  $line = ($sums -split "`r?`n" | Where-Object { $_ -match 'ubuntu-noble-wsl-amd64-wsl\.rootfs\.tar\.gz$' } | Select-Object -First 1)
  $want = if ($line) { ($line -split '\s+')[0] } else { $null }
  $have = (Get-FileHash $tar -Algorithm SHA256).Hash.ToLower()
  if (-not $want -or $want.ToLower() -ne $have) { Die "Ubuntu image checksum mismatch ($have)" }
  Say "Importing it as WSL distro '$Distro'"
  Native { & wsl.exe --import $Distro (Join-Path $InstallRoot 'disk') $tar --version 2 }
  if ($LASTEXITCODE -ne 0) { Die 'wsl --import failed' }
  Remove-Item $tar
}

# 3. A sudo user, systemd on, then restart the distro so systemd is PID 1.
Say 'Preparing the Linux user and systemd'
Invoke-Wsl root @'
set -e
id duet >/dev/null 2>&1 || useradd -m -s /bin/bash -G sudo duet
echo 'duet ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/90-duet && chmod 440 /etc/sudoers.d/90-duet
printf '[boot]\nsystemd=true\n\n[user]\ndefault=duet\n\n[interop]\nappendWindowsPath=false\n' > /etc/wsl.conf
'@
Native { & wsl.exe --terminate $Distro 2>&1 | Out-Null }
Start-Sleep -Seconds 3

# 4. Copy this folder in (the Linux side runs from its own disk, not /mnt/c) and install.
Say 'Copying Inkling Dots into WSL'
$repoFwd = $Repo -replace '\\', '/'
$src = (Native { & wsl.exe -d $Distro -u duet -- wslpath -u "$repoFwd" } | Out-String).Trim()
if (-not $src) { Die "Failed to translate Windows path '$Repo' via wslpath" }
Invoke-Wsl duet "rm -rf ~/inkling-duet.new && cp -r '$src' ~/inkling-duet.new && rm -rf ~/inkling-duet/.venv ~/inkling-duet.new/target/debug && mkdir -p ~/inkling-duet && cp --remove-destination -rT ~/inkling-duet.new ~/inkling-duet && rm -rf ~/inkling-duet.new && chmod +x ~/inkling-duet/install.sh"
Say 'Running install.sh inside WSL (this takes a while the first time)'
Native { & wsl.exe -d $Distro -u duet -- bash -lc "cd ~/inkling-duet && ./install.sh --backend $Backend --brains $Brains" }
if ($LASTEXITCODE -ne 0) { Die 'install.sh failed; rerun this script after fixing the error above.' }

# 5. Keep the distro running: WSL stops idle distros, which would stop the services.
Say 'Starting WSL at logon so Inkling Dots stays up'
$action = New-ScheduledTaskAction -Execute 'wsl.exe' -Argument "-d $Distro -u duet --exec /bin/sleep infinity"
$trigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -Hidden
Unregister-ScheduledTask -TaskName $OldTaskName -Confirm:$false -ErrorAction SilentlyContinue
Remove-Item $OldShortcut -ErrorAction SilentlyContinue
Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings -Force | Out-Null
Start-ScheduledTask -TaskName $TaskName

$url = 'http://localhost:8815'
"[InternetShortcut]`r`nURL=$url`r`n" | Set-Content -Encoding ASCII "$([Environment]::GetFolderPath('Desktop'))\Inkling Dots.url"
Say "Done. Open $url (shortcut on your desktop)."
Start-Process $url
