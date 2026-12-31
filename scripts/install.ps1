# ZenTest (`ztest`) Windows PowerShell Installer & Uninstaller
# Usage:
#   .\install.ps1                   # Install ztest + agent skills
#   .\install.ps1 -Auto             # Install ztest + agent skills + runner shims
#   .\install.ps1 -BinOnly          # Install only ztest.exe (no agent skills, no shims)
#   .\install.ps1 -FromSource .     # Build & install from local Rust checkout
#   .\install.ps1 -NoAutoUpdate     # Install with background auto-updates turned off
#   .\install.ps1 -Uninstall        # Restore backups and remove ztest

param(
    [switch]$Auto,
    [switch]$Shims,
    [switch]$CargoShim,
    [switch]$BinOnly,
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
        if ($leaf -eq "ztest.exe" -or $leaf -eq "zentest.exe" -or $leaf -like "ztest-*") { return $true }
    }
    try {
        $bytes = [System.IO.File]::ReadAllBytes($item.FullName)
        $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
        return $ascii.Contains("ZTEST_SELF7C3E9A")
    } catch {
        return $false
    }
}

# The newest backup of a file: `pytest.bak-pre-ztest[.N].exe`, or `pytest.exe.bak-pre-ztest[.N]` from
# older versions. The highest number wins.
function Get-LatestBackup([string]$Path) {
    $dir = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $dir)) { return $null }
    $leaf = [regex]::Escape([System.IO.Path]::GetFileName($Path))
    $stem = [regex]::Escape([System.IO.Path]::GetFileNameWithoutExtension($Path))
    $ext = [regex]::Escape([System.IO.Path]::GetExtension($Path))
    $number = '\.bak-pre-ztest(?:\.(?<n>\d{1,4}))?'
    $pattern = "^(?:$leaf$number|$stem$number$ext)`$"
    $best = $null
    $bestNumber = -1
    foreach ($item in Get-ChildItem -LiteralPath $dir -Force) {
        $m = [regex]::Match($item.Name, $pattern, 'IgnoreCase')
        if (-not $m.Success) { continue }
        $n = if ($m.Groups['n'].Success) { [int]$m.Groups['n'].Value } else { 0 }
        if ($n -gt $bestNumber) {
            $best = $item.FullName
            $bestNumber = $n
        }
    }
    return $best
}

