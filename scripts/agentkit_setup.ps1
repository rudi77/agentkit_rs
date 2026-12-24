<#
.SYNOPSIS
    agentkit setup for Windows - download, install, configure.

.DESCRIPTION
    One call, three things:

      1. fetch `agentkit.exe` from the GitHub release and put it into
         %LOCALAPPDATA%\Programs\agentkit\bin,
      2. add that directory to the *user* PATH (no admin, no installer, no
         uninstall or COM registry entries - only the PATH variable of the
         signed-in user, which `-Uninstall` cleans up again),
      3. create the configuration at %USERPROFILE%\.agentkit\config.json.

    After that the user only enters the Azure values there (endpoint,
    api_key, deployment) - `agentkit config show` checks that they fit.

.PARAMETER Version
    Release tag (e.g. v0.1.0) or 'latest' (default).

.PARAMETER InstallDir
    Target directory (default: %LOCALAPPDATA%\Programs\agentkit). The executable
    goes into its subfolder `bin`.

.PARAMETER NoPath
    Leave PATH untouched (the executable is then reachable only by its full path).

.PARAMETER NoCompletions
    Do not append PowerShell completions to $PROFILE.

.PARAMETER NoTui
    Install the slim variant without terminal UI (no ratatui) - meant for
    scripts, pipelines and CI, where `--tui` never starts. CLI, REPL, `--format json`,
    exit codes and `read-pdf` are identical; only `--tui` refuses to start.

.PARAMETER FromSource
    Do not download; build locally with cargo instead (needs Rust; without a
    clone also git). Respects -NoTui.

.PARAMETER WithExamples
    Also unpack the examples (accounts_payable, pr_review incl. ADO reviewer,
    coding_swarm, ...) from the release into <InstallDir>\examples.

.PARAMETER Uninstall
    Remove the executable and the PATH entry. The configuration is kept.

.EXAMPLE
    # The normal case - download and run:
    irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1 | iex

.EXAMPLE
    # With options (iex cannot pass parameters -> script block):
    & ([scriptblock]::Create((irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1))) -Version v0.1.0

.EXAMPLE
    # Slim automation variant (without terminal UI):
    & ([scriptblock]::Create((irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1))) -NoTui

.EXAMPLE
    .\scripts\agentkit_setup.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [string]$Version = 'latest',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\agentkit'),
    [switch]$NoPath,
    [switch]$NoCompletions,
    [switch]$NoTui,
    [switch]$FromSource,
    [switch]$WithExamples,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'

$Repo = 'rudi77/agentkit_rs'

# Two release variants, the same agent core - only the feature set differs.
# `pdf`, `ctxman`, `tiktoken`, `graph`, `work` and `viz` are in BOTH; `tui` only
# in the full one. $Features applies to -FromSource and MUST match the asset:
# a build from source must get the same binary as the download, not a
# silently thinner one (see .github/workflows/release.yml).
if ($NoTui) {
    $Asset    = 'agentkit-cli-windows-x86_64.exe'
    $Features = 'pdf ctxman tiktoken graph work viz sandbox'
    $Label    = 'without terminal UI (slim, for scripts/automation)'
} else {
    $Asset    = 'agentkit-windows-x86_64.exe'
    $Features = 'tui pdf ctxman tiktoken graph work viz sandbox'
    $Label    = 'with terminal UI'
}

$BinDir = Join-Path $InstallDir 'bin'
$ExePath = Join-Path $BinDir 'agentkit.exe'
$ExamplesDir = Join-Path $InstallDir 'examples'

# Messages stay ASCII: Windows PowerShell 5.1 reads a script without BOM in the
# ANSI code page, so any non-ASCII character can break parsing.
function Write-Info($m) { Write-Host "> $m" -ForegroundColor Cyan }
function Write-Ok($m)   { Write-Host "+ $m" -ForegroundColor Green }
function Write-Warn2($m){ Write-Host "! $m" -ForegroundColor Yellow }
function Have($cmd)     { [bool](Get-Command $cmd -ErrorAction SilentlyContinue) }

# --------------------------------------------------------------------- PATH
# The user PATH (HKCU\Environment) is the only place we touch - that is what
# "add to PATH" means on Windows. Idempotent, no admin.

function Get-UserPathEntries {
    $raw = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $raw) { return @() }
    return @($raw -split ';' | Where-Object { $_ -ne '' })
}

