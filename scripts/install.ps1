<#
.SYNOPSIS
    Official Resonance installer for Windows (x86_64).
.DESCRIPTION
    Downloads only official tagged releases from https://github.com/MatejLach/resonance,
    verifies SHA-256 checksums against SHA256SUMS.txt before extracting, informs the user
    where files will be installed, and asks for confirmation before making any changes.
.EXAMPLE
    irm https://resonance-player.org/install.ps1 | iex
.EXAMPLE
    $env:RESONANCE_MODE='server'; irm https://resonance-player.org/install.ps1 | iex
.EXAMPLE
    & ([scriptblock]::Create((irm https://resonance-player.org/install.ps1))) -Mode bridge -Version v0.1.0
#>
[CmdletBinding()]
param(
    [ValidateSet("all-in-one", "gui", "remote-gui", "server", "headless-server", "bridge", "rooms", "resonance", "resonance-gui", "resonance-server", "resonance-bridge", "resonance-rooms")]
    [string]$Mode = $(if ($env:RESONANCE_MODE) { $env:RESONANCE_MODE } else { "all-in-one" }),

    [string]$Version = $(if ($env:RESONANCE_VERSION) { $env:RESONANCE_VERSION } else { "" }),

    [string]$InstallDir = $(if ($env:RESONANCE_INSTALL_DIR) { $env:RESONANCE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Resonance" }),

    [switch]$NoPath,
    [switch]$DryRun,
    [switch]$Yes
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Enforce TLS 1.2+ for all HTTPS calls (important on Windows PowerShell 5.1)
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = "MatejLach/resonance"
$ApiLatestUrl = "https://api.github.com/repos/$Repo/releases/latest"
$ReleaseBase = "https://github.com/$Repo/releases/download"

function Test-ValidTag([string]$TagValue) {
    if ($TagValue -notmatch '^v\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') {
        throw "Invalid release tag '$TagValue' (expected semantic version tag like v0.1.0)."
    }
}

# Verify Windows x86_64 architecture
$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -ne "AMD64" -and -not [Environment]::Is64BitOperatingSystem) {
    throw "Unsupported Windows architecture '$arch'. Official Resonance Windows builds require 64-bit Windows (x86_64)."
}

# Normalize mode
$IsInstallerMode = $false
switch ($Mode) {
    { $_ -in @("all-in-one", "resonance") } {
        $Mode = "all-in-one"
        $ArchivePrefix = "resonance"
        $ModeLabel = "All-in-One Desktop (embedded server + CLI)"
        $BinFiles = @("resonance.exe", "resonance-cli.exe")
        $ExtraFiles = @("LICENSE", "README.md")
        $HasConfigExample = $false
        $IsInstallerMode = $true
    }
    { $_ -in @("gui", "remote-gui", "resonance-gui") } {
        $Mode = "gui"
        $ArchivePrefix = "resonance-gui"
        $ModeLabel = "Remote Desktop Client (GUI-only, local DAC support)"
        $BinFiles = @("resonance.exe")
        $ExtraFiles = @("LICENSE", "README.md")
        $HasConfigExample = $false
        $IsInstallerMode = $true
    }
    { $_ -in @("server", "headless-server", "resonance-server") } {
        $Mode = "server"
        $ArchivePrefix = "resonance-server"
        $ModeLabel = "Headless Music Server + CLI"
        $BinFiles = @("resonance-server.exe", "resonance-cli.exe")
        $ExtraFiles = @("LICENSE", "README.md")
        $HasConfigExample = $true
    }
    { $_ -in @("bridge", "resonance-bridge") } {
        $Mode = "bridge"
        $ArchivePrefix = "resonance-bridge"
        $ModeLabel = "Network DAC Bridge"
        $BinFiles = @("resonance-bridge.exe")
        $ExtraFiles = @("LICENSE")
        $HasConfigExample = $false
    }
    { $_ -in @("rooms", "resonance-rooms") } {
        $Mode = "rooms"
        $ArchivePrefix = "resonance-rooms"
        $ModeLabel = "Collaborative Playlist Rooms Companion"
        $BinFiles = @("resonance-rooms.exe")
        $ExtraFiles = @("LICENSE", "ROOMS.md")
        $HasConfigExample = $false
    }
}

# Resolve official tagged release
if ([string]::IsNullOrWhiteSpace($Version)) {
    $headers = @{
        "Accept"     = "application/vnd.github+json"
        "User-Agent" = "resonance-installer"
    }
    try {
        $release = Invoke-RestMethod -Uri $ApiLatestUrl -Headers $headers -Method Get
    } catch {
        throw "Failed to query latest official release from GitHub ($ApiLatestUrl). Pass -Version vX.Y.Z explicitly or check your connection. Details: $_"
    }
    if (-not $release.tag_name) {
        throw "Could not determine an official tagged release from GitHub (no published release found yet)."
    }
    $Tag = [string]$release.tag_name
} else {
    $Tag = $Version.Trim()
}
Test-ValidTag $Tag

$ArchiveName = if ($IsInstallerMode) {
    "$ArchivePrefix-$Tag-windows-x86_64-setup.exe"
} else {
    "$ArchivePrefix-$Tag-windows-x86_64.zip"
}
$ArchiveUrl = "$ReleaseBase/$Tag/$ArchiveName"
$ChecksumsUrl = "$ReleaseBase/$Tag/SHA256SUMS.txt"

$InstallDirFull = [System.IO.Path]::GetFullPath($InstallDir)
$ConfigDir = Join-Path $env:APPDATA "resonance"

$CurrentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$PathEntries = if ($CurrentUserPath) { $CurrentUserPath -split ';' | Where-Object { $_ -ne "" } } else { @() }
$NeedsPathUpdate = (-not $IsInstallerMode) -and (-not $NoPath) -and (-not ($PathEntries | Where-Object { $_.TrimEnd('\') -ieq $InstallDirFull.TrimEnd('\') }))

Write-Host ""
Write-Host "Resonance Installation Plan" -ForegroundColor Cyan
Write-Host "---------------------------"
Write-Host "  Mode:         $ModeLabel"
Write-Host "  Release:      $Tag (official tagged GitHub release)"
Write-Host "  Platform:     Windows (x86_64)"
Write-Host "  Package:      $ArchiveUrl"
Write-Host "  Checksums:    $ChecksumsUrl"
if ($IsInstallerMode) {
    Write-Host "  Installer:    Inno Setup wizard (Start Menu shortcut, AGPL-3.0 license, clean uninstall)"
    if ($PSBoundParameters.ContainsKey("InstallDir") -or $env:RESONANCE_INSTALL_DIR) {
        Write-Host "  Target dir:   $InstallDirFull"
    } else {
        Write-Host "  Target dir:   Chosen in installer (default: %LOCALAPPDATA%\Programs\Resonance)"
    }
} else {
    Write-Host "  Install dir:  $InstallDirFull"
    foreach ($bin in $BinFiles) {
        Write-Host "                  - $(Join-Path $InstallDirFull $bin)"
    }
    if ($HasConfigExample) {
        Write-Host "  Config ref:   $(Join-Path $ConfigDir 'config.example.toml') (existing config.toml will NOT be overwritten)"
    }
    if ($NeedsPathUpdate) {
        Write-Host "  User PATH:    Will append '$InstallDirFull' to your user PATH"
    } elseif ($NoPath) {
        Write-Host "  User PATH:    Unchanged (-NoPath)"
    } else {
        Write-Host "  User PATH:    Already includes '$InstallDirFull'"
    }
}
Write-Host ""

if ($DryRun) {
    Write-Host "Dry run complete. No files were downloaded or modified."
    return
}

if (-not $Yes) {
    if (-not [Environment]::UserInteractive) {
        throw "Cannot prompt for confirmation in a non-interactive shell; re-run interactively or pass -Yes."
    }
    $answer = Read-Host "Proceed with installation? [y/N]"
    if ($answer -notin @("y", "Y", "yes", "YES", "Yes")) {
        Write-Host "Installation cancelled. No files were downloaded or modified."
        return
    }
}

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("resonance-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $ArchiveName
    $ChecksumsPath = Join-Path $TempDir "SHA256SUMS.txt"

    Write-Host "==> Downloading $ArchiveName..."
    Invoke-WebRequest -Uri $ArchiveUrl -OutFile $ArchivePath -UseBasicParsing

    Write-Host "==> Downloading SHA256SUMS.txt..."
    Invoke-WebRequest -Uri $ChecksumsUrl -OutFile $ChecksumsPath -UseBasicParsing

    Write-Host "==> Verifying SHA-256 checksum..."
    $ExpectedSum = $null
    foreach ($line in Get-Content -Path $ChecksumsPath) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?\.?/?(.+?)\s*$') {
            if ($Matches[2] -eq $ArchiveName) {
                $ExpectedSum = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $ExpectedSum) {
        throw "No valid SHA-256 entry for '$ArchiveName' found in SHA256SUMS.txt; refusing to install."
    }

    $ActualSum = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualSum -ne $ExpectedSum) {
        throw "SHA-256 checksum mismatch for $ArchiveName (expected $ExpectedSum, got $ActualSum); refusing to install."
    }
    Write-Host "    SHA-256 verified ($ActualSum)."

    if ($IsInstallerMode) {
        $SetupArgs = @()
        if ($PSBoundParameters.ContainsKey("InstallDir") -or $env:RESONANCE_INSTALL_DIR) {
            $SetupArgs += "/DIR=`"$InstallDirFull`""
        }
        if ($NoPath) {
            $SetupArgs += "/MERGETASKS=`"!addtopath`""
        }
        if ($Yes) {
            $SetupArgs += @("/CURRENTUSER", "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART")
        }

        Write-Host "==> Launching verified Resonance Setup ($ArchiveName)..."
        $proc = if ($SetupArgs.Count -gt 0) {
            Start-Process -FilePath $ArchivePath -ArgumentList $SetupArgs -Wait -PassThru
        } else {
            Start-Process -FilePath $ArchivePath -Wait -PassThru
        }
        if ($proc.ExitCode -ne 0) {
            throw "Resonance installer exited with code $($proc.ExitCode)."
        }

        Write-Host ""
        Write-Host "Resonance $Tag ($Mode) installation finished." -ForegroundColor Green
        Write-Host "WASAPI tip: enable 'Allow applications to take exclusive control of this device' in your DAC's Windows Sound Properties."
        Write-Host "Documentation: https://resonance-player.org/docs/#installation"
        return
    }

    $ExtractDir = Join-Path $TempDir "extract"
    New-Item -ItemType Directory -Path $ExtractDir -Force | Out-Null

    # Safely extract only allowlisted files while checking for Zip Slip path traversal
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $AllowedFiles = @($BinFiles + $ExtraFiles + $(if ($HasConfigExample) { @("config.example.toml") } else { @() }))
    $ExtractRoot = [System.IO.Path]::GetFullPath($ExtractDir) + [System.IO.Path]::DirectorySeparatorChar

    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        foreach ($entry in $zip.Entries) {
            if ([string]::IsNullOrEmpty($entry.Name)) { continue }
            $destPath = [System.IO.Path]::GetFullPath((Join-Path $ExtractDir $entry.FullName))
            if (-not $destPath.StartsWith($ExtractRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "Archive contains unsafe path '$($entry.FullName)'; refusing to extract."
            }
            if ($AllowedFiles -contains $entry.FullName) {
                [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destPath, $true)
            }
        }
    } finally {
        $zip.Dispose()
    }

    New-Item -ItemType Directory -Path $InstallDirFull -Force | Out-Null

    foreach ($bin in $BinFiles) {
        $src = Join-Path $ExtractDir $bin
        if (-not (Test-Path $src)) {
            throw "Expected binary '$bin' missing from archive."
        }
        Copy-Item -Path $src -Destination (Join-Path $InstallDirFull $bin) -Force
    }

    foreach ($extra in $ExtraFiles) {
        $src = Join-Path $ExtractDir $extra
        if (Test-Path $src) {
            Copy-Item -Path $src -Destination (Join-Path $InstallDirFull $extra) -Force
        }
    }

    if ($HasConfigExample) {
        $cfgSrc = Join-Path $ExtractDir "config.example.toml"
        if (Test-Path $cfgSrc) {
            New-Item -ItemType Directory -Path $ConfigDir -Force | Out-Null
            Copy-Item -Path $cfgSrc -Destination (Join-Path $ConfigDir "config.example.toml") -Force
        }
    }

    if ($NeedsPathUpdate) {
        $NewUserPath = if ([string]::IsNullOrWhiteSpace($CurrentUserPath)) {
            $InstallDirFull
        } else {
            "$CurrentUserPath;$InstallDirFull"
        }
        [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
        $env:Path = "$env:Path;$InstallDirFull"
    }

    Write-Host ""
    Write-Host "Resonance $Tag ($Mode) installed successfully to $InstallDirFull." -ForegroundColor Green
    if ($NeedsPathUpdate) {
        Write-Host "Added '$InstallDirFull' to your user PATH (open a new terminal if needed)."
    }

    Write-Host ""
    Write-Host "Next steps:"
    switch ($Mode) {
        "server"     {
            $cfgTarget = Join-Path $ConfigDir "config.toml"
            if (-not (Test-Path $cfgTarget)) {
                Write-Host "  Copy-Item `"$(Join-Path $ConfigDir 'config.example.toml')`" `"$cfgTarget`""
            }
            Write-Host "  resonance-server.exe --config `"$cfgTarget`""
        }
        "bridge"     { Write-Host "  resonance-bridge.exe --name `"Desktop DAC`" --port 8766" }
        "rooms"      { Write-Host "  resonance-rooms.exe serve --server http://127.0.0.1:8765 --name `"Your Name`"" }
    }

    if ($Mode -ne "rooms") {
        Write-Host ""
        Write-Host "WASAPI tip: enable 'Allow applications to take exclusive control of this device' in your DAC's Windows Sound Properties."
    }
    Write-Host ""
    Write-Host "Documentation: https://resonance-player.org/docs/#installation"
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