# Windows cannot overwrite or delete a running .exe, but it can rename one. `ztest update` and the
# next install sweep the renamed file once it has stopped.
function Remove-Binary([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    try {
        Remove-Item -Force -LiteralPath $Path -ErrorAction Stop
    } catch {
        Move-Item -Force -LiteralPath $Path -Destination "$Path.retire.$([DateTime]::UtcNow.Ticks)"
    }
}

function Remove-RetiredBinaries {
    if (-not (Test-Path -LiteralPath $InstallDir)) { return }
    Get-ChildItem -LiteralPath $InstallDir -Force |
        Where-Object { $_.Name -match '^(ztest|pytest|uv|uvx|vitest|jest|nextest|cargo-nextest|cargo|go|ruff|ty|oxlint)\.exe\.retire\.[0-9.]+$' } |
        Remove-Item -Force -ErrorAction SilentlyContinue
}

# Adds a folder to the front of the user's PATH. Goes through the registry because the .NET helpers
# expand entries such as %USERPROFILE%\bin and would save them expanded.
function Add-UserPathEntry([string]$Dir) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try {
        $current = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $kind = if ($key.GetValueNames() -contains "Path") { $key.GetValueKind("Path") } else { [Microsoft.Win32.RegistryValueKind]::ExpandString }
        $present = $current -split ';' | Where-Object {
            [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $Dir.TrimEnd('\')
        }
        if ($present) { return }
        $updated = if ($current.Trim() -ne "") { "$Dir;$current" } else { $Dir }
        $key.SetValue("Path", $updated, $kind)
    } finally {
        $key.Close()
    }
    # Clearing an unused variable makes Windows announce the change, so new terminals pick it up.
    [Environment]::SetEnvironmentVariable("ZTEST_PATH_CHANGED", [NullString]::Value, "User")
    $env:PATH = "$Dir;$env:PATH"
}

if ($Uninstall) {
    foreach ($tool in @("pytest.exe", "uv.exe", "uvx.exe", "vitest.exe", "jest.exe", "nextest.exe", "cargo-nextest.exe", "cargo.exe", "go.exe", "ruff.exe", "ty.exe", "oxlint.exe")) {
        $target = Join-Path $InstallDir $tool
        if ((Test-Path -LiteralPath $target) -and -not (Test-ZtestBinary $target)) { continue }
        $backup = Get-LatestBackup $target
        Remove-Binary $target
        if ($backup) { Move-Item -Force -LiteralPath $backup -Destination $target }
    }
    # Put back the user's own skill files, or remove ours. A file ztest did not write is left alone.
    foreach ($rel in @(
        ".claude\skills\zentest\SKILL.md",
        ".codex\skills\zentest\SKILL.md",
        ".cursor\skills\zentest\SKILL.md",
        ".grok\skills\zentest\SKILL.md",
        ".gemini\antigravity\skills\zentest\SKILL.md",
        ".config\opencode\skills\zentest\SKILL.md",
        ".config\ztest\aider\CONVENTIONS.zentest.md",
        ".raptor\skills\zentest\SKILL.md"
    )) {
        $skill = Join-Path $AgentHome $rel
        $exists = Test-Path -LiteralPath $skill
        if ($exists -and -not (Select-String -LiteralPath $skill -SimpleMatch '<!-- ztest:agent:v' -Quiet)) { continue }
        $backup = Get-LatestBackup $skill
        if ($backup) {
            Move-Item -Force -LiteralPath $backup -Destination $skill
        } elseif ($exists) {
            Remove-Item -Force -LiteralPath $skill
            $skillDir = Split-Path -Parent $skill
            if (-not (Get-ChildItem -LiteralPath $skillDir -Force)) { Remove-Item -Force -LiteralPath $skillDir }
        }
    }
    Remove-Binary (Join-Path $InstallDir "ztest.exe")
    Remove-RetiredBinaries
    Write-Host "ZenTest cleanly uninstalled from $InstallDir"
    exit 0
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$ScratchBase = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME "AppData\Local" }
$WorkDir = Join-Path $ScratchBase ("ztest\build-tmp\install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

# This script runs inside the caller's session: whatever it sets is put back at the end.
$SavedEnv = @{}
foreach ($name in @("CARGO_BUILD_JOBS", "ZTEST_INSTALL_DIR", "ZTEST_AGENT_HOME")) {
    $SavedEnv[$name] = [Environment]::GetEnvironmentVariable($name)
}

try {
    $StageExe = Join-Path $WorkDir "ztest-stage.exe"
    if ($FromSource -ne "") {
        if (-not $env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS = "4" }
        # Named explicitly, so a cargo config cannot send the build elsewhere and leave an old binary here.
        $BuildDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $FromSource "target" }
        cargo build --release --locked --manifest-path (Join-Path $FromSource "Cargo.toml") --target-dir $BuildDir
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
        Copy-Item -Force (Join-Path $BuildDir "release\ztest.exe") $StageExe
    } else {
        $Arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64" -or $env:PROCESSOR_ARCHITEW6432 -eq "ARM64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
        $Asset = "ztest-$Arch.zip"
        $ZipPath = Join-Path $WorkDir $Asset
        $SumsPath = Join-Path $WorkDir "SHA256SUMS"
        Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/$RepoSlug/releases/latest/download/$Asset" -OutFile $ZipPath
        Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/$RepoSlug/releases/latest/download/SHA256SUMS" -OutFile $SumsPath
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
    Remove-RetiredBinaries
    Remove-Binary $FinalExe
    Move-Item -Force $StageExe $FinalExe

    # Before any other `ztest` run, which could otherwise start a background update.
    if ($NoAutoUpdate) {
        & $FinalExe auto-update off
        if ($LASTEXITCODE -ne 0) { throw "ztest auto-update off failed with exit code $LASTEXITCODE" }
    }

    if (-not $BinOnly) {
        $AuditArgs = @("--audit-agents", "--fix")
        if ($Auto -or $Shims) { $AuditArgs += "--shims" }
        if ($CargoShim) { $AuditArgs += "--cargo-shim" }

        $env:ZTEST_INSTALL_DIR = $InstallDir
        $env:ZTEST_AGENT_HOME = $AgentHome
        & $FinalExe @AuditArgs
        if ($LASTEXITCODE -ne 0) { throw "ztest --audit-agents failed with exit code $LASTEXITCODE" }
    }

    Add-UserPathEntry $InstallDir
    Write-Host "Installed ztest -> $FinalExe"
} finally {
    foreach ($name in $SavedEnv.Keys) {
        if ($null -eq $SavedEnv[$name]) {
            Remove-Item "Env:$name" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$name" $SavedEnv[$name]
        }
    }
    if (Test-Path $WorkDir) { Remove-Item -Recurse -Force $WorkDir }
}
