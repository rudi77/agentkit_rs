<#
.SYNOPSIS
    agentkit-Setup für Windows — herunterladen, installieren, konfigurieren.

.DESCRIPTION
    Ein Aufruf, drei Dinge:

      1. `agentkit.exe` aus dem GitHub-Release holen und nach
         %LOCALAPPDATA%\Programs\agentkit\bin legen,
      2. dieses Verzeichnis in den PATH des *Benutzers* aufnehmen (kein Admin,
         kein Installer, keine Uninstall-/COM-Registry-Einträge — nur die
         PATH-Variable des angemeldeten Nutzers, die `-Uninstall` wieder aufräumt),
      3. die Konfiguration unter %USERPROFILE%\.agentkit\config.json anlegen.

    Danach trägt der Anwender dort nur noch seine Azure-Werte ein (endpoint,
    api_key, deployment) — `agentkit config show` prüft, ob es passt.

.PARAMETER Version
    Release-Tag (z. B. v0.1.0) oder 'latest' (Default).

.PARAMETER InstallDir
    Zielverzeichnis (Default: %LOCALAPPDATA%\Programs\agentkit). Die Executable
    landet in dessen Unterordner `bin`.

.PARAMETER NoPath
    PATH unangetastet lassen (die Executable ist dann nur per vollem Pfad erreichbar).

.PARAMETER NoCompletions
    Keine PowerShell-Vervollständigung an $PROFILE anhängen.

.PARAMETER NoTui
    Die schlanke Variante ohne Terminal-UI installieren (kein ratatui) — gedacht für
    Skripte, Pipelines und CI, wo `--tui` nie startet. CLI, REPL, `--format json`,
    Exit-Codes und `read-pdf` sind identisch; nur `--tui` weist sich selbst ab.

.PARAMETER FromSource
    Nicht herunterladen, sondern lokal mit cargo bauen (braucht Rust; ohne Klon
    zusätzlich git). Respektiert -NoTui.

.PARAMETER WithExamples
    Zusätzlich die Beispiele (accounts_payable, pr_review inkl. ADO-Reviewer,
    coding_swarm, …) aus dem Release nach <InstallDir>\examples entpacken.

.PARAMETER Uninstall
    Executable und PATH-Eintrag entfernen. Die Konfiguration bleibt erhalten.

.EXAMPLE
    # Der Normalfall — herunterladen und ausführen:
    irm https://raw.githubusercontent.com/rudi77/agentkit_rs/main/scripts/agentkit_setup.ps1 | iex

.EXAMPLE
    # Mit Optionen (iex kann keine Parameter durchreichen -> Scriptblock):
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/rudi77/agentkit_rs/main/scripts/agentkit_setup.ps1))) -Version v0.1.0

.EXAMPLE
    # Schlanke Automatisierungs-Variante (ohne Terminal-UI):
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/rudi77/agentkit_rs/main/scripts/agentkit_setup.ps1))) -NoTui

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

# Zwei Release-Varianten, derselbe Agent-Kern — nur der Feature-Satz unterscheidet sie.
# `pdf`, `ctxman`, `tiktoken`, `graph`, `work` und `viz` sind in BEIDEN drin; `tui` nur
# in der vollen. $Features gilt für -FromSource und MUSS zum jeweiligen Asset passen:
# Wer aus dem Quellcode baut, soll dieselbe Binary bekommen wie der Download, nicht
# eine stillschweigend dünnere (siehe .github/workflows/release.yml).
if ($NoTui) {
    $Asset    = 'agentkit-cli-windows-x86_64.exe'
    $Features = 'pdf ctxman tiktoken graph work viz'
    $Label    = 'ohne Terminal-UI (schlank, für Skripte/Automatisierung)'
} else {
    $Asset    = 'agentkit-windows-x86_64.exe'
    $Features = 'tui pdf ctxman tiktoken graph work viz'
    $Label    = 'mit Terminal-UI'
}

