# ZenTest (`ztest`) Windows PowerShell Installer & Uninstaller
# Usage:
#   .\install.ps1                   # Install ztest + agent skills
#   .\install.ps1 -Auto             # Install ztest + agent skills + runner shims
#   .\install.ps1 -FromSource .     # Build & install from local Rust checkout
#   .\install.ps1 -NoAutoUpdate     # Install with background auto-updates turned off
#   .\install.ps1 -Uninstall        # Restore backups and remove ztest

param(
    [switch]$Auto,
    [switch]$Shims,
    [switch]$CargoShim,
    [switch]$NoAutoUpdate,
    [switch]$Uninstall,
    [string]$FromSource = "",
    [string]$InstallDir = $(if ($env:ZTEST_INSTALL_DIR) { $env:ZTEST_INSTALL_DIR } else { Join-Path $HOME ".local\bin" }),
    [string]$AgentHome = $(if ($env:ZTEST_AGENT_HOME) { $env:ZTEST_AGENT_HOME } else { $HOME }),
    [string]$RepoSlug = $(if ($env:ZTEST_REPO_SLUG) { $env:ZTEST_REPO_SLUG } else { "PedroACFerreira/ZenTest" })
)

$ErrorActionPreference = "Stop"

function Test-ZtestBinary([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.LinkType -eq "SymbolicLink") {
        $leaf = Split-Path -Leaf $item.Target
        if ($leaf -eq "ztest.exe" -or $leaf -eq "zentest.exe") { return $true }
    }
    try {
        $bytes = [System.IO.File]::ReadAllBytes($item.FullName)
        $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
        return $ascii.Contains("ZTEST_SELF7C3E9A")
    } catch {
        return $false
    }
}

if ($Uninstall) {
    foreach ($tool in @("pytest.exe", "uv.exe", "vitest.exe", "jest.exe", "nextest.exe", "cargo-nextest.exe", "cargo.exe", "go.exe", "ruff.exe", "ty.exe", "oxlint.exe")) {
        $target = Join-Path $InstallDir $tool
        $backup = "$target.bak-pre-ztest"
        if (Test-Path $backup) {
            if ((-not (Test-Path $target)) -or (Test-ZtestBinary $target)) {
                Move-Item -Force $backup $target
            }
        } elseif (Test-ZtestBinary $target) {
            Remove-Item -Force $target
        }
    }
    $bin = Join-Path $InstallDir "ztest.exe"
    if (Test-Path $bin) { Remove-Item -Force $bin }
    foreach ($rel in @(
        ".claude\skills\zentest",
        ".codex\skills\zentest",
        ".cursor\skills\zentest",
        ".grok\skills\zentest",
        ".gemini\antigravity\skills\zentest",
        ".config\opencode\skills\zentest",
        ".config\ztest\aider",
        ".raptor\skills\zentest"
    )) {
        $skillDir = Join-Path $AgentHome $rel
        if (Test-Path $skillDir) { Remove-Item -Recurse -Force $skillDir }
    }
    Write-Host "ZenTest cleanly uninstalled from $InstallDir"
    exit 0
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$ScratchBase = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME "AppData\Local" }
$WorkDir = Join-Path $ScratchBase ("ztest\build-tmp\install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

try {
    $StageExe = Join-Path $WorkDir "ztest-stage.exe"
    if ($FromSource -ne "") {
        $env:CARGO_BUILD_JOBS = "8"
        cargo build --release --locked --manifest-path (Join-Path $FromSource "Cargo.toml")
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
        Copy-Item -Force (Join-Path $FromSource "target\release\ztest.exe") $StageExe
    } else {
        $Arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
        $Asset = "ztest-$Arch.zip"
        $ZipPath = Join-Path $WorkDir $Asset
        $SumsPath = Join-Path $WorkDir "SHA256SUMS"
        Invoke-WebRequest -Uri "https://github.com/$RepoSlug/releases/latest/download/$Asset" -OutFile $ZipPath
        Invoke-WebRequest -Uri "https://github.com/$RepoSlug/releases/latest/download/SHA256SUMS" -OutFile $SumsPath
        $ExpectedLine = Get-Content $SumsPath | Where-Object { $_ -match "[ \*]$([regex]::Escape($Asset))$" } | Select-Object -First 1
        if (-not $ExpectedLine) { throw "SHA256SUMS missing entry for $Asset" }
        $ExpectedHash = ($ExpectedLine -split '\s+')[0].ToLowerInvariant()
        $ActualHash = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
        if ($ActualHash -ne $ExpectedHash) { throw "SHA256 mismatch for $Asset ($ActualHash != $ExpectedHash)" }

        $Unpack = Join-Path $WorkDir "unpack"
        Expand-Archive -Force -Path $ZipPath -DestinationPath $Unpack
        $Found = Get-ChildItem -Path $Unpack -Filter "ztest.exe" -Recurse | Select-Object -First 1
        if (-not $Found) { throw "ztest.exe not found inside $Asset" }
        Copy-Item -Force $Found.FullName $StageExe
    }

    $FinalExe = Join-Path $InstallDir "ztest.exe"
    Move-Item -Force $StageExe $FinalExe

    # Written before the first `ztest` run below, which could otherwise start a background update.
    if ($NoAutoUpdate) {
        $ConfigBase = if ($env:APPDATA) { $env:APPDATA } else { Join-Path $AgentHome ".config" }
        $ConfigDir = Join-Path $ConfigBase "ztest"
        New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
        Set-Content -Encoding ASCII -Path (Join-Path $ConfigDir "autoupdate") -Value "off"
        Write-Host "Background auto-updates are off ($ConfigDir\autoupdate)"
    }

    $AuditArgs = @("--audit-agents", "--fix")
    if ($Auto -or $Shims) { $AuditArgs += "--shims" }
    if ($CargoShim) { $AuditArgs += "--cargo-shim" }

    $env:ZTEST_INSTALL_DIR = $InstallDir
    $env:ZTEST_AGENT_HOME = $AgentHome
    & $FinalExe @AuditArgs
    if ($LASTEXITCODE -ne 0) { throw "ztest --audit-agents failed with exit code $LASTEXITCODE" }

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $Parts = if ($UserPath) { $UserPath -split ';' | Where-Object { $_ -ne "" } } else { @() }
    $NormInstall = $InstallDir.TrimEnd('\')
    $AlreadyPresent = $Parts | Where-Object { $_.TrimEnd('\') -ieq $NormInstall }
    if (-not $AlreadyPresent) {
        $NewUserPath = if ($UserPath -and $UserPath.Trim() -ne "") { "$InstallDir;$UserPath" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
        $env:PATH = "$InstallDir;$env:PATH"
    }
    Write-Host "Installed ztest -> $FinalExe"
} finally {
    if (Test-Path $WorkDir) { Remove-Item -Recurse -Force $WorkDir }
}
