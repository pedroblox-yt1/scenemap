$ErrorActionPreference = "Stop"

$Repo = "pedroblox-yt1/scenemap"
$Target = "x86_64-pc-windows-msvc"
$InstallDir = if ($env:SCENEMAP_INSTALL_DIR) {
    $env:SCENEMAP_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA "scenemap\bin"
}

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # PowerShell 7+ manages TLS automatically
}

if ($env:SCENEMAP_VERSION) {
    $Version = if ($env:SCENEMAP_VERSION.StartsWith("v")) {
        $env:SCENEMAP_VERSION
    } else {
        "v$($env:SCENEMAP_VERSION)"
    }
} else {
    $Release = Invoke-RestMethod `
        -Uri "https://api.github.com/repos/$Repo/releases/latest" `
        -Headers @{
            "Accept" = "application/vnd.github+json"
            "User-Agent" = "scenemap-installer"
        }
    $Version = $Release.tag_name
    if ([string]::IsNullOrWhiteSpace($Version)) {
        throw "Could not resolve the latest scenemap release tag from GitHub. Set `$env:SCENEMAP_VERSION (e.g. v0.1.1) or install via: cargo install --git https://github.com/$Repo --locked"
    }
}

$ArchiveName = "scenemap-$Version-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Version"
$TempDir = Join-Path $env:TEMP ("scenemap-install-" + [Guid]::NewGuid().ToString("N"))
$ArchivePath = Join-Path $TempDir $ArchiveName
$ChecksumsPath = Join-Path $TempDir "SHA256SUMS.txt"
$ExtractDir = Join-Path $TempDir "extract"

New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

try {
    Write-Host "Downloading scenemap $Version ($Target)..."
    Invoke-WebRequest -Uri "$BaseUrl/$ArchiveName" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $ChecksumsPath -UseBasicParsing

    $ExpectedHash = $null
    foreach ($Line in Get-Content -Path $ChecksumsPath) {
        if ($Line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $ArchiveName) {
                $ExpectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }

    if (-not $ExpectedHash) {
        throw "Checksum entry for $ArchiveName not found in SHA256SUMS.txt."
    }

    $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "SHA-256 checksum mismatch for $ArchiveName. Expected: $ExpectedHash, Actual: $ActualHash"
    }
    Write-Host "Verified SHA-256 checksum."

    Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force

    $BinarySource = Join-Path $ExtractDir "scenemap.exe"
    if (-not (Test-Path -Path $BinarySource -PathType Leaf)) {
        throw "Extracted archive did not contain 'scenemap.exe'."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -Path $BinarySource -Destination (Join-Path $InstallDir "scenemap.exe") -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = @()
    if (-not [string]::IsNullOrWhiteSpace($UserPath)) {
        $PathEntries = $UserPath.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }

    $NormalizedInstallDir = $InstallDir.TrimEnd('\')
    $AlreadyInPath = $false
    foreach ($Entry in $PathEntries) {
        if ($Entry.Trim().TrimEnd('\').Equals($NormalizedInstallDir, [StringComparison]::OrdinalIgnoreCase)) {
            $AlreadyInPath = $true
            break
        }
    }

    if (-not $AlreadyInPath) {
        $NewUserPath = if ($PathEntries.Count -gt 0) {
            ($PathEntries + $InstallDir) -join ';'
        } else {
            $InstallDir
        }
        [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
        $env:Path = "$InstallDir;$env:Path"
        Write-Host "Added $InstallDir to your User PATH."
    }

    Write-Host ""
    Write-Host "Installed scenemap $Version to $(Join-Path $InstallDir 'scenemap.exe')"
    Write-Host ""
    Write-Host "Next steps (restart your terminal if 'scenemap' is not yet recognized):"
    Write-Host "  scenemap --version"
    Write-Host "  scenemap mcp --print-config <claude|codex|cursor|agy|opencode|generic>"
} finally {
    Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
}
