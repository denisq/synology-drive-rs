# Installs SDrive for the current user from the latest GitHub release (no administrator rights).
# usage (PowerShell):
#   irm https://github.com/denisq/synology-drive-rs/releases/latest/download/install.ps1 | iex
# Files go to %LOCALAPPDATA%\Programs\SDrive, with a Start menu shortcut and `sdrive` on the PATH.
# Set $env:SDRIVE_OPEN_AT_LOGIN = 1 first to start the tray app at login.
# Running it again updates SDrive and restarts what was running.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $name = 'sdrive-windows-x86_64'
    $url = "https://github.com/denisq/synology-drive-rs/releases/latest/download/$name.zip"
    $dest = Join-Path $env:LOCALAPPDATA 'Programs\SDrive'
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("sdrive-" + [Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "downloading $url"
        Invoke-WebRequest -UseBasicParsing $url -OutFile "$tmp\s.zip"
        Invoke-WebRequest -UseBasicParsing "$url.sha256" -OutFile "$tmp\s.sha256"
        $want = ((Get-Content "$tmp\s.sha256" -Raw).Trim() -split '\s+')[0]
        if ((Get-FileHash "$tmp\s.zip" -Algorithm SHA256).Hash -ne $want) { throw 'checksum mismatch' }
        Expand-Archive "$tmp\s.zip" $tmp

        # Programs in use cannot be replaced: stop our own (only those started from $dest).
        $mine = @(Get-Process sdrive, sdrive-ui, sdrive-agent -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and $_.Path.StartsWith("$dest\", [StringComparison]::OrdinalIgnoreCase) })
        $uiWasOpen = [bool]($mine | Where-Object ProcessName -eq 'sdrive-ui')
        $mine | Sort-Object { $_.ProcessName -ne 'sdrive-agent' } | Stop-Process -Force -ErrorAction SilentlyContinue
        if ($mine) { Start-Sleep 2 }

        New-Item -ItemType Directory -Force $dest | Out-Null
        Copy-Item "$tmp\$name\*" $dest -Force
        Get-ChildItem $dest -File | Unblock-File

        $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path ([Environment]::GetFolderPath('Programs')) 'SDrive.lnk'))
        $lnk.TargetPath = "$dest\sdrive-ui.exe"
        $lnk.IconLocation = "$dest\SDrive.ico"
        $lnk.Save()

        $path = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (@($path -split ';') -notcontains $dest) {
            [Environment]::SetEnvironmentVariable('Path', (@($path, $dest) | Where-Object { $_ }) -join ';', 'User')
        }
        if ($env:SDRIVE_OPEN_AT_LOGIN -eq '1') {
            New-ItemProperty $runKey -Name SDrive -Value "`"$dest\sdrive-ui.exe`" --hidden" -Force | Out-Null
        }

        # Background syncs that were set up: start them again on the new version.
        $run = Get-ItemProperty $runKey -ErrorAction SilentlyContinue
        if ($run) {
            $run.PSObject.Properties | Where-Object Name -like 'io.github.denisq.sdrive.*' |
                ForEach-Object { Start-Process "$dest\sdrive-agent.exe" $_.Name }
        }
        if ($uiWasOpen) { Start-Process "$dest\sdrive-ui.exe" }
        Write-Host "SDrive is installed in $dest. Open it from the Start menu; the 'sdrive' command works in new terminals."
    } finally {
        Remove-Item -Recurse -Force $tmp
    }
}
