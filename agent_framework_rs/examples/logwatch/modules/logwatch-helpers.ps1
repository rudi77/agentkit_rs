<#
    Hilfsfunktionen für logwatch (dot-sourced von Invoke-LogWatch.ps1).

    Reines PowerShell. Zwei Dinge, die deterministisch sind und deshalb KEIN Modell brauchen:

      1. Welche Zeilen sind NEU?   -> Zeilen-Offset je Datei in state/offsets.json (wie `tail -f`).
      2. Welcher Logtyp ist das?   -> Erkennung am Kopf/Namen der Datei.

    Agents classify the current log and compare findings with earlier reports.
    PowerShell selects candidates and records new reports after comparison.
#>

# --- .env laden (Werte aus Datei haben Vorrang) --------------------------------------
function Import-DotEnv {
    param([string]$Path)
    if (-not (Test-Path $Path)) { return $false }
    foreach ($line in Get-Content -Path $Path) {
        $t = $line.Trim()
        if (-not $t -or $t.StartsWith('#')) { continue }
        $kv = $t -split '=', 2
        if ($kv.Count -ne 2) { continue }
        Set-Item -Path ("Env:" + $kv[0].Trim()) -Value ($kv[1].Trim().Trim('"').Trim("'"))
    }
    return $true
}

# --- agentkit-Executable auflösen ----------------------------------------------------
function Resolve-Agentkit {
    param([string]$Explicit, [string]$RepoDir)
    if ($Explicit) {
        if (Test-Path $Explicit) { return (Resolve-Path $Explicit).Path }
        throw "agentkit nicht gefunden: $Explicit"
    }
    foreach ($rel in @('..\agentkit_app\target\release\agentkit.exe', '..\agentkit_app\target\debug\agentkit.exe', '../agentkit_app/target/release/agentkit', '../agentkit_app/target/debug/agentkit')) {
        $p = Join-Path $RepoDir $rel
        if (Test-Path $p) { return (Resolve-Path $p).Path }
    }
    $cmd = Get-Command agentkit -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw "Keine agentkit-Executable gefunden. Baue: cargo build --release --manifest-path agentkit_app/Cargo.toml."
}

# --- Ausgabe -------------------------------------------------------------------------
function Write-Head($m) { Write-Host "`n=== $m ===" -ForegroundColor Cyan }
function Write-Step($m) { Write-Host "  -> $m" -ForegroundColor DarkGray }
function Write-Okay($m) { Write-Host "  [ok] $m" -ForegroundColor Green }
function Write-Neu($m) { Write-Host "  [NEU] $m" -ForegroundColor Yellow }
function Write-Ruhig($m) { Write-Host "  [--] $m" -ForegroundColor DarkGray }
function Write-Fail($m) { Write-Host "  [!!] $m" -ForegroundColor Red }

# --- Logtyp erkennen: bestimmt, WELCHEN Skill der Agent laden soll --------------------
# Bewusst simpel und deterministisch — der Agent soll den Skill WÄHLEN, nicht raten müssen,
# womit er es zu tun hat.
function Get-LogType {
    param([string]$Path)
    $name = (Split-Path -Leaf $Path).ToLower()
    if ($name -like '*iis*' -or $name -like 'u_ex*') { return 'iis' }
    if ($name -like '*postgres*' -or $name -like '*pg*') { return 'postgres' }
    if ($name -like '*evt*' -or $name -like '*eventlog*') { return 'windows-eventlog' }

    # Fallback: in die Datei schauen.
    $kopf = Get-Content -Path $Path -TotalCount 20 -ErrorAction SilentlyContinue
    if ($kopf -match '^#Software: Microsoft Internet Information Services') { return 'iis' }
    if ($kopf -match 'LOG:|FATAL:|STATEMENT:') { return 'postgres' }
    return 'unbekannt'
}

# --- Offsets: was wurde in einem früheren Lauf schon gelesen? ------------------------
function Get-OffsetStore {
    param([string]$StateDir)
    $p = Join-Path $StateDir 'offsets.json'
    if (-not (Test-Path $p)) { return @{} }
    $obj = Get-Content -Path $p -Raw | ConvertFrom-Json
    $h = @{}
    foreach ($prop in $obj.PSObject.Properties) { $h[$prop.Name] = [int]$prop.Value }
    return $h
}

function Save-OffsetStore {
    param([string]$StateDir, [hashtable]$Store)
    New-Item -ItemType Directory -Force -Path $StateDir | Out-Null
    ([pscustomobject]$Store | ConvertTo-Json) | Set-Content -Path (Join-Path $StateDir 'offsets.json') -Encoding utf8
}