function Add-ToUserPath($dir) {
    $entries = Get-UserPathEntries
    if ($entries -contains $dir) {
        Write-Ok "PATH already contains: $dir"
    } else {
        $new = (@($entries) + $dir) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $new, 'User')
        Write-Ok "Added to the user PATH: $dir"
    }
    # Make the current session usable right away (otherwise only after a shell restart).
    if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
}

function Remove-FromUserPath($dir) {
    $entries = Get-UserPathEntries
    if ($entries -notcontains $dir) { return }
    $new = ($entries | Where-Object { $_ -ne $dir }) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $new, 'User')
    Write-Ok "PATH entry removed: $dir"
}

# ---------------------------------------------------------------- Uninstall
# -InstallDir may be a directory that holds other programs too, so only our own
# files go: the executable and the unpacked examples. A directory goes when that
# leaves it empty.

# The release archive puts its tag into examples\VERSION and has carried
# examples\win_triage since the first archive. Any other directory of that name
# belongs to someone else.
function Test-OurExamples {
    $file = Join-Path $ExamplesDir 'VERSION'
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $false }
    if (-not (Test-Path -LiteralPath (Join-Path $ExamplesDir 'win_triage') -PathType Container)) { return $false }
    return "$(Get-Content -LiteralPath $file -TotalCount 1)" -match '^v\d+\.\d+\.\d+'
}

function Remove-IfEmpty($dir) {
    if (-not (Test-Path -LiteralPath $dir -PathType Container)) { return }
    if (@(Get-ChildItem -LiteralPath $dir -Force).Count -eq 0) { Remove-Item -LiteralPath $dir -Force }
}

if ($Uninstall) {
    Write-Info "Uninstalling agentkit ..."
    $ours = @($ExePath | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf })
    if (Test-OurExamples) { $ours += $ExamplesDir }
    if ($ours.Count -eq 0) { Write-Warn2 "Not installed: $InstallDir" }
    foreach ($path in $ours) {
        try {
            Remove-Item -LiteralPath $path -Recurse -Force
            Write-Ok "Removed: $path"
        } catch {
            Write-Warn2 "Could not delete $path (is agentkit still running?): $($_.Exception.Message)"
        }
    }
    Remove-IfEmpty $BinDir
    # With other programs in it, the entry may be older than agentkit.
    if (Test-Path -LiteralPath $BinDir) {
        if ((Get-UserPathEntries) -contains $BinDir) { Write-Warn2 "PATH entry kept, the directory still exists: $BinDir" }
    } else {
        Remove-FromUserPath $BinDir
    }
    Remove-IfEmpty $InstallDir
    if (Test-Path -LiteralPath $InstallDir) { Write-Warn2 "Kept, not empty: $InstallDir" }
    $cfg = Join-Path $env:USERPROFILE '.agentkit'
    if (Test-Path $cfg) { Write-Warn2 "Configuration kept: $cfg (delete it yourself if needed)" }
    Write-Ok 'Done.'
    return
}

# ----------------------------------------------------------------- Precheck
if ($PSVersionTable.PSVersion.Major -lt 5) {
    throw "PowerShell 5+ required (found: $($PSVersionTable.PSVersion))."
}
# Without this switch Windows PowerShell 5 still speaks TLS 1.0 -> GitHub refuses.
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch {}

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

# Is the executable running? Then it is locked and the copy would fail halfway.
# The path is compared, not the name: an agentkit from another directory
# (e.g. an own build) does not lock this file. A process whose path cannot be
# read (other user, 32-bit shell) counts as this one, to be safe.
if (Test-Path $ExePath) {
    $ziel = (Resolve-Path $ExePath).Path
    $laeuft = Get-Process -Name 'agentkit' -ErrorAction SilentlyContinue |
        Where-Object { -not $_.Path -or [string]::Equals($_.Path, $ziel, [StringComparison]::OrdinalIgnoreCase) }
    if ($laeuft) {
        throw "agentkit is running ($ziel) - stop it and run again."
    }
}

# --------------------------------------------------------- Fetch executable
function Get-AssetUrl($name) {
    if ($Version -eq 'latest') {
        return "https://github.com/$Repo/releases/latest/download/$name"
    }
    return "https://github.com/$Repo/releases/download/$Version/$name"
}