$BinDir = Join-Path $InstallDir 'bin'
$ExePath = Join-Path $BinDir 'agentkit.exe'

function Write-Info($m) { Write-Host "» $m" -ForegroundColor Cyan }
function Write-Ok($m)   { Write-Host "✓ $m" -ForegroundColor Green }
function Write-Warn2($m){ Write-Host "! $m" -ForegroundColor Yellow }
function Have($cmd)     { [bool](Get-Command $cmd -ErrorAction SilentlyContinue) }

# --------------------------------------------------------------------- PATH
# Der Benutzer-PATH (HKCU\Environment) ist die einzige Stelle, die wir anfassen —
# das ist es, was "in den PATH aufnehmen" unter Windows heißt. Idempotent, ohne Admin.

function Get-UserPathEntries {
    $raw = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $raw) { return @() }
    return @($raw -split ';' | Where-Object { $_ -ne '' })
}

function Add-ToUserPath($dir) {
    $entries = Get-UserPathEntries
    if ($entries -contains $dir) {
        Write-Ok "PATH enthält bereits: $dir"
    } else {
        $new = (@($entries) + $dir) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $new, 'User')
        Write-Ok "PATH (Benutzer) ergänzt um: $dir"
    }
    # Aktuelle Sitzung sofort nutzbar machen (sonst erst nach Neustart der Shell).
    if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
}

function Remove-FromUserPath($dir) {
    $entries = Get-UserPathEntries
    if ($entries -notcontains $dir) { return }
    $new = ($entries | Where-Object { $_ -ne $dir }) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $new, 'User')
    Write-Ok "PATH-Eintrag entfernt: $dir"
}

# ---------------------------------------------------------------- Uninstall
if ($Uninstall) {
    Write-Info "Deinstalliere agentkit …"
    Remove-FromUserPath $BinDir
    if (Test-Path $InstallDir) {
        try {
            Remove-Item -Recurse -Force $InstallDir
            Write-Ok "Entfernt: $InstallDir"
        } catch {
            Write-Warn2 "Konnte $InstallDir nicht löschen (läuft agentkit noch?): $($_.Exception.Message)"
        }
    } else {
        Write-Warn2 "Nicht installiert: $InstallDir"
    }
    $cfg = Join-Path $env:USERPROFILE '.agentkit'
    if (Test-Path $cfg) { Write-Warn2 "Konfiguration bleibt erhalten: $cfg (bei Bedarf selbst löschen)" }
    Write-Ok 'Fertig.'
    return
}

# ------------------------------------------------------------------ Vorprüfung
if ($PSVersionTable.PSVersion.Major -lt 5) {
    throw "PowerShell 5+ nötig (gefunden: $($PSVersionTable.PSVersion))."
}
# Windows PowerShell 5 spricht ohne diesen Schalter noch TLS 1.0 -> GitHub lehnt ab.
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch {}

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

# Läuft die Executable gerade? Dann ist sie gesperrt und das Kopieren schlüge mittendrin fehl.
# Verglichen wird der Pfad, nicht der Name: ein agentkit aus einem anderen Verzeichnis
# (etwa ein eigener Build) sperrt diese Datei nicht. Ein Prozess, dessen Pfad sich nicht
# lesen lässt (fremder Benutzer, 32-Bit-Shell), zählt vorsichtshalber als dieser.
if (Test-Path $ExePath) {
    $ziel = (Resolve-Path $ExePath).Path
    $laeuft = Get-Process -Name 'agentkit' -ErrorAction SilentlyContinue |
        Where-Object { -not $_.Path -or [string]::Equals($_.Path, $ziel, [StringComparison]::OrdinalIgnoreCase) }
    if ($laeuft) {
        throw "agentkit läuft gerade ($ziel) — bitte beenden und erneut ausführen."
    }
}

