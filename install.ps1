# callwake installer for Windows (x64 & ARM64)
# Usage: irm https://raw.githubusercontent.com/fxmacaco/callwake/main/install.ps1 | iex
# Then starts `callwake setup`, which asks before it changes anything. CALLWAKE_NO_SETUP=1 skips it.
$ErrorActionPreference = 'Stop'

$Repo = 'fxmacaco/callwake'
$InstallDir = if ($env:CALLWAKE_INSTALL_DIR) {
    $env:CALLWAKE_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA 'callwake'
}

function Get-CallwakeTarget {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }

    switch -Regex ($arch) {
        '^(Arm64|ARM64)$' { return 'aarch64-pc-windows-msvc' }
        '^(X64|AMD64)$'   { return 'x86_64-pc-windows-msvc' }
        default           { throw "Unsupported Windows architecture: $arch" }
    }
}

function Get-CallwakeVersion {
    if ($env:CALLWAKE_VERSION) {
        $v = $env:CALLWAKE_VERSION.Trim()
        if ($v.StartsWith('v')) { return $v }
        return "v$v"
    }

    # The API of GitHub would tell as well, but only answers 60 times per hour and network.
    $latestUrl = "https://github.com/$Repo/releases/latest"
    $headers = @{ 'User-Agent' = 'callwake-installer' }
    $response = (Invoke-WebRequest -Uri $latestUrl -Headers $headers -Method Head -UseBasicParsing).BaseResponse
    # Windows PowerShell and PowerShell 7 keep the address that this has led to in different places.
    $releaseUrl = if ($response.ResponseUri) { $response.ResponseUri } else { $response.RequestMessage.RequestUri }
    if ("$releaseUrl" -notmatch '/releases/tag/(v[^/]+)$') {
        throw "Failed to determine latest callwake release tag from $latestUrl"
    }
    return $Matches[1]
}

function Add-ToUserPath {
    param([string]$Dir)

    $normalizedTarget = $Dir.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $entries = $userPath.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }

    $alreadyPresent = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $alreadyPresent = $true
            break
        }
    }

    if (-not $alreadyPresent) {
        $newUserPath = if ($entries.Count -gt 0) {
            ($entries + $Dir) -join ';'
        } else {
            $Dir
        }
        [Environment]::SetEnvironmentVariable('Path', $newUserPath, 'User')
        Write-Host "Added $Dir to User PATH."
    }

    # Update current session PATH as well so callwake works immediately.
    $sessionEntries = ($env:Path -split ';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $inSession = $false
    foreach ($entry in $sessionEntries) {
        if ($entry.TrimEnd('\').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = "$Dir;$env:Path"
    }
}

# Windows does not overwrite a running program, such as the daemon or MCP server of the installed
# version, but lets it be renamed. callwake deletes the old files on one of its next starts.
function Install-CallwakeBinary {
    param([string]$Source, [string]$Destination)

    $old = $null
    $hasOld = $false
    if (Test-Path -LiteralPath $Destination) {
        # A program from before an earlier update may still use the first of these names.
        foreach ($number in @('') + (2..10)) {
            $old = "$Destination.old$number"
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
            if (-not (Test-Path -LiteralPath $old)) { break }
        }
        try {
            Move-Item -LiteralPath $Destination -Destination $old -Force
        } catch {
            throw "Could not replace ${Destination}: $_ Close the programs that use callwake, run 'callwake stop' and try again."
        }
        $hasOld = $true
    }
    try {
        Copy-Item -LiteralPath $Source -Destination $Destination -Force
    } catch {
        if ($hasOld) {
            Move-Item -LiteralPath $old -Destination $Destination -Force
        }
        throw
    }
}

$target = Get-CallwakeTarget
$version = Get-CallwakeVersion
$archive = "callwake-$version-$target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$version"
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("callwake-install-" + [Guid]::NewGuid().ToString('N'))

try {
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

    $archivePath = Join-Path $tmpDir $archive
    $sumsPath = Join-Path $tmpDir 'SHA256SUMS.txt'
    $headers = @{ 'User-Agent' = 'callwake-installer' }

    Write-Host "Downloading callwake $version ($target)..."
    Invoke-WebRequest -Uri "$baseUrl/$archive" -Headers $headers -OutFile $archivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -Headers $headers -OutFile $sumsPath -UseBasicParsing

    $expectedHash = $null
    foreach ($line in Get-Content -Path $sumsPath) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2].Trim() -eq $archive) {
                $expectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expectedHash) {
        throw "Checksum entry for $archive not found in SHA256SUMS.txt"
    }

    $actualHash = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA256 mismatch for ${archive}: expected $expectedHash, got $actualHash"
    }
    Write-Host "Verified SHA256 checksum ($actualHash)."

    $extractDir = Join-Path $tmpDir 'extract'
    Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

    $binFile = Get-ChildItem -Path $extractDir -Filter 'callwake.exe' -File -Recurse | Select-Object -First 1
    if (-not $binFile) {
        throw "Extracted archive $archive did not contain callwake.exe"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destPath = Join-Path $InstallDir 'callwake.exe'
    Install-CallwakeBinary -Source $binFile.FullName -Destination $destPath

    Add-ToUserPath -Dir $InstallDir

    Write-Host ""
    Write-Host "Installed callwake $version to $destPath"
    Write-Host ""
} finally {
    if (Test-Path $tmpDir) {
        Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ($env:CALLWAKE_NO_SETUP -or [Console]::IsInputRedirected) {
    Write-Host "Next step, in the directory with your projects: callwake setup"
} else {
    & $destPath setup
}