# Checks a download against the release's SHA256SUMS before it is used. A release
# that predates the file (HTTP 404) only gets a warning; any other failure to fetch
# it, a missing entry or a mismatch throws.
function Confirm-AssetChecksum($path, $name) {
    $sumsUrl = Get-AssetUrl 'SHA256SUMS'
    try {
        $sums = (Invoke-WebRequest -Uri $sumsUrl -UseBasicParsing).Content
    } catch {
        $status = 0
        if ($_.Exception.Response) { $status = [int]$_.Exception.Response.StatusCode }
        if ($status -eq 404) {
            Write-Warn2 "This release has no SHA256SUMS; the download is not verified."
            return
        }
        throw "Could not fetch SHA256SUMS ($sumsUrl): $($_.Exception.Message)"
    }
    if ($sums -is [byte[]]) { $sums = [Text.Encoding]::UTF8.GetString($sums) }
    $expected = $null
    foreach ($line in ($sums -split "`n")) {
        if ($line.Trim() -match '^([0-9a-fA-F]{64}) [ *](.+)$' -and $Matches[2] -eq $name) {
            $expected = $Matches[1]
            break
        }
    }
    if (-not $expected) { throw "SHA256SUMS of the release has no entry for $name." }
    $actual = (Get-FileHash -Algorithm SHA256 -Path $path).Hash
    if ($actual -ne $expected) {
        throw "Checksum mismatch for $name (expected $expected, got $actual)."
    }
    Write-Ok "Checksum of $name verified."
}

function Install-FromRelease {
    Write-Info "Downloading $Asset ($Version, $Label) ..."
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "agentkit-$([guid]::NewGuid()).exe"
    $url = Get-AssetUrl $Asset
    try {
        Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing
    } catch {
        # Older Windows releases used a different asset name. Only a missing
        # asset warrants a fallback. Both names share the verification path.
        if ($NoTui -or -not $_.Exception.Response -or [int]$_.Exception.Response.StatusCode -ne 404) {
            Remove-Item $tmp -ErrorAction SilentlyContinue
            throw
        }
        $Asset = 'agentkit-rust-windows-x86_64.exe'
        Write-Warn2 "Trying the legacy asset $Asset (releases before v0.11.0)."
        try {
            Invoke-WebRequest -Uri (Get-AssetUrl $Asset) -OutFile $tmp -UseBasicParsing
        } catch {
            Remove-Item $tmp -ErrorAction SilentlyContinue
            throw
        }
    }
    try {
        Confirm-AssetChecksum $tmp $Asset
    } catch {
        Remove-Item $tmp -ErrorAction SilentlyContinue
        throw
    }
    # The precheck compares paths as text; if the file runs under another
    # spelling (short name, link), the lock only shows up here.
    try {
        Move-Item -Force $tmp $ExePath
    } catch {
        Remove-Item $tmp -ErrorAction SilentlyContinue
        throw "Could not replace $ExePath - is agentkit running? Stop it and run again. ($($_.Exception.Message))"
    }
    Write-Ok "Installed: $ExePath"
}

function Install-FromSource {
    if (-not (Have 'cargo')) { throw "cargo not found. Install Rust: https://rustup.rs" }

    # From a clone (the script lives in <repo>\scripts\) we build directly; when the
    # script runs via `irm | iex`, there is no $PSScriptRoot -> shallow clone.
    $rustDir = if ($PSScriptRoot) { Join-Path (Split-Path -Parent $PSScriptRoot) 'agentkit_app' } else { $null }
    $clone = $null
    if (-not ($rustDir -and (Test-Path (Join-Path $rustDir 'Cargo.toml')))) {
        if (-not (Have 'git')) { throw "git not found (needed to fetch the sources)." }
        $clone = Join-Path ([IO.Path]::GetTempPath()) "agentkit-src-$([guid]::NewGuid())"
        Write-Info "Cloning $Repo ..."
        git clone --depth 1 "https://github.com/$Repo.git" $clone 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "git clone failed." }
        $rustDir = Join-Path $clone 'agentkit_app'
    }

    Write-Info "Building agentkit ($Label, features: $Features) - this takes a few minutes ..."
    cargo build --locked --release --manifest-path (Join-Path $rustDir 'Cargo.toml') --bin agentkit --features "$Features"
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed." }

    Copy-Item -Force (Join-Path $rustDir 'target\release\agentkit.exe') $ExePath
    Write-Ok "Installed: $ExePath"
    if ($clone) { Remove-Item -Recurse -Force $clone -ErrorAction SilentlyContinue }
}