# ------------------------------------------------------- Executable besorgen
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
    Write-Info "Lade $Asset ($Version, $Label) …"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "agentkit-$([guid]::NewGuid()).exe"
    $url = Get-AssetUrl $Asset
    try {
        Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing
    } catch {
        # Releases bis v0.10.0 kannten nur ein Windows-Asset, und zwar unter altem Namen.
        # Wer eine solche Version pinnt, soll nicht ins Leere laufen.
        $legacy = 'agentkit-rust-windows-x86_64.exe'
        if (-not $NoTui) {
            try {
                Write-Warn2 "$Asset nicht gefunden — versuche $legacy (Release vor v0.11.0) …"
                Invoke-WebRequest -Uri (Get-AssetUrl $legacy) -OutFile $tmp -UseBasicParsing
                Move-Item -Force $tmp $ExePath
                Write-Ok "Installiert: $ExePath"
                return
            } catch { }
        }
        Remove-Item $tmp -ErrorAction SilentlyContinue
        throw "Download fehlgeschlagen ($url): $($_.Exception.Message)`n" +
              "  Gibt es ein Release mit diesem Asset? Sonst aus dem Quellcode bauen:`n" +
              "  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/$Repo/main/scripts/agentkit_setup.ps1))) -FromSource"
    }
    try {
        Confirm-AssetChecksum $tmp $Asset
    } catch {
        Remove-Item $tmp -ErrorAction SilentlyContinue
        throw
    }
    # Die Vorprüfung vergleicht Pfade als Text; läuft die Datei unter einer anderen
    # Schreibweise (Kurzname, Verknüpfung), fällt die Sperre erst hier auf.
    try {
        Move-Item -Force $tmp $ExePath
    } catch {
        Remove-Item $tmp -ErrorAction SilentlyContinue
        throw "$ExePath ließ sich nicht ersetzen — läuft agentkit gerade? Beenden und erneut ausführen. ($($_.Exception.Message))"
    }
    Write-Ok "Installiert: $ExePath"
}

function Install-FromSource {
    if (-not (Have 'cargo')) { throw "cargo nicht gefunden. Rust installieren: https://rustup.rs" }

    # Aus einem Klon heraus (Skript liegt in <repo>\scripts\) bauen wir direkt; wird das
    # Skript per `irm | iex` ausgeführt, gibt es kein $PSScriptRoot -> flach klonen.
    $rustDir = if ($PSScriptRoot) { Join-Path (Split-Path -Parent $PSScriptRoot) 'agentkit_app' } else { $null }
    $clone = $null
    if (-not ($rustDir -and (Test-Path (Join-Path $rustDir 'Cargo.toml')))) {
        if (-not (Have 'git')) { throw "git nicht gefunden (nötig, um die Quellen zu holen)." }
        $clone = Join-Path ([IO.Path]::GetTempPath()) "agentkit-src-$([guid]::NewGuid())"
        Write-Info "Klone $Repo …"
        git clone --depth 1 "https://github.com/$Repo.git" $clone 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "git clone fehlgeschlagen." }
        $rustDir = Join-Path $clone 'agentkit_app'
    }

    Write-Info "Baue agentkit ($Label, Features: $Features) — das dauert ein paar Minuten …"
    cargo build --locked --release --manifest-path (Join-Path $rustDir 'Cargo.toml') --bin agentkit --features "$Features"
    if ($LASTEXITCODE -ne 0) { throw "cargo build fehlgeschlagen." }

    Copy-Item -Force (Join-Path $rustDir 'target\release\agentkit.exe') $ExePath
    Write-Ok "Installiert: $ExePath"
    if ($clone) { Remove-Item -Recurse -Force $clone -ErrorAction SilentlyContinue }
}

if ($FromSource) { Install-FromSource } else { Install-FromRelease }