# --- Die neuen Zeilen einer Datei (wie `tail -f`) ------------------------------------
# Gibt @{ neu = @(...); gesamt = N; ab_zeile = M } zurück. Schrumpft die Datei (Rotation),
# wird von vorn gelesen.
function Get-NewLines {
    param([string]$Path, [hashtable]$Store, [switch]$Replay)

    $key = Split-Path -Leaf $Path
    $alle = @(Get-Content -Path $Path -ErrorAction Stop)
    $gesehen = if ($Replay) { 0 } elseif ($Store.ContainsKey($key)) { $Store[$key] } else { 0 }

    # Logrotation: Datei ist kürzer als beim letzten Mal -> von vorn.
    if ($gesehen -gt $alle.Count) { $gesehen = 0 }

    # Direkte Zuweisung, KEIN `$neu = if (…) { @(…) }`: Die Ausgabe eines if-Blocks läuft
    # über den Pipeline-Stream, und der entpackt ein einelementiges Array zum Skalar. Aus
    # @('zeile4') würde die Zeichenkette 'zeile4' — und `.neu[0]` läge dann bei 'z'.
    $neu = @()
    if ($gesehen -lt $alle.Count) { $neu = @($alle[$gesehen..($alle.Count - 1)]) }

    # Bewusst eine Hashtable und KEIN [pscustomobject]: dessen Konvertierung entpackt
    # ebenfalls Arrays — ein einelementiges würde zum String, ein leeres zu $null (und
    # `@($null).Count` ist 1, nicht 0). Beides sind genau die Fälle des Dauerbetriebs:
    # eine einzelne neue Logzeile bzw. gar keine. Eine Hashtable gibt zurück, was man
    # hineingelegt hat.
    @{
        datei    = $key
        neu      = $neu
        gesamt   = $alle.Count
        ab_zeile = $gesehen + 1
    }
}

# --- Kommentarzeilen raus (IIS-Header etc.) ------------------------------------------
function Remove-LogComments {
    param([string[]]$Lines)
    @($Lines | Where-Object { $_ -and -not $_.StartsWith('#') })
}

# Match the previous recall tool's top three by shared words in the text and tags.
# Use the stable signature as the query. The model decides whether a match is relevant.
function Get-ComparisonInput {
    param([string]$MemoryPath, [object[]]$Befunde)

    $history = @()
    if (Test-Path -LiteralPath $MemoryPath) {
        $history = @(Get-Content -LiteralPath $MemoryPath | ForEach-Object { $_ | ConvertFrom-Json })
    }
    foreach ($finding in $Befunde) {
        $terms = @($finding.signatur -split '\s+' | Where-Object { $_ } | Sort-Object -Unique)
        $matchesByScore = foreach ($record in $history) {
            $words = @($record.text -split '\s+') + @($record.tags)
            $score = @($terms | Where-Object { $words -contains $_ }).Count
            if ($score -gt 0) { [pscustomobject]@{ score = $score; text = $record.text } }
        }
        $prior = @($matchesByScore | Sort-Object score -Descending -Stable | Select-Object -First 3 -ExpandProperty text)
        [pscustomobject]@{ finding = $finding; prior = $prior }
    }
}

# Keep the original text + tags JSONL format so earlier runs remain searchable.
function Add-ToMemory {
    param([string]$MemoryPath, [object[]]$Befunde, [string]$Datum)

    if (-not $Befunde -or $Befunde.Count -eq 0) { return 0 }
    $dir = Split-Path -Parent $MemoryPath
    if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }

    $n = 0
    foreach ($b in $Befunde) {
        if (-not $b.signatur) { continue }
        $ausgang = if ($b.ausgang) { " Ausgang: $($b.ausgang)." } else { '' }
        $text = "GEMELDET am ${Datum}: $($b.signatur) — $($b.was)$ausgang Bereits berichtet, nicht erneut melden."

        # Tags also match signatures whose words have punctuation attached in the text.
        $tags = @($b.signatur -split '[^\w\./]+' | Where-Object { $_.Length -gt 2 } | ForEach-Object { $_.ToLower() })

        $eintrag = [pscustomobject]@{ text = $text; tags = $tags }
        Add-Content -Path $MemoryPath -Value ($eintrag | ConvertTo-Json -Compress) -Encoding utf8
        $n++
    }
    return $n
}

# Seed common background noise once so the first comparison has examples.
function Initialize-NoiseMemory {
    param([string]$MemoryPath)
    if (Test-Path $MemoryPath) { return 0 }
    $rauschen = @(
        @{ t = 'RAUSCHEN: HTTP 404 auf /favicon.ico — normales Browser-Verhalten, niemals melden.'; g = @('404', 'favicon.ico', 'favicon') },
        @{ t = 'RAUSCHEN: HTTP 404 auf /robots.txt — normales Crawler-Verhalten, niemals melden.'; g = @('404', 'robots.txt', 'robots') },
        @{ t = 'RAUSCHEN: HTTP 404 von Scannern auf /wp-login.php oder /.env — Internet-Grundrauschen, solange kein 2xx zurueckkommt.'; g = @('404', 'wp-login.php', 'scanner', 'env') },
        @{ t = 'RAUSCHEN: PostgreSQL checkpoint starting/complete — Routine, niemals melden.'; g = @('checkpoint', 'postgresql', 'postgres') },
        @{ t = 'RAUSCHEN: PostgreSQL automatic vacuum / autovacuum — Routine, niemals melden.'; g = @('vacuum', 'autovacuum', 'postgresql', 'postgres') }
    )
    foreach ($r in $rauschen) {
        $eintrag = [pscustomobject]@{ text = $r.t; tags = $r.g }
        Add-Content -Path $MemoryPath -Value ($eintrag | ConvertTo-Json -Compress) -Encoding utf8
    }
    return $rauschen.Count
}