if ($FromSource) { Install-FromSource } else { Install-FromRelease }

# ----------------------------------------------------------------- Examples
# Since v0.13.0 the release carries `agentkit-examples.zip`; it is unpacked into
# <InstallDir>\examples (the VERSION file in the archive names the release).
if ($WithExamples -and (Test-Path -LiteralPath $ExamplesDir) -and -not (Test-OurExamples)) {
    # Unpacking would mix our files with theirs, and -Uninstall removes the
    # whole directory.
    Write-Warn2 "Examples skipped: $ExamplesDir exists and is not from agentkit."
} elseif ($WithExamples) {
    $zipUrl = Get-AssetUrl 'agentkit-examples.zip'
    $zipTmp = Join-Path ([IO.Path]::GetTempPath()) "agentkit-examples-$([guid]::NewGuid()).zip"
    Write-Info "Downloading examples ($Version) ..."
    try {
        Invoke-WebRequest -Uri $zipUrl -OutFile $zipTmp -UseBasicParsing
        Confirm-AssetChecksum $zipTmp 'agentkit-examples.zip'
        Expand-Archive -Path $zipTmp -DestinationPath $InstallDir -Force
        Write-Ok "Examples installed: $ExamplesDir"
    } catch {
        Write-Warn2 "Examples skipped ($zipUrl): $($_.Exception.Message) - the asset exists from v0.13.0 on."
    } finally {
        Remove-Item $zipTmp -ErrorAction SilentlyContinue
    }
}

# ---------------------------------------------------------------------- PATH
if ($NoPath) {
    Write-Warn2 "PATH unchanged (-NoPath). Run it via: $ExePath"
} else {
    Add-ToUserPath $BinDir
}

# ------------------------------------------------------------ Configuration
# The template comes from the executable itself (`agentkit config init`), so there
# is exactly one source of truth for the config format, not two.
Write-Info "Creating the configuration ..."
& $ExePath config init
$ConfigPath = (& $ExePath config path)

# ---------------------------------------------------------------- Completions
if (-not $NoCompletions) {
    $marker = '# agentkit completions (auto)'
    try {
        if ((Test-Path $PROFILE) -and (Select-String -Path $PROFILE -SimpleMatch $marker -Quiet)) {
            Write-Ok 'PowerShell completions already set up.'
        } else {
            $dir = Split-Path -Parent $PROFILE
            if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
            Add-Content -Path $PROFILE -Value "`n$marker"
            & $ExePath completions powershell | Add-Content -Path $PROFILE
            Write-Ok "PowerShell completions appended to `$PROFILE (start a new shell)."
        }
    } catch {
        Write-Warn2 "Completions skipped: $($_.Exception.Message)"
    }
}

# -------------------------------------------------------------------- Finish
$ver = (& $ExePath --version)
Write-Host ''
Write-Ok "$ver is installed - $Label."
Write-Host ''
Write-Host 'One more step - enter the Azure values:' -ForegroundColor White
Write-Host "  notepad `"$ConfigPath`"" -ForegroundColor White
Write-Host '      endpoint    https://<your-resource>.openai.azure.com'
Write-Host '      api_key     <your Azure API key>'
Write-Host '      deployment  <your deployment name>'
Write-Host ''
Write-Host 'Then (in a new shell, so the PATH takes effect):' -ForegroundColor White
Write-Host '  agentkit config show          # checks the configuration'
Write-Host '  agentkit "What is 17 + 25?"   # one-shot'
Write-Host '  agentkit                      # interactive session'
if ($NoTui) {
    Write-Host '  cat log.txt | agentkit -p "Summarize"   # as a Unix filter (stdout = only the result)'
    Write-Host '  (this variant has no --tui; drop `-NoTui` to get it)' -ForegroundColor DarkGray
} else {
    Write-Host '  agentkit --tui                # terminal UI'
}
Write-Host ''
Write-Host 'Without a model provider an interactive session runs in the offline demo mode;' -ForegroundColor DarkGray
Write-Host 'scripts and pipes (-p) end with exit 3.' -ForegroundColor DarkGray
Write-Host "Uninstall: agentkit_setup.ps1 -Uninstall" -ForegroundColor DarkGray