# ------------------------------------------------------------------ Beispiele
# Ab v0.13.0 liegt `agentkit-examples.zip` im Release; entpackt nach
# <InstallDir>\examples (VERSION-Datei im Archiv nennt den Release-Stand).
if ($WithExamples) {
    $zipUrl = Get-AssetUrl 'agentkit-examples.zip'
    $zipTmp = Join-Path ([IO.Path]::GetTempPath()) "agentkit-examples-$([guid]::NewGuid()).zip"
    Write-Info "Lade Beispiele ($Version) …"
    try {
        Invoke-WebRequest -Uri $zipUrl -OutFile $zipTmp -UseBasicParsing
        Confirm-AssetChecksum $zipTmp 'agentkit-examples.zip'
        Expand-Archive -Path $zipTmp -DestinationPath $InstallDir -Force
        Write-Ok "Beispiele installiert: $(Join-Path $InstallDir 'examples')"
    } catch {
        Write-Warn2 "Beispiele übersprungen ($zipUrl): $($_.Exception.Message) — gibt es das Asset erst ab v0.13.0?"
    } finally {
        Remove-Item $zipTmp -ErrorAction SilentlyContinue
    }
}

# ---------------------------------------------------------------------- PATH
if ($NoPath) {
    Write-Warn2 "PATH unverändert (-NoPath). Aufruf über: $ExePath"
} else {
    Add-ToUserPath $BinDir
}

# -------------------------------------------------------------- Konfiguration
# Die Vorlage kommt aus der Executable selbst (`agentkit config init`) — so gibt es
# genau eine Quelle der Wahrheit für das Config-Format, nicht zwei.
Write-Info "Lege die Konfiguration an …"
& $ExePath config init
$ConfigPath = (& $ExePath config path)

# ---------------------------------------------------------------- Completions
if (-not $NoCompletions) {
    $marker = '# agentkit completions (auto)'
    try {
        if ((Test-Path $PROFILE) -and (Select-String -Path $PROFILE -SimpleMatch $marker -Quiet)) {
            Write-Ok 'PowerShell-Vervollständigung bereits eingerichtet.'
        } else {
            $dir = Split-Path -Parent $PROFILE
            if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
            Add-Content -Path $PROFILE -Value "`n$marker"
            & $ExePath completions powershell | Add-Content -Path $PROFILE
            Write-Ok "PowerShell-Vervollständigung an `$PROFILE angehängt (neue Shell starten)."
        }
    } catch {
        Write-Warn2 "Vervollständigung übersprungen: $($_.Exception.Message)"
    }
}

# ---------------------------------------------------------------- Abschluss
$ver = (& $ExePath --version)
Write-Host ''
Write-Ok "$ver ist installiert — $Label."
Write-Host ''
Write-Host 'Noch ein Schritt — Azure-Werte eintragen:' -ForegroundColor White
Write-Host "  notepad `"$ConfigPath`"" -ForegroundColor White
Write-Host '      endpoint    https://<deine-ressource>.openai.azure.com'
Write-Host '      api_key     <dein Azure-API-Key>'
Write-Host '      deployment  <dein Deployment-Name>'
Write-Host ''
Write-Host 'Danach (neue Shell, damit der PATH greift):' -ForegroundColor White
Write-Host '  agentkit config show          # prüft die Konfiguration'
Write-Host '  agentkit "Was ist 17 + 25?"   # One-shot'
Write-Host '  agentkit                      # interaktive Session'
if ($NoTui) {
    Write-Host '  cat log.txt | agentkit -p "Fasse zusammen"   # als Unix-Filter (stdout = nur das Resultat)'
    Write-Host '  (diese Variante hat kein --tui — dafür `-NoTui` weglassen)' -ForegroundColor DarkGray
} else {
    Write-Host '  agentkit --tui                # Terminal-UI'
}
Write-Host ''
Write-Host 'Ohne Azure-Werte läuft agentkit im netzfreien Demo-Modus.' -ForegroundColor DarkGray
Write-Host "Deinstallieren: agentkit_setup.ps1 -Uninstall" -ForegroundColor DarkGray
