# Checks on a real Windows what unit tests cannot: a background task starts, survives the command
# that started it, shows up as running, and stops with its sync process; the app opens and stays
# open. No NAS involved: the sync program is replaced by one that only waits.
param([Parameter(Mandatory)][string]$Bin, [string]$Shots)
$ErrorActionPreference = 'Stop'
$Bin = (Resolve-Path $Bin).Path
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("sdrive-smoke-" + $PID)
New-Item -ItemType Directory "$tmp\bin", "$tmp\config\synology-drive-rs", "$tmp\folder" | Out-Null
$env:XDG_CONFIG_HOME = "$tmp\config"
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
function Check($what, $ok) { if (-not $ok) { throw "FAILED: $what" }; Write-Host "ok: $what" }
function Waiters { @(Get-Process sdrive -ErrorAction SilentlyContinue | Where-Object Path -eq "$tmp\bin\sdrive.exe") }
function Agents { @(Get-Process sdrive-agent -ErrorAction SilentlyContinue) }
function Wait-For($what, [scriptblock]$cond) {
    foreach ($i in 1..40) { if (& $cond) { break }; Start-Sleep -Milliseconds 250 }
    Check $what (& $cond)
}
# Windows PowerShell turns every stderr line of a program into an error: collect them as text.
function Sdrive {
    $ErrorActionPreference = 'Continue'
    & "$Bin\sdrive.exe" @args 2>&1 | ForEach-Object { "$_" } | Tee-Object -Variable text
    # `service list` says 2 when a task has a problem (here: it never synced).
    if ($LASTEXITCODE -and -not ($args[1] -eq 'list' -and $LASTEXITCODE -eq 2)) { throw "sdrive $args failed ($LASTEXITCODE): $text" }
}
try {
    Set-Content "$tmp\wait.rs" 'fn main() { println!("waiting"); std::thread::sleep(std::time::Duration::from_secs(600)) }'
    rustc -o "$tmp\bin\sdrive.exe" "$tmp\wait.rs"
    Check 'test program built' ($LASTEXITCODE -eq 0)
    Copy-Item "$Bin\sdrive-agent.exe" "$tmp\bin"
    # A task's label holds a hash of its folder: the error for an unknown folder names it.
    $label = try { Sdrive service pause "$tmp\folder" } catch { "$_" }
    $label = [regex]::Match("$label", 'io\.github\.denisq\.sdrive\.folder-[0-9a-f]{8}').Value
    Check "label $label" ($label -ne '')
    $spec = @{ $label = @{ label = $label; local = "$tmp\folder"; remote = '/mydrive/x'; interval = 30
        conflict = 'keep-both'; max_deletes = 20; write_roots = @('/mydrive/x'); binary = "$tmp\bin\sdrive.exe"; paused = $true } }
    # No byte-order mark: Windows PowerShell's own -Encoding UTF8 adds one.
    [IO.File]::WriteAllText("$tmp\config\synology-drive-rs\services.json", (ConvertTo-Json $spec -Depth 5))

    # Captured output, like the app does it: must return although the agent keeps running.
    $t = Get-Date
    $out = Sdrive service resume "$tmp\folder" | Out-String
    Write-Host $out
    Check 'resume returns' (((Get-Date) - $t).TotalSeconds -lt 20)
    Wait-For 'agent and sync process run' { (Agents).Count -eq 1 -and (Waiters).Count -eq 1 }
    Check 'starts at login' ([bool](Get-ItemProperty $runKey -Name $label -ErrorAction SilentlyContinue))
    $list = Sdrive service list | Out-String
    Write-Host $list
    Check 'listed as running' ($list -match 'running')
    Wait-For 'output goes to the log' { (Get-Content "$env:LOCALAPPDATA\sdrive\logs\$label.log" -Raw -ErrorAction SilentlyContinue) -match 'waiting' }

    $first = (Agents)[0].Id
    Sdrive service restart "$tmp\folder"
    Wait-For 'restart leaves one of each' { (Agents).Count -eq 1 -and (Agents)[0].Id -ne $first -and (Waiters).Count -eq 1 }

    Stop-Process -Id (Agents)[0].Id -Force
    Wait-For 'the sync ends with its agent' { (Waiters).Count -eq 0 }

    Sdrive service resume "$tmp\folder"
    Wait-For 'runs again' { (Waiters).Count -eq 1 }
    Sdrive service pause "$tmp\folder"
    Check 'pause stops both' ((Agents).Count -eq 0 -and (Waiters).Count -eq 0)
    Check 'no longer starts at login' (-not (Get-ItemProperty $runKey -Name $label -ErrorAction SilentlyContinue))

    $ui = Start-Process "$Bin\sdrive-ui.exe" -PassThru
    Start-Sleep 8
    Check 'the app stays open' (-not $ui.HasExited)
    if ($Shots) {
        New-Item -ItemType Directory -Force $Shots | Out-Null
        Add-Type -AssemblyName System.Drawing, System.Windows.Forms
        $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
        $bmp = New-Object Drawing.Bitmap $b.Width, $b.Height
        [Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size)
        $bmp.Save((Join-Path (Resolve-Path $Shots) 'app.png'))
    }
    $second = Start-Process "$Bin\sdrive-ui.exe" -PassThru
    Check 'a second start hands over to the first' ($second.WaitForExit(10000) -and -not $ui.HasExited)
    Sdrive service uninstall "$tmp\folder"
} finally {
    if ($label) { Remove-ItemProperty $runKey -Name $label -ErrorAction SilentlyContinue }
    if ($ui -and -not $ui.HasExited) { Stop-Process -Id $ui.Id -Force }
    Agents | Stop-Process -Force -ErrorAction SilentlyContinue
    Waiters | Stop-Process -Force -ErrorAction SilentlyContinue
}
