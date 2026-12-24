//! Installierbare Skills und Plugins (`agentkit skills …`, `agentkit plugins …`).
//!
//! Ein **Skill** ist ein Ordner mit `SKILL.md` (wie bei `--skills`). Ein
//! **Plugin** bündelt Skills, Befehle und Rollen unter einem Manifest
//! (`plugin.json`) — nur Text: keine Hooks, keine MCP-Server. Installiert wird
//! nach `<config_dir>/skills/<name>/` bzw. `<config_dir>/plugins/<name>/`; ein
//! ausgeschaltetes Plugin liegt in `<config_dir>/plugins-disabled/<name>/`, so
//! braucht es keine Zustandsdatei.
//!
//! Aufbau (hexagonal): die Domäne — Paketformat, Prüfung von Namen, Pfaden,
//! Bestandteilen und Befehlseinstellungen — arbeitet auf [`Items`] im Speicher
//! und kennt weder Dateisystem noch Netz. Adapter sind das Dateisystem unter
//! dem Config-Verzeichnis (jede Funktion bekommt es als `root`, damit Tests ein
//! eigenes nehmen) und der Download über die Naht [`crate::upgrade::Netz`].
//!
//! Das Paketformat ist JSON — je Eintrag relative Pfade auf UTF-8-Text — statt
//! eines Archivs: es braucht keine neue Dependency, und was ein Archiv an
//! Gefahren mitbringt (Symlinks, Gerätedateien, Rechte, Binärdaten), kann das
//! Format gar nicht darstellen.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::upgrade::{
    download_url, latest_release_tag, normalisiere_tag, verify_checksum, Netz, CHECKSUM_FILE, REPO,
};

/// Die Dateien eines Eintrags: relativer Pfad (mit `/`) → Text.
pub type Files = BTreeMap<String, String>;
/// Die Einträge eines Pakets: Name → Dateien.
pub type Items = BTreeMap<String, Files>;

/// Was installiert wird.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Skills,
    Plugins,
}

impl Kind {
    /// Verzeichnis unter `<config_dir>` und Wert von `kind` im Paket.
    fn dir(self) -> &'static str {
        match self {
            Kind::Skills => "skills",
            Kind::Plugins => "plugins",
        }
    }

    /// The asset name stays the same across release tags.
    pub fn asset(self) -> &'static str {
        match self {
            Kind::Skills => "agentkit-skills.json",
            Kind::Plugins => "agentkit-plugins.json",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Skills => "Skill",
            Kind::Plugins => "Plugin",
        }
    }

    /// Die Datei, an der ein Ordner als Eintrag zu erkennen ist.
    fn marker(self) -> &'static str {
        match self {
            Kind::Skills => "SKILL.md",
            Kind::Plugins => "plugin.json",
        }
    }
}

const FORMAT: &str = "agentkit-paket";
const FORMAT_VERSION: u64 = 1;
const MAX_NAME: usize = 64;
/// Obergrenzen gegen ein versehentlich gepacktes `target/` oder ein
/// aufgeblähtes Paket — ein Skill ist Anleitung, keine Datensammlung.
const MAX_FILES: usize = 500;
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 8;

/// Ausgeschaltete Plugins liegen hier statt unter `plugins/`.
const DISABLED_DIR: &str = "plugins-disabled";
/// Zwischenablage einer Installation, damit ein Fehler keinen halben Eintrag
/// hinterlässt. Liegt NEBEN `skills/` und `plugins/`, weil Skills alles unter
/// `skills/` laden würden, was eine `SKILL.md` hat.
const STAGING_DIR: &str = ".installieren";
/// Ab diesem Alter gilt eine Zwischenablage als Rest eines abgebrochenen
/// Laufs. Eine Installation schreibt höchstens `MAX_FILES` kleine Textdateien
/// und dauert Sekunden; eine Stunde ist weit jenseits davon.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Schlüssel, die ein Plugin-Manifest haben darf.
const MANIFEST_KEYS: &[&str] = &[
    "name",
    "version",
    "description",
    "author",
    "license",
    "homepage",
];

/// Einstellungen, die ein Plugin-Befehl setzen darf. Alles andere hebt
/// Freigaben auf (`yes`), startet Code (`hooks`, `mcp_config`, `mcp`),
/// erweitert die Sandbox (`allow_read`, `workspace`) oder liest Dateien
/// außerhalb des Plugins (`system_file`, `schema`, `skills`, `agents`,
/// `memory`, …) oder schaltet die `deny:`-Leitplanken des Projekts ab
/// (`no_project_instructions`) — das darf ein installiertes Paket nicht still tun.
///
/// `tools` fehlt bewusst: eine Werkzeug-Auswahl schaltet das Mitladen
/// installierter Skills ab (siehe `with_installed` im Binary), ein
/// Plugin-Befehl verlöre damit die Skills seines eigenen Plugins.
const COMMAND_KEYS: &[&str] = &[
    "description",
    "system",
    "strategy",
    "max_steps",
    "token_limit",
    "model",
    "format",
    "dry_run",
    "verify",
    "check",
    "shell_timeout",
    "timeout",
    "no_subagents",
    "no_swarm",
];

/// Nur abschaltbar, nicht auf einen Pfad setzbar.
const COMMAND_OFF_KEYS: &[&str] = &["graph", "ctx"];

// ------------------------------------------------------------------ Domäne

/// Ein gültiger Name: `[a-z0-9-]`, beginnt mit Buchstabe oder Ziffer,
/// höchstens 64 Zeichen. Er wird Verzeichnisname — mehr braucht es nicht, und
/// so kann er weder Pfad noch Option sein.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Prüft einen relativen Pfad im Paket. Erlaubt sind nur Bestandteile aus
/// `[A-Za-z0-9._-]`, die nicht mit `.` beginnen oder enden — damit gibt es
/// kein `..`, kein `/`-Präfix, kein `\`, kein `C:`, keine versteckte Datei
/// (`.mcp.json`) und keinen Namen, den Windows anders liest.
fn check_path(rel: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > MAX_DEPTH {
        return Err(format!("»{rel}« ist tiefer als {MAX_DEPTH} Ebenen"));
    }
    for part in &parts {
        let ok = !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !ok {
            return Err(format!("unzulässiger Pfad »{rel}«"));
        }
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit());
        if reserved {
            return Err(format!("»{rel}« ist unter Windows ein reservierter Name"));
        }
    }
    Ok(())
}

/// Prüft die Dateien eines Eintrags allgemein: Pfade, Größe, Text, und dass
/// keine zwei Pfade sich nur in der Groß-/Kleinschreibung unterscheiden (unter
/// Windows wäre das dieselbe Datei).
fn check_files(files: &Files) -> Result<(), String> {
    if files.is_empty() {
        return Err("enthält keine Dateien".to_string());
    }
    if files.len() > MAX_FILES {
        return Err(format!("mehr als {MAX_FILES} Dateien"));
    }
    let mut seen = BTreeSet::new();
    for (rel, text) in files {
        check_path(rel)?;
        if text.len() > MAX_FILE_BYTES {
            return Err(format!("»{rel}« ist größer als {MAX_FILE_BYTES} Bytes"));
        }
        if text.contains('\0') {
            return Err(format!("»{rel}« ist keine Textdatei"));
        }
        if !seen.insert(rel.to_lowercase()) {
            return Err(format!("»{rel}« kommt in anderer Schreibweise doppelt vor"));
        }
    }
    // Ein Pfad darf nicht zugleich Datei und Verzeichnis sein (`a` und `a/b`).
    for rel in files.keys() {
        for (i, _) in rel.match_indices('/') {
            if files.contains_key(&rel[..i]) {
                return Err(format!(
                    "»{}« ist Datei und Verzeichnis zugleich",
                    &rel[..i]
                ));
            }
        }
    }
    Ok(())
}

/// Prüft einen Skill: gültiger Name, `SKILL.md` vorhanden, ein
/// Frontmatter-`name` (falls gesetzt) gleich dem Ordnernamen — so verlangt es
/// der Agent-Skills-Standard, und nur so findet `remove NAME` ihn wieder.
fn check_skill(name: &str, files: &Files) -> Result<(), String> {
    let skill_md = files
        .get("SKILL.md")
        .ok_or_else(|| "SKILL.md fehlt".to_string())?;
    let fm = agentkit::parse_frontmatter(skill_md);
    if let Some((_, fm_name)) = fm.iter().find(|(k, _)| k == "name") {
        if fm_name != name {
            return Err(format!(
                "der Frontmatter-Name »{fm_name}« weicht vom Ordnernamen »{name}« ab"
            ));
        }
    }
    Ok(())
}

/// Prüft einen Plugin-Befehl (`commands/NAME.md`): nur Einstellungen aus
/// [`COMMAND_KEYS`] mit einem Wert im passenden Typ, `graph`/`ctx` nur als `false`. Läuft bei der Installation
/// UND beim Laden — eine von Hand geänderte Datei darf nicht mehr dürfen als
/// eine installierte.
pub fn check_plugin_command(text: &str) -> Result<(), String> {
    for (key, value) in agentkit::parse_frontmatter(text) {
        if COMMAND_KEYS.contains(&key.as_str()) {
            crate::profile::check_setting(&key, &crate::profile::from_frontmatter(&key, value))?;
            continue;
        }
        if COMMAND_OFF_KEYS.contains(&key.as_str()) {
            if value == "false" {
                continue;
            }
            return Err(format!(
                "»{key}« darf ein Plugin-Befehl nur abschalten (»{key}: false«)"
            ));
        }
        return Err(format!(
            "die Einstellung »{key}« ist in einem Plugin-Befehl nicht erlaubt — sie hebt \
             Freigaben auf, startet Code, erweitert die Sandbox oder liest Dateien außerhalb \
             des Plugins"
        ));
    }
    Ok(())
}

/// Prüft das Manifest: ein JSON-Objekt nur mit [`MANIFEST_KEYS`], `name` gleich
/// dem Eintrag.
fn check_manifest(name: &str, text: &str) -> Result<(), String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("plugin.json ist kein JSON: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "plugin.json ist kein Objekt".to_string())?;
    for key in obj.keys() {
        if matches!(key.as_str(), "hooks" | "mcpServers" | "mcp_servers") {
            return Err(format!(
                "plugin.json deklariert »{key}« — Plugins dürfen keinen ausführbaren Code \
                 mitbringen (Hooks und MCP-Server laufen ohne Freigabe)"
            ));
        }
        if !MANIFEST_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "plugin.json: unbekannter Schlüssel »{key}« (erlaubt: {})",
                MANIFEST_KEYS.join(", ")
            ));
        }
    }
    match obj.get("name").and_then(|v| v.as_str()) {
        Some(n) if n == name => Ok(()),
        Some(n) => Err(format!("plugin.json nennt »{n}«, erwartet »{name}«")),
        None => Err("plugin.json: »name« fehlt".to_string()),
    }
}

/// Prüft ein Plugin: was auf oberster Ebene liegen darf, was in `commands/`,
/// `agents/` und `skills/`, und das Manifest. Unbekanntes wird ABGELEHNT, nicht
/// übergangen — ein Plugin, das Hooks mitbringt, soll nicht als „installiert"
/// gelten, während die Hälfte fehlt.
fn check_plugin(name: &str, files: &Files) -> Result<(), String> {
    let mut skills: BTreeMap<&str, Files> = BTreeMap::new();
    for (rel, text) in files {
        let parts: Vec<&str> = rel.split('/').collect();
        match (parts[0], parts.len()) {
            ("plugin.json" | "README.md", 1) => {}
            ("commands" | "agents", 2) if parts[1].ends_with(".md") => {
                let stem = parts[1].trim_end_matches(".md");
                if !valid_name(stem) {
                    return Err(format!("»{rel}«: ungültiger Name »{stem}«"));
                }
                if parts[0] == "commands" {
                    check_plugin_command(text).map_err(|e| format!("»{rel}«: {e}"))?;
                }
            }
            ("commands" | "agents", _) => {
                return Err(format!(
                    "»{rel}«: in {}/ liegen nur .md-Dateien, keine Unterordner",
                    parts[0]
                ))
            }
            ("skills", n) if n >= 3 => {
                skills
                    .entry(parts[1])
                    .or_default()
                    .insert(parts[2..].join("/"), text.clone());
            }
            _ => return Err(format!("»{rel}«: unbekannter Bestandteil {ERLAUBT}")),
        }
    }
    let manifest = files
        .get("plugin.json")
        .ok_or_else(|| "plugin.json fehlt".to_string())?;
    check_manifest(name, manifest)?;
    for (skill, skill_files) in &skills {
        if !valid_name(skill) {
            return Err(format!("skills/{skill}: ungültiger Name"));
        }
        check_skill(skill, skill_files).map_err(|e| format!("skills/{skill}: {e}"))?;
    }
    Ok(())
}

/// Was auf oberster Ebene eines Plugins liegen darf — für Fehlermeldungen.
const ERLAUBT: &str = "(erlaubt: plugin.json, README.md, skills/, commands/, agents/)";

/// Was ein Plugin nicht mitbringen darf, mit Begründung — vor der allgemeinen
/// Pfadprüfung, die `.mcp.json` sonst nur als „unzulässigen Pfad" meldete.
fn forbidden_plugin_part(rel: &str) -> Option<String> {
    let top = rel.split('/').next().unwrap_or("");
    let grund = match top {
        "hooks" | "hooks.json" => "Hooks führen Code ohne Freigabe aus",
        ".mcp.json" | "mcp.json" => "MCP-Server werden ohne Freigabe gestartet",
        ".claude-plugin" => {
            "das ist ein Claude-Code-Plugin; dessen Befehle sind Nutzer-Prompts, agentkits \
             Befehle System-Prompts — es würde falsch geladen"
        }
        _ => return None,
    };
    Some(format!(
        "»{rel}«: {grund}. Plugins enthalten nur Text {ERLAUBT}"
    ))
}

/// Prüft einen Eintrag vollständig. Der einzige Weg, auf dem etwas installiert
/// oder gepackt wird.
pub fn validate(kind: Kind, name: &str, files: &Files) -> Result<(), String> {
    let fehler = |e: String| format!("{} »{name}«: {e}", kind.label());
    if !valid_name(name) {
        return Err(fehler("ungültiger Name (erlaubt: a-z, 0-9, -)".to_string()));
    }
    if kind == Kind::Plugins {
        if let Some(e) = files.keys().find_map(|rel| forbidden_plugin_part(rel)) {
            return Err(fehler(e));
        }
    }
    check_files(files).map_err(fehler)?;
    match kind {
        Kind::Skills => check_skill(name, files),
        Kind::Plugins => check_plugin(name, files),
    }
    .map_err(fehler)
}

/// Liest eine Paketdatei.
/// Liest eine Paketdatei der Art `kind` — ein Plugin-Paket ist kein
/// Skill-Paket und umgekehrt.
pub fn parse_pack(text: &str, kind: Kind) -> Result<Items, String> {
    let (found, items) = parse_any_pack(text)?;
    if found != kind {
        return Err(format!(
            "das Paket enthält {}, keine {}",
            found.dir(),
            kind.dir()
        ));
    }
    Ok(items)
}

fn parse_any_pack(text: &str) -> Result<(Kind, Items), String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("kein gültiges Paket (JSON): {e}"))?;
    if value.get("format").and_then(|v| v.as_str()) != Some(FORMAT) {
        return Err(format!(
            "kein agentkit-Paket (»format« ist nicht »{FORMAT}«)"
        ));
    }
    if value.get("version").and_then(|v| v.as_u64()) != Some(FORMAT_VERSION) {
        return Err(format!(
            "Paketversion nicht unterstützt (erwartet {FORMAT_VERSION}) — agentkit aktualisieren"
        ));
    }
    let kind = match value.get("kind").and_then(|v| v.as_str()) {
        Some("skills") => Kind::Skills,
        Some("plugins") => Kind::Plugins,
        other => return Err(format!("unbekannte Paketart {other:?}")),
    };
    let items: Items = serde_json::from_value(value.get("items").cloned().unwrap_or_default())
        .map_err(|e| format!("»items« nicht lesbar: {e}"))?;
    Ok((kind, items))
}

/// Schreibt eine Paketdatei. Jeder Eintrag wird geprüft — ein Paket, das sich
/// nicht installieren ließe, entsteht gar nicht erst.
pub fn render_pack(kind: Kind, items: &Items) -> Result<String, String> {
    for (name, files) in items {
        validate(kind, name, files)?;
    }
    let value = serde_json::json!({
        "format": FORMAT,
        "version": FORMAT_VERSION,
        "kind": kind.dir(),
        "items": items,
    });
    Ok(serde_json::to_string_pretty(&value).expect("JSON aus Strings"))
}

// --------------------------------------------- Adapter: lokales Dateisystem

/// Liest eine lokale Quelle: eine Paketdatei (`.json`), einen einzelnen
/// Eintrag (Ordner mit `SKILL.md` bzw. `plugin.json`) oder einen Ordner voller
/// Einträge. Symlinks werden abgelehnt — sie könnten auf alles zeigen.
pub fn read_local(kind: Kind, path: &Path) -> Result<Items, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{}: Symlinks werden nicht installiert",
            path.display()
        ));
    }
    if meta.is_file() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        return parse_pack(&text, kind).map_err(|e| format!("{}: {e}", path.display()));
    }
    if let Some(name) = item_name(kind, path)? {
        return Ok(Items::from([(name, read_tree(path)?)]));
    }
    let mut items = Items::new();
    for entry in std::fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if let Some(name) = item_name(kind, &entry.path())? {
                items.insert(name, read_tree(&entry.path())?);
            }
        }
    }
    if items.is_empty() {
        return Err(format!(
            "{}: kein {} gefunden (erwartet: Ordner mit {})",
            path.display(),
            kind.label(),
            kind.marker()
        ));
    }
    Ok(items)
}

/// Ist `dir` selbst ein Eintrag, und wie heißt er? Ein Skill heißt wie sein
/// Ordner, ein Plugin wie in seinem Manifest — die Quelle eines Plugins darf
/// anders heißen (`examples/dokumente/plugin`).
fn item_name(kind: Kind, dir: &Path) -> Result<Option<String>, String> {
    let marker = dir.join(kind.marker());
    if !marker.is_file() {
        return Ok(None);
    }
    match kind {
        // Kanonisch, damit auch `.` und `..` einen Ordnernamen haben.
        Kind::Skills => Ok(dir
            .canonicalize()
            .ok()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))),
        Kind::Plugins => {
            let manifest = marker;
            let text = std::fs::read_to_string(&manifest)
                .map_err(|e| format!("{}: {e}", manifest.display()))?;
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("{}: kein JSON: {e}", manifest.display()))?;
            value
                .get("name")
                .and_then(|v| v.as_str())
                .map(|n| Some(n.to_string()))
                .ok_or_else(|| format!("{}: »name« fehlt", manifest.display()))
        }
    }
}

/// Liest alle Dateien unter `dir` als Text. Ein Symlink oder eine Datei, die
/// kein UTF-8 ist, ist ein Fehler — nicht still übergangen, sonst fehlte nach
/// der Installation etwas, ohne dass es jemand merkt.
fn read_tree(dir: &Path) -> Result<Files, String> {
    let mut files = Files::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((current, prefix)) = stack.pop() {
        let entries =
            std::fs::read_dir(&current).map_err(|e| format!("{}: {e}", current.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_symlink() {
                return Err(format!("»{rel}«: Symlinks werden nicht installiert"));
            }
            if kind.is_dir() {
                stack.push((entry.path(), rel));
                continue;
            }
            if files.len() >= MAX_FILES {
                return Err(format!("{}: mehr als {MAX_FILES} Dateien", dir.display()));
            }
            let bytes = std::fs::read(entry.path()).map_err(|e| format!("»{rel}«: {e}"))?;
            let text =
                String::from_utf8(bytes).map_err(|_| format!("»{rel}« ist keine Textdatei"))?;
            files.insert(rel, text);
        }
    }
    Ok(files)
}

/// Installiert einen geprüften Eintrag nach `<root>/<kind>/<name>/`. Ein
/// vorhandener gleichen Namens wird ersetzt (ein ausgeschaltetes Plugin
/// ebenso — die Installation schaltet es ein).
///
/// Geschrieben wird erst in eine Zwischenablage unter `root`; dann wird der
/// alte Stand beiseite gelegt, der neue eingesetzt und erst danach der alte
/// gelöscht. Scheitert das Einsetzen, kommt der alte Stand zurück. Dateien
/// entstehen mit den Standardrechten, also nie ausführbar.
pub fn install(root: &Path, kind: Kind, name: &str, files: &Files) -> Result<PathBuf, String> {
    validate(kind, name, files)?;
    let io = |e: std::io::Error| e.to_string();
    let staging_root = root.join(STAGING_DIR);
    let prefix = format!("{}-{name}-", kind.dir());
    remove_stale(&staging_root, &prefix, STALE_AFTER).map_err(io)?;
    let staging = staging_root.join(format!("{prefix}{}", std::process::id()));
    let written = files.iter().try_for_each(|(rel, text)| {
        let path = rel.split('/').fold(staging.clone(), |p, part| p.join(part));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, text)
    });
    if let Err(e) = written {
        remove_entry(&staging).ok();
        return Err(e.to_string());
    }
    let base = root.join(kind.dir());
    std::fs::create_dir_all(&base).map_err(io)?;
    let target = base.join(name);
    let old = staging_root.join(format!("{prefix}{}-alt", std::process::id()));
    let had_old = std::fs::symlink_metadata(&target).is_ok();
    if had_old {
        if let Err(e) = std::fs::rename(&target, &old) {
            remove_entry(&staging).ok();
            return Err(e.to_string());
        }
    }
    if let Err(e) = std::fs::rename(&staging, &target) {
        remove_entry(&staging).ok();
        if had_old {
            if let Err(back) = std::fs::rename(&old, &target) {
                return Err(format!(
                    "{e}; der alte Stand ließ sich nicht zurücksetzen ({back}) und liegt in {}",
                    old.display()
                ));
            }
        }
        return Err(e.to_string());
    }
    remove_entry(&old).map_err(io)?;
    if kind == Kind::Plugins {
        remove_entry(&root.join(DISABLED_DIR).join(name)).map_err(io)?;
    }
    std::fs::remove_dir(&staging_root).ok();
    Ok(target)
}

/// Räumt Reste abgebrochener Installationen weg: Einträge mit `prefix`, die
/// seit mindestens `older_than` nicht mehr angefasst wurden.
///
/// Das Alter ist die Grenze, nicht das Präfix allein: eine frische
/// Zwischenablage kann einer gleichzeitig laufenden Installation desselben
/// Eintrags gehören. Wer sie löscht, lässt jene ein halbes Paket einsetzen
/// oder nimmt ihr den alten Stand, den sie bei einem Fehler zurücksetzt.
fn remove_stale(
    staging_root: &Path,
    prefix: &str,
    older_than: std::time::Duration,
) -> std::io::Result<()> {
    for entry in dir_entries(staging_root) {
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        // Lässt sich das Alter nicht bestimmen, bleibt der Eintrag liegen.
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a >= older_than) {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}

/// Entfernt einen installierten Eintrag, falls vorhanden. Ein Symlink wird
/// als Link entfernt, sein Ziel bleibt unberührt.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    }
}

/// Entfernt einen Skill bzw. ein Plugin (auch ein ausgeschaltetes).
pub fn remove(root: &Path, kind: Kind, name: &str) -> Result<String, String> {
    if !valid_name(name) {
        return Err(format!("ungültiger Name »{name}«"));
    }
    let mut paths = vec![root.join(kind.dir()).join(name)];
    if kind == Kind::Plugins {
        paths.push(root.join(DISABLED_DIR).join(name));
    }
    let present: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
    if present.is_empty() {
        return Err(format!("{} »{name}« ist nicht installiert", kind.label()));
    }
    for p in present {
        remove_entry(p).map_err(|e| e.to_string())?;
    }
    Ok(format!("{} »{name}« entfernt.", kind.label()))
}

/// Schaltet ein Plugin ein oder aus, indem es zwischen `plugins/` und
/// `plugins-disabled/` verschoben wird.
pub fn set_enabled(root: &Path, name: &str, on: bool) -> Result<String, String> {
    if !valid_name(name) {
        return Err(format!("ungültiger Name »{name}«"));
    }
    let (from, to) = if on {
        (DISABLED_DIR, Kind::Plugins.dir())
    } else {
        (Kind::Plugins.dir(), DISABLED_DIR)
    };
    let state = if on { "eingeschaltet" } else { "ausgeschaltet" };
    let src = root.join(from).join(name);
    let dst = root.join(to).join(name);
    if !src.is_dir() {
        return if dst.is_dir() {
            Ok(format!("Plugin »{name}« ist bereits {state}."))
        } else {
            Err(format!("Plugin »{name}« ist nicht installiert"))
        };
    }
    std::fs::create_dir_all(root.join(to)).map_err(|e| e.to_string())?;
    std::fs::rename(&src, &dst).map_err(|e| e.to_string())?;
    Ok(format!("Plugin »{name}« {state}."))
}

/// Die Einträge eines Verzeichnisses; ein fehlendes ist leer.
fn dir_entries(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(dir).into_iter().flatten().flatten()
}

/// Die Namen der Ordner in `dir` mit gültigem Namen, sortiert.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = dir_entries(dir)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid_name(n))
        .collect();
    names.sort();
    names
}

/// Stämme der `.md`-Dateien in `dir`, sortiert.
fn entries_md(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = dir_entries(dir)
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.strip_suffix(".md").map(str::to_string)
        })
        .collect();
    names.sort();
    names
}

/// Die eingeschalteten Plugins: Ordner unter `plugins/` mit `plugin.json`.
fn enabled_plugins(root: &Path) -> Vec<PathBuf> {
    let base = root.join(Kind::Plugins.dir());
    entries(&base)
        .into_iter()
        .map(|n| base.join(n))
        .filter(|p| p.join(Kind::Plugins.marker()).is_file())
        .collect()
}

/// Die Skill-Verzeichnisse, die ohne `--skills` mitgeladen werden:
/// `<root>/skills`, dann `skills/` jedes eingeschalteten Plugins.
///
/// Nur Verzeichnisse, die wirklich einen Skill enthalten: schon ein leeres
/// `skills/` (nach dem letzten `remove`) hängte jedem Lauf den Skills-Absatz
/// an den System-Prompt.
pub fn skill_dirs(root: &Path) -> Vec<PathBuf> {
    std::iter::once(root.join(Kind::Skills.dir()))
        .chain(enabled_plugins(root).into_iter().map(|p| p.join("skills")))
        .filter(|d| has_skill(d))
        .collect()
}

fn has_skill(dir: &Path) -> bool {
    dir_entries(dir).any(|e| e.path().join(Kind::Skills.marker()).is_file())
}

/// Die Rollen-Verzeichnisse eingeschalteter Plugins (`agents/`), sofern sie
/// eine Rolle enthalten.
pub fn role_dirs(root: &Path) -> Vec<PathBuf> {
    enabled_plugins(root)
        .into_iter()
        .map(|p| p.join("agents"))
        .filter(|d| !entries_md(d).is_empty())
        .collect()
}

/// Die `--skills`- und `--agents`-Werte samt allem Installierten — die eine
/// Stelle, die beide Binaries fragen.
///
/// - Skills: ausdrückliche Verzeichnisse VORN, denn bei gleichem Namen
///   gewinnt in `agentkit::Skills` das zuerst genannte.
/// - Rollen: ausdrückliche HINTEN, denn beim Mischen überschreibt das später
///   geladene (`agentkit::merge_roles`). Unter `--agents-only` („genau diese
///   Rollen") nur die ausdrücklichen.
/// - `only_plugin`: der Lauf ist der Befehl dieses Plugins. Dann zählen von
///   den installierten Skills nur seine eigenen; lose installierte und die
///   anderer Plugins bleiben weg. Rollen sind davon nicht berührt.
pub fn installed_dirs(
    skills: Option<&str>,
    agents: Option<&str>,
    agents_only: bool,
    root: Option<&Path>,
    only_plugin: Option<&Path>,
) -> (Option<String>, Option<String>) {
    let explicit = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let paths = |dirs: Vec<PathBuf>| -> Vec<String> {
        dirs.iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    };
    let installed_skills = match only_plugin {
        Some(plugin) => Some(plugin.join("skills"))
            .filter(|d| has_skill(d))
            .into_iter()
            .collect(),
        None => root.map(skill_dirs).unwrap_or_default(),
    };
    let skill_parts = explicit(skills).into_iter().chain(paths(installed_skills));
    let installed_roles = if agents_only {
        Vec::new()
    } else {
        paths(root.map(role_dirs).unwrap_or_default())
    };
    let agent_parts = installed_roles.into_iter().chain(explicit(agents));
    (join_dirs(skill_parts), join_dirs(agent_parts))
}

fn join_dirs(parts: impl Iterator<Item = String>) -> Option<String> {
    let parts: Vec<String> = parts.collect();
    (!parts.is_empty()).then(|| parts.join(";"))
}

/// Ein Befehl aus einem eingeschalteten Plugin: Pfad und geprüfter Text.
/// `None`, wenn kein Plugin ihn hat; bei mehreren gewinnt das alphabetisch
/// erste. `Err`, wenn die Datei Einstellungen setzt, die ein Plugin nicht darf.
pub fn plugin_command(root: &Path, name: &str) -> Option<Result<(PathBuf, String), String>> {
    if !valid_name(name) {
        return None;
    }
    let path = enabled_plugins(root)
        .into_iter()
        .map(|p| p.join("commands").join(format!("{name}.md")))
        .find(|p| p.is_file())?;
    Some(
        std::fs::read_to_string(&path)
            .map_err(|e| format!("{}: {e}", path.display()))
            .and_then(|text| {
                check_plugin_command(&text)
                    .map(|_| (path.clone(), text))
                    .map_err(|e| format!("{}: {e}", path.display()))
            }),
    )
}

/// Die Namen aller Befehle eingeschalteter Plugins.
pub fn plugin_commands(root: &Path) -> Vec<String> {
    enabled_plugins(root)
        .iter()
        .flat_map(|p| entries_md(&p.join("commands")))
        .collect()
}

/// Eine Zeile je installiertem Eintrag.
pub fn list(root: &Path, kind: Kind) -> String {
    let lines: Vec<String> = match kind {
        Kind::Skills => {
            let dir = root.join(kind.dir());
            agentkit::Skills::new(&dir.to_string_lossy())
                .index()
                .into_iter()
                .map(|s| {
                    format!(
                        "{}  {}",
                        agentkit::printable_line(&s.name),
                        first_sentence(&s.description)
                    )
                    .trim_end()
                    .to_string()
                })
                .collect()
        }
        Kind::Plugins => [(kind.dir(), "an"), (DISABLED_DIR, "aus")]
            .into_iter()
            .flat_map(|(sub, state)| {
                let base = root.join(sub);
                entries(&base)
                    .into_iter()
                    .map(move |name| plugin_line(&base.join(&name), &name, state))
            })
            .collect(),
    };
    if lines.is_empty() {
        format!(
            "Keine {} installiert ({}).",
            kind.dir(),
            root.join(kind.dir()).display()
        )
    } else {
        lines.join("\n")
    }
}

/// Die Zeile eines Plugins für `list`: Name, Version, Zustand, Beschreibung,
/// darunter seine Bestandteile.
fn plugin_line(dir: &Path, name: &str, state: &str) -> String {
    let manifest: serde_json::Value = std::fs::read_to_string(dir.join(Kind::Plugins.marker()))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let field = |k: &str| manifest.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let inhalt: Vec<String> = [
        ("Befehle", entries_md(&dir.join("commands"))),
        ("Skills", entries(&dir.join("skills"))),
        ("Rollen", entries_md(&dir.join("agents"))),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| format!("{k}: {}", agentkit::printable_line(&v.join(", "))))
    .collect();
    format!(
        "{} {} [{state}]  {}\n    {}",
        agentkit::printable_line(name),
        agentkit::printable_line(field("version")),
        first_sentence(field("description")),
        inhalt.join(" · ")
    )
}

/// The first sentence of a description as one line of `list`: a line break in
/// it must not look like another entry.
fn first_sentence(text: &str) -> String {
    let text = &agentkit::printable_line(text);
    let s = text.split(". ").next().unwrap_or(text).trim();
    if s.chars().count() > 100 {
        format!("{}…", s.chars().take(100).collect::<String>())
    } else {
        s.to_string()
    }
}

// ------------------------------------------------------------- Kommandozeile

/// The stable package URL. The release adapter resolves it to a pinned tag.
pub fn release_url(kind: Kind) -> String {
    format!(
        "https://github.com/{REPO}/releases/latest/download/{}",
        kind.asset()
    )
}

/// The tag of the latest stable release, from the redirect of its web page. The
/// redirect itself is never followed; it must name a release of [`REPO`].
/// Any other answer of the page is an error. The GitHub API, which limits
/// anonymous requests per IP address, is asked only without an answer.
fn latest_tag(net: &dyn Netz) -> Result<String, String> {
    let latest = format!("https://github.com/{REPO}/releases/latest");
    let tag = match net.redirect(&latest) {
        Ok(target) => target
            .as_deref()
            .and_then(|url| url.strip_prefix(&format!("https://github.com/{REPO}/releases/tag/")))
            .ok_or_else(|| format!("{latest} does not lead to a release of {REPO}."))?
            .to_string(),
        Err(page) => latest_release_tag(net).map_err(|api| format!("{page}; {api}"))?,
    };
    normalisiere_tag(&tag).map_err(|_| "GitHub returned an invalid release tag.".into())
}

fn download_pack(kind: Kind, net: &dyn Netz) -> Result<Vec<u8>, String> {
    // A new release may become latest between the two downloads.
    let tag = latest_tag(net)?;
    let url = download_url(REPO, &tag, kind.asset());
    let bytes = net.bytes(&url)?;
    // Hash the original bytes before decoding or selecting any package entries.
    verify_checksum(net, &tag, kind.asset(), &bytes)
        .map_err(|e| format!("{e} Installation aborted."))?;
    Ok(bytes)
}

/// Only serve verified package bytes. Resolve the release lazily so local
/// installs and commands such as `list` never contact GitHub.
struct VerifiedRelease<'a> {
    kind: Kind,
    net: &'a dyn Netz,
}

impl Netz for VerifiedRelease<'_> {
    fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        if url != release_url(self.kind) {
            return Err(format!("Unexpected package URL: {url}"));
        }
        download_pack(self.kind, self.net)
    }

    fn text(&self, url: &str) -> Result<String, String> {
        String::from_utf8(self.bytes(url)?).map_err(|_| format!("{url}: invalid UTF-8"))
    }
}

/// Help for `agentkit skills` and `agentkit plugins`.
pub fn help(kind: Kind) -> String {
    let verb = kind.dir();
    let extra = if kind == Kind::Plugins {
        "\n  enable NAME            enable a plugin\n  disable NAME           disable a plugin without removing it"
    } else {
        ""
    };
    format!(
        "agentkit {verb} — manage installed {verb}\n\n\
         Usage: agentkit {verb} <subcommand>\n\n  \
         list                   list installed {verb}\n  \
         install NAME…          install from the latest stable release ({asset})\n  \
         install --all          install all {verb} from the release package\n  \
         install PATH           install from a local directory or package file (.json)\n  \
         remove NAME            uninstall by name{extra}\n  \
         pack DIR…              write a package from directories to stdout\n\n\
         Installs to <config_dir>/{verb}/<name>/. An existing path takes precedence.\n\
         Downloads come from one release, the latest stable one, and require a\n\
         matching SHA-256 in that release's {CHECKSUM_FILE}.\n\
         Local installs work offline and skip the release checksum check.\n",
        asset = kind.asset(),
    )
}

/// Run a skills or plugins command and return its stdout. Remote installs
/// require a checksum from the same release, even with a custom HTTP adapter.
/// With no adapter only local sources are available.
pub fn dispatch_with_network(
    kind: Kind,
    argv: &[String],
    root: Option<&Path>,
    net: Option<&dyn Netz>,
) -> Result<String, String> {
    let release = net.map(|net| VerifiedRelease { kind, net });
    dispatch(kind, argv, root, release.as_ref().map(|r| r as &dyn Netz))
}

fn dispatch(
    kind: Kind,
    argv: &[String],
    root: Option<&Path>,
    net: Option<&dyn Netz>,
) -> Result<String, String> {
    let sub = argv.first().map(String::as_str).unwrap_or("help");
    let rest = &argv[argv.len().min(1)..];
    if sub == "pack" {
        if rest.is_empty() {
            return Err(format!(
                "agentkit {} pack DIR… — mindestens ein Ordner",
                kind.dir()
            ));
        }
        let mut items = Items::new();
        for dir in rest {
            for (name, files) in read_local(kind, Path::new(dir))? {
                if items.insert(name.clone(), files).is_some() {
                    return Err(format!("{} »{name}« kommt doppelt vor", kind.label()));
                }
            }
        }
        return render_pack(kind, &items);
    }
    if matches!(sub, "help" | "-h" | "--help") {
        return Ok(help(kind));
    }
    let root =
        root.ok_or("kein Config-Verzeichnis (weder AGENTKIT_HOME noch HOME/USERPROFILE gesetzt)")?;
    let name_arg = || -> Result<&str, String> {
        match rest {
            [name] => Ok(name.as_str()),
            _ => Err(format!("agentkit {} {sub} NAME", kind.dir())),
        }
    };
    match sub {
        "list" => Ok(list(root, kind)),
        "remove" => remove(root, kind, name_arg()?),
        "enable" | "disable" if kind == Kind::Plugins => {
            set_enabled(root, name_arg()?, sub == "enable")
        }
        "install" => install_cmd(kind, rest, root, net),
        other => Err(format!(
            "unbekanntes Unterkommando »{other}« — agentkit {} help",
            kind.dir()
        )),
    }
}

/// `install`: lokale Quelle, wenn es den Pfad gibt, sonst Namen aus dem Release.
fn install_cmd(
    kind: Kind,
    rest: &[String],
    root: &Path,
    net: Option<&dyn Netz>,
) -> Result<String, String> {
    let all = rest.iter().any(|a| a == "--all");
    let args: Vec<&String> = rest.iter().filter(|a| *a != "--all").collect();
    let (items, wanted): (Items, Vec<String>) = match args.as_slice() {
        [path] if Path::new(path.as_str()).exists() && !all => {
            let items = read_local(kind, Path::new(path.as_str()))?;
            let names = items.keys().cloned().collect();
            (items, names)
        }
        [] if !all => return Err(format!("agentkit {} install NAME|PFAD|--all", kind.dir())),
        names => {
            if let Some(bad) = names.iter().find(|n| !valid_name(n)) {
                return Err(format!(
                    "»{bad}« ist weder ein vorhandener Pfad noch ein gültiger Name"
                ));
            }
            let net = net.ok_or(
                "dieses Binary kann nichts herunterladen (gebaut ohne Feature »upgrade«) — \
                 installiere aus einem lokalen Pfad",
            )?;
            let url = release_url(kind);
            let bytes = net.bytes(&url)?;
            let text = String::from_utf8(bytes).map_err(|_| format!("{url}: invalid UTF-8"))?;
            let items = parse_pack(&text, kind).map_err(|e| format!("{url}: {e}"))?;
            let wanted: Vec<String> = if all {
                items.keys().cloned().collect()
            } else {
                names.iter().map(|n| n.to_string()).collect()
            };
            if let Some(missing) = wanted.iter().find(|n| !items.contains_key(*n)) {
                return Err(format!(
                    "{} »{missing}« gibt es im Release nicht (vorhanden: {})",
                    kind.label(),
                    items.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
            (items, wanted)
        }
    };
    // Erst alles prüfen, dann schreiben: ein ungültiger Eintrag soll nicht
    // die Hälfte eines Pakets installiert zurücklassen.
    for name in &wanted {
        validate(kind, name, &items[name])?;
    }
    let mut out = Vec::new();
    for name in &wanted {
        let target = install(root, kind, name, &items[name])?;
        out.push(format!(
            "{} »{name}« installiert: {}",
            kind.label(),
            target.display()
        ));
        if kind == Kind::Plugins {
            out.extend(flat_duplicates_note(root, name, &items[name]));
        }
    }
    Ok(out.join("\n"))
}

/// Disabling a plugin leaves its flat copies active in ordinary runs.
/// Only a hint: removing what the user installed is their call.
fn flat_duplicates_note(root: &Path, plugin: &str, files: &Files) -> Option<String> {
    let flat = root.join(Kind::Skills.dir());
    let dups: Vec<&str> = files
        .keys()
        .filter_map(|rel| rel.strip_prefix("skills/")?.strip_suffix("/SKILL.md"))
        .filter(|skill| valid_name(skill) && flat.join(skill).join("SKILL.md").is_file())
        .collect();
    (!dups.is_empty()).then(|| {
        format!(
            "Note: {} also installed flat (<config_dir>/skills). Flat copies stay active by \
             default even when plugin `{plugin}` is disabled. Remove a flat copy \
             with: agentkit skills remove NAME",
            dups.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> Files {
        pairs
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentkit_pakete_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const SKILL: &str =
        "---\nname: review\ndescription: Prüft einen Diff. Gründlich.\n---\n\nAnleitung.\n";

    fn plugin() -> Files {
        files(&[
            (
                "plugin.json",
                r#"{"name": "doku", "version": "1.0.0", "description": "Dokumente."}"#,
            ),
            (
                "commands/doku.md",
                "---\nstrategy: react\ngraph: false\n---\n\nDu bist …\n",
            ),
            (
                "agents/leser.md",
                "---\nname: leser\ntools: Read\n---\n\nLies.\n",
            ),
            (
                "skills/auswerten/SKILL.md",
                "---\nname: auswerten\n---\n\nSchritte.\n",
            ),
        ])
    }

    #[test]
    fn namen_sind_schlicht() {
        assert!(valid_name("dokument-auswerten"));
        for bad in ["", "-x", "A", "a/b", "a..b", "a.b", "../x", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn pfade_koennen_nicht_ausbrechen() {
        for bad in [
            "../x",
            "a/../b",
            "/etc/passwd",
            "C:/x",
            "a\\b",
            ".mcp.json",
            "a/.git/config",
            "a/",
            "",
            "con.md",
            "skills/LPT1",
            "a./b",
            "a b",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        assert!(check_path("skills/x/scripts/run_1.py").is_ok());
    }

    #[test]
    fn ein_skill_braucht_skill_md_und_passenden_namen() {
        assert!(validate(Kind::Skills, "review", &files(&[("SKILL.md", SKILL)])).is_ok());
        let e = validate(Kind::Skills, "review", &files(&[("README.md", "x")])).unwrap_err();
        assert!(e.contains("SKILL.md fehlt"), "{e}");
        let e = validate(Kind::Skills, "anders", &files(&[("SKILL.md", SKILL)])).unwrap_err();
        assert!(e.contains("weicht"), "{e}");
        let e = validate(
            Kind::Skills,
            "review",
            &files(&[("SKILL.md", SKILL), ("bild.png", "a\0b")]),
        )
        .unwrap_err();
        assert!(e.contains("keine Textdatei"), "{e}");
        let e = validate(
            Kind::Skills,
            "review",
            &files(&[("SKILL.md", SKILL), ("skill.md", "x")]),
        )
        .unwrap_err();
        assert!(e.contains("doppelt"), "{e}");
    }

    #[test]
    fn ein_plugin_mit_hooks_mcp_oder_unbekanntem_wird_abgelehnt() {
        assert!(validate(Kind::Plugins, "doku", &plugin()).is_ok());
        for (extra, erwartet) in [
            ("hooks/pre.sh", "Hooks"),
            ("hooks.json", "Hooks"),
            (".mcp.json", "MCP"),
            (".claude-plugin/plugin.json", "Claude-Code-Plugin"),
            ("bin/tool", "unbekannter Bestandteil"),
            ("commands/x.sh", "nur .md"),
            ("commands/sub/x.md", "nur .md"),
            ("skills/leer/README.md", "SKILL.md fehlt"),
        ] {
            let mut f = plugin();
            f.insert(extra.to_string(), "x".to_string());
            let e = validate(Kind::Plugins, "doku", &f).unwrap_err();
            assert!(e.contains(erwartet), "{extra}: {e}");
        }
    }

    #[test]
    fn das_manifest_darf_keinen_code_deklarieren() {
        for (manifest, erwartet) in [
            (r#"{"name": "doku", "hooks": {}}"#, "ausführbaren Code"),
            (r#"{"name": "doku", "mcpServers": {}}"#, "ausführbaren Code"),
            (
                r#"{"name": "doku", "commands": "./x"}"#,
                "unbekannter Schlüssel",
            ),
            (r#"{"name": "andere"}"#, "erwartet »doku«"),
        ] {
            let mut f = plugin();
            f.insert("plugin.json".to_string(), manifest.to_string());
            let e = validate(Kind::Plugins, "doku", &f).unwrap_err();
            assert!(e.contains(erwartet), "{manifest}: {e}");
        }
    }

    #[test]
    fn ein_plugin_befehl_darf_keine_freigaben_aufheben() {
        assert!(check_plugin_command("---\nmax_steps: 50\ngraph: false\n---\nText").is_ok());
        for key in [
            "yes: true",
            "hooks: h.json",
            "mcp_config: m.json",
            "mcp: a",
            "allow_read: /",
            "workspace: /",
            "no_project_instructions: true",
            "system_file: /etc/passwd",
            "skills: /x",
            "graph: /tmp/g",
            "tools: read_file",
        ] {
            let text = format!("---\n{key}\n---\nText");
            assert!(check_plugin_command(&text).is_err(), "{key}");
        }
    }

    #[test]
    fn a_plugin_command_with_a_wrong_value_is_refused() {
        for line in ["dry_run: yes", "max_steps: many", "verify: 1"] {
            let error = check_plugin_command(&format!("---\n{line}\n---\nText")).unwrap_err();
            assert!(error.contains(line.split(':').next().unwrap()), "{error}");
        }
    }

    #[test]
    fn paket_rundreise_und_installation() {
        let items = Items::from([("review".to_string(), files(&[("SKILL.md", SKILL)]))]);
        let text = render_pack(Kind::Skills, &items).unwrap();
        let back = parse_pack(&text, Kind::Skills).unwrap();
        assert_eq!(back, items);
        let e = parse_pack(&text, Kind::Plugins).unwrap_err();
        assert!(e.contains("enthält skills"), "{e}");

        let root = tmp("rundreise");
        let target = install(&root, Kind::Skills, "review", &back["review"]).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            SKILL
        );
        assert!(
            !root.join(STAGING_DIR).exists(),
            "Zwischenablage bleibt nicht liegen"
        );
        assert!(list(&root, Kind::Skills).starts_with("review  Prüft einen Diff"));
        assert_eq!(skill_dirs(&root), vec![root.join("skills")]);

        // Neu installieren ersetzt — keine alten Dateien bleiben liegen. Eine
        // frische fremde Zwischenablage (andere PID) kann einer gleichzeitig
        // laufenden Installation gehören und bleibt samt Inhalt unberührt.
        std::fs::write(target.join("alt.md"), "alt").unwrap();
        let staging_root = root.join(STAGING_DIR);
        let fremd = staging_root.join("skills-review-1");
        std::fs::create_dir_all(&fremd).unwrap();
        std::fs::write(fremd.join("SKILL.md"), SKILL).unwrap();
        install(&root, Kind::Skills, "review", &back["review"]).unwrap();
        assert!(!target.join("alt.md").exists());
        assert!(fremd.join("SKILL.md").is_file(), "laufende Installation");

        // Erst als alter Rest wird sie weggeräumt — und nur das eigene Präfix.
        let anderer = staging_root.join("skills-anderer-1");
        std::fs::create_dir_all(&anderer).unwrap();
        remove_stale(&staging_root, "skills-review-", std::time::Duration::ZERO).unwrap();
        assert!(!fremd.exists(), "Rest weggeräumt");
        assert!(anderer.is_dir(), "fremder Eintrag bleibt");

        remove(&root, Kind::Skills, "review").unwrap();
        assert!(!target.exists());
        assert!(remove(&root, Kind::Skills, "review").is_err());
        // Ein leeres skills/ zählt nicht als Skill-Verzeichnis — sonst bekäme
        // jeder Lauf den Skills-Absatz im System-Prompt.
        assert!(root.join("skills").is_dir());
        assert!(skill_dirs(&root).is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ein_ungueltiger_eintrag_schreibt_nichts() {
        let root = tmp("ungueltig");
        let bad = files(&[("SKILL.md", SKILL), ("../../draussen.md", "x")]);
        assert!(install(&root, Kind::Skills, "review", &bad).is_err());
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "nichts geschrieben"
        );
        assert!(!root.parent().unwrap().join("draussen.md").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn plugins_liefern_skills_rollen_und_befehle_nur_eingeschaltet() {
        let root = tmp("plugin");
        install(&root, Kind::Plugins, "doku", &plugin()).unwrap();
        let p = root.join("plugins/doku");
        assert_eq!(skill_dirs(&root), vec![p.join("skills")]);
        assert_eq!(role_dirs(&root), vec![p.join("agents")]);
        assert_eq!(plugin_commands(&root), ["doku"]);
        assert!(plugin_command(&root, "doku").unwrap().is_ok());
        assert!(plugin_command(&root, "fehlt").is_none());

        // Eine von Hand verschärfte Befehlsdatei wird beim Laden abgelehnt.
        std::fs::write(p.join("commands/doku.md"), "---\nyes: true\n---\nx").unwrap();
        assert!(plugin_command(&root, "doku").unwrap().is_err());

        set_enabled(&root, "doku", false).unwrap();
        assert!(skill_dirs(&root).is_empty() && role_dirs(&root).is_empty());
        assert!(plugin_command(&root, "doku").is_none());
        assert!(list(&root, Kind::Plugins).contains("doku 1.0.0 [aus]"));
        set_enabled(&root, "doku", true).unwrap();
        assert_eq!(role_dirs(&root).len(), 1);

        // Installieren schaltet ein ausgeschaltetes Plugin wieder ein.
        set_enabled(&root, "doku", false).unwrap();
        install(&root, Kind::Plugins, "doku", &plugin()).unwrap();
        assert!(!root.join(DISABLED_DIR).join("doku").exists());
        remove(&root, Kind::Plugins, "doku").unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    /// Der Befehl eines Plugins sieht von allem Installierten nur die Skills
    /// seines Plugins — weder lose installierte noch die anderer Plugins.
    /// Ausdrückliche `--skills` und die Rollen bleiben, wie sie sind.
    #[test]
    fn ein_plugin_befehl_sieht_nur_die_skills_seines_plugins() {
        let root = tmp("nur-eigene");
        install(
            &root,
            Kind::Skills,
            "review",
            &files(&[("SKILL.md", SKILL)]),
        )
        .unwrap();
        let doku = install(&root, Kind::Plugins, "doku", &plugin()).unwrap();
        let mut anderes = plugin();
        anderes.insert(
            "plugin.json".into(),
            r#"{"name": "anderes", "version": "1.0.0", "description": "Anderes."}"#.into(),
        );
        install(&root, Kind::Plugins, "anderes", &anderes).unwrap();
        let eigene = doku.join("skills").to_string_lossy().into_owned();

        let (alle, rollen_ohne) = installed_dirs(None, None, false, Some(&root), None);
        assert_eq!(alle.unwrap().split(';').count(), 3, "lose + zwei Plugins");

        let (skills, rollen) = installed_dirs(None, None, false, Some(&root), Some(&doku));
        assert_eq!(skills.as_deref(), Some(eigene.as_str()));
        assert_eq!(rollen, rollen_ohne, "Rollen bleiben unberührt");

        let (skills, _) = installed_dirs(Some("/eigen"), None, false, Some(&root), Some(&doku));
        assert_eq!(skills, Some(format!("/eigen;{eigene}")));

        // Ein Plugin ohne Skills bringt keinen Skills-Absatz in den Prompt.
        std::fs::remove_dir_all(doku.join("skills")).unwrap();
        let (skills, _) = installed_dirs(None, None, false, Some(&root), Some(&doku));
        assert_eq!(skills, None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ausdrueckliche_verzeichnisse_gewinnen() {
        let root = tmp("reihenfolge");
        install(&root, Kind::Plugins, "doku", &plugin()).unwrap();
        let (skills, agents) =
            installed_dirs(Some("/eigen"), Some("/eigen"), false, Some(&root), None);
        let (skills, agents) = (skills.unwrap(), agents.unwrap());
        assert!(skills.starts_with("/eigen;"), "{skills}");
        assert!(agents.ends_with(";/eigen"), "{agents}");
        // `--agents-only`: genau die ausdrücklichen Rollen.
        let (_, agents) = installed_dirs(None, Some("/eigen"), true, Some(&root), None);
        assert_eq!(agents.as_deref(), Some("/eigen"));
        assert_eq!(installed_dirs(None, None, false, None, None), (None, None));
        let leer = tmp("leer");
        assert_eq!(
            installed_dirs(None, Some(" "), false, Some(&leer), None),
            (None, None)
        );
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&leer).ok();
    }

    #[test]
    fn lokale_quelle_lehnt_symlinks_und_binaerdateien_ab() {
        let src = tmp("lokal");
        let skill = src.join("review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), SKILL).unwrap();
        let items = read_local(Kind::Skills, &src).unwrap();
        assert_eq!(items.keys().collect::<Vec<_>>(), ["review"]);
        assert_eq!(read_local(Kind::Skills, &skill).unwrap(), items);
        // `.` hat keinen Dateinamen — gemeint ist trotzdem der Ordner.
        assert_eq!(read_local(Kind::Skills, &skill.join(".")).unwrap(), items);

        std::fs::write(skill.join("bild.png"), [0xff, 0xfe, 0x00]).unwrap();
        let e = read_local(Kind::Skills, &skill).unwrap_err();
        assert!(e.contains("keine Textdatei"), "{e}");
        std::fs::remove_file(skill.join("bild.png")).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", skill.join("geheim")).unwrap();
            let e = read_local(Kind::Skills, &skill).unwrap_err();
            assert!(e.contains("Symlinks"), "{e}");
        }
        std::fs::remove_dir_all(&src).ok();
    }

    /// Was das Release ausliefert, muss sich packen lassen — sonst fiele ein
    /// ungültiger Skill erst im Release-Workflow auf.
    #[test]
    fn die_mitgelieferten_pakete_sind_gueltig() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for (kind, dir) in [
            (Kind::Skills, "agentkit_app/skills"),
            (
                Kind::Plugins,
                "agent_framework_rs/examples/dokumente/plugin",
            ),
        ] {
            let items = read_local(kind, &repo.join(dir)).unwrap();
            render_pack(kind, &items).unwrap_or_else(|e| panic!("{dir}: {e}"));
        }
    }

    /// Download nur über die `Netz`-Naht, nur von der festen Release-URL.
    #[test]
    fn install_aus_dem_release_ueber_die_netz_naht() {
        struct FakeNetz(String, std::cell::RefCell<Vec<String>>);
        impl Netz for FakeNetz {
            fn text(&self, _: &str) -> Result<String, String> {
                unreachable!()
            }
            fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
                self.1.borrow_mut().push(url.to_string());
                Ok(self.0.clone().into_bytes())
            }
        }
        let items = Items::from([("review".to_string(), files(&[("SKILL.md", SKILL)]))]);
        let net = FakeNetz(
            render_pack(Kind::Skills, &items).unwrap(),
            Default::default(),
        );
        let root = tmp("release");
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let out = dispatch(
            Kind::Skills,
            &argv(&["install", "review"]),
            Some(&root),
            Some(&net),
        )
        .unwrap();
        assert!(out.contains("»review« installiert"), "{out}");
        assert_eq!(
            net.1.borrow().as_slice(),
            ["https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit-skills.json"]
        );
        let e = dispatch(
            Kind::Skills,
            &argv(&["install", "fehlt"]),
            Some(&root),
            Some(&net),
        )
        .unwrap_err();
        assert!(e.contains("gibt es im Release nicht"), "{e}");
        let e = dispatch(
            Kind::Skills,
            &argv(&["install", "Böse/x"]),
            Some(&root),
            Some(&net),
        )
        .unwrap_err();
        assert!(e.contains("weder ein vorhandener Pfad"), "{e}");
        let e = dispatch(
            Kind::Skills,
            &argv(&["install", "review"]),
            Some(&root),
            None,
        )
        .unwrap_err();
        assert!(e.contains("lokalen Pfad"), "{e}");
        // Ein Plugin-Paket ist kein Skill-Paket.
        let e = dispatch(
            Kind::Plugins,
            &argv(&["install", "review"]),
            Some(&root),
            Some(&net),
        )
        .unwrap_err();
        assert!(e.contains("enthält skills"), "{e}");
        std::fs::remove_dir_all(&root).ok();
    }

    fn repo_path(rel: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join(rel)
    }

    /// The release packs the coding plugin next to `dokumente` into one
    /// `agentkit-plugins.json`; `plugins install NAME` picks either from it.
    #[test]
    fn coding_plugin_packs_into_one_asset_with_dokumente() {
        let args: Vec<String> = [
            "pack",
            "agent_framework_rs/examples/dokumente/plugin",
            "agentkit_app/plugins/coding",
        ]
        .iter()
        .map(|d| match *d {
            "pack" => d.to_string(),
            rel => repo_path(rel).to_string_lossy().into_owned(),
        })
        .collect();
        let text = dispatch(Kind::Plugins, &args, None, None).unwrap();
        let items = parse_pack(&text, Kind::Plugins).unwrap();
        assert_eq!(
            items.keys().map(String::as_str).collect::<Vec<_>>(),
            ["coding", "dokumente"]
        );
        let coding = &items["coding"];
        assert!(coding.contains_key("commands/coding.md"));
        for skill in [
            "commit-nachricht",
            "diff-review",
            "fehlersuche",
            "tests-schreiben",
        ] {
            assert!(
                coding.contains_key(&format!("skills/{skill}/SKILL.md")),
                "{skill}"
            );
        }
    }

    /// Until the flat pack is retired, the plugin ships copies of its skills.
    /// A copy that drifted would give users a different skill depending on the
    /// way they installed it.
    #[test]
    fn coding_plugin_skills_equal_the_flat_pack() {
        let flat = read_local(Kind::Skills, &repo_path("agentkit_app/skills")).unwrap();
        let plugin = read_local(Kind::Plugins, &repo_path("agentkit_app/plugins/coding")).unwrap();
        for (name, files) in &flat {
            for (rel, text) in files {
                let copy = &plugin["coding"][&format!("skills/{name}/{rel}")];
                assert_eq!(
                    copy.replace("\r\n", "\n"),
                    text.replace("\r\n", "\n"),
                    "{name}/{rel}"
                );
            }
        }
    }

    #[test]
    fn empty_skill_directory_is_not_an_installed_duplicate() {
        let root = tmp("empty-flat-directory");
        std::fs::create_dir_all(root.join("skills/auswerten")).unwrap();
        assert!(flat_duplicates_note(&root, "doku", &plugin()).is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Installing the plugin on top of flat-installed skills names the
    /// duplicates; without duplicates the output stays as it was.
    #[test]
    fn plugin_install_notes_flat_duplicates() {
        let root = tmp("flat-duplicates");
        let plugin_dir = repo_path("agentkit_app/plugins/coding")
            .to_string_lossy()
            .into_owned();
        let install_plugin = || {
            dispatch(
                Kind::Plugins,
                &["install".to_string(), plugin_dir.clone()],
                Some(&root),
                None,
            )
            .unwrap()
        };
        assert!(!install_plugin().contains("Note:"));

        let flat = repo_path("agentkit_app/skills")
            .to_string_lossy()
            .into_owned();
        dispatch(
            Kind::Skills,
            &["install".to_string(), flat],
            Some(&root),
            None,
        )
        .unwrap();
        let out = install_plugin();
        assert!(
            out.contains("Note: commit-nachricht, diff-review, fehlersuche, tests-schreiben"),
            "{out}"
        );
        assert!(
            root.join("skills/fehlersuche/SKILL.md").is_file(),
            "flat copies are kept"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    const SKILLS_JSON: &str = r#"{"format":"agentkit-paket","kind":"skills","version":1,"items":{"review":{"SKILL.md":"Review the diff."}}}"#;
    // Computed independently over the exact JSON bytes, without a trailing newline.
    const SKILLS_HASH: &str = "28b83b8dd81ef6d452771207dfd7e98467bffad7ccdb77e1691983bf2a49735d";
    #[cfg(feature = "upgrade")]
    const PLUGINS_JSON: &str = r#"{"format":"agentkit-paket","kind":"plugins","version":1,"items":{"demo":{"plugin.json":"{\"name\":\"demo\"}"}}}"#;
    const LATEST_API: &str = "https://api.github.com/repos/rudi77/agentkit_rs/releases/latest";

    struct PackageNet {
        release: &'static str,
        body: Result<&'static str, &'static str>,
        sums: Result<String, &'static str>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl PackageNet {
        fn new(
            body: Result<&'static str, &'static str>,
            sums: Result<String, &'static str>,
        ) -> Self {
            Self {
                release: r#"{"tag_name":"v1.2.3"}"#,
                body,
                sums,
                calls: Default::default(),
            }
        }
    }

    impl Netz for PackageNet {
        fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
            self.calls.borrow_mut().push(url.to_owned());
            self.body
                .map(|s| s.as_bytes().to_vec())
                .map_err(String::from)
        }

        fn text(&self, url: &str) -> Result<String, String> {
            self.calls.borrow_mut().push(url.to_owned());
            match url {
                LATEST_API => Ok(self.release.into()),
                "https://github.com/rudi77/agentkit_rs/releases/download/v1.2.3/SHA256SUMS" => {
                    self.sums.clone().map_err(String::from)
                }
                _ => panic!("unexpected request to {url}"),
            }
        }
    }

    #[test]
    fn missing_or_invalid_release_tag_stops_before_downloading_assets() {
        for release in ["{}", r#"{"tag_name":"v1.2.3/../../other"}"#] {
            let mut net = PackageNet::new(Ok(SKILLS_JSON), Err("unexpected checksum request"));
            net.release = release;
            assert!(download_pack(Kind::Skills, &net).is_err());
            assert_eq!(net.calls.into_inner(), [LATEST_API]);
        }
    }

    /// Answers the release page with `page` and serves the assets of v1.2.3.
    struct RedirectNet {
        page: Option<&'static str>,
        assets: PackageNet,
    }

    impl Netz for RedirectNet {
        fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
            self.assets.bytes(url)
        }

        fn text(&self, url: &str) -> Result<String, String> {
            self.assets.text(url)
        }

        fn redirect(&self, url: &str) -> Result<Option<String>, String> {
            assert_eq!(url, "https://github.com/rudi77/agentkit_rs/releases/latest");
            Ok(self.page.map(String::from))
        }
    }

    /// The tag comes from the redirect of the release page. The API is not
    /// asked, and the package and its checksum come from that one tag.
    #[cfg(feature = "upgrade")]
    #[test]
    fn latest_tag_comes_from_the_redirect_without_the_api() {
        let net = RedirectNet {
            page: Some("https://github.com/rudi77/agentkit_rs/releases/tag/v1.2.3"),
            assets: PackageNet::new(
                Ok(SKILLS_JSON),
                Ok(format!("{SKILLS_HASH}  agentkit-skills.json")),
            ),
        };
        let pack = download_pack(Kind::Skills, &net).unwrap();
        assert_eq!(pack, SKILLS_JSON.as_bytes());
        let base = "https://github.com/rudi77/agentkit_rs/releases/download/v1.2.3";
        assert_eq!(
            net.assets.calls.into_inner(),
            [
                format!("{base}/agentkit-skills.json"),
                format!("{base}/SHA256SUMS")
            ]
        );
    }

    /// An answer that names no release of this repository ends the install. It is
    /// not a reason to ask the API or to download anything.
    #[test]
    fn unexpected_redirect_stops_before_downloading_assets() {
        for page in [
            None,
            Some("https://github.com/rudi77/agentkit_rs/releases"),
            Some("https://github.com/other/agentkit_rs/releases/tag/v1.2.3"),
            Some("https://example.com/rudi77/agentkit_rs/releases/tag/v1.2.3"),
            Some("http://github.com/rudi77/agentkit_rs/releases/tag/v1.2.3"),
            Some("https://github.com/rudi77/agentkit_rs/releases/tag/v1.2.3/../../x"),
            Some("https://github.com/rudi77/agentkit_rs/releases/tag/nightly"),
        ] {
            let net = RedirectNet {
                page,
                assets: PackageNet::new(Ok(SKILLS_JSON), Err("unexpected checksum request")),
            };
            assert!(download_pack(Kind::Skills, &net).is_err(), "{page:?}");
            assert!(net.assets.calls.into_inner().is_empty(), "{page:?}");
        }
    }

    #[cfg(feature = "upgrade")]
    #[test]
    fn matching_release_checksums_allow_named_and_all_installs() {
        let plugin_hash = "05ee7d9a54ec5618eadecf03d89205a7495566c5145e480ce5146e286c524331";
        let sums =
            format!("{SKILLS_HASH}  agentkit-skills.json\n{plugin_hash} *agentkit-plugins.json\n");
        let root = tmp("verified");
        for (kind, arg, asset, body, file) in [
            (
                Kind::Skills,
                "review",
                "agentkit-skills.json",
                SKILLS_JSON,
                "skills/review/SKILL.md",
            ),
            (
                Kind::Plugins,
                "--all",
                "agentkit-plugins.json",
                PLUGINS_JSON,
                "plugins/demo/plugin.json",
            ),
        ] {
            let net = PackageNet::new(Ok(body), Ok(sums.clone()));
            dispatch_with_network(
                kind,
                &["install".into(), arg.into()],
                Some(&root),
                Some(&net),
            )
            .unwrap();
            let base = "https://github.com/rudi77/agentkit_rs/releases/download/v1.2.3";
            assert_eq!(
                net.calls.into_inner(),
                [
                    LATEST_API.to_owned(),
                    format!("{base}/{asset}"),
                    format!("{base}/SHA256SUMS"),
                ]
            );
            assert!(root.join(file).is_file());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_or_invalid_release_checksums_leave_the_install_directory_empty() {
        let root = tmp("bad-sums");
        for (sums, reason) in [
            (Err("HTTP 404"), "Could not fetch SHA256SUMS"),
            (Err("transfer interrupted"), "transfer interrupted"),
            (
                Ok(format!("{SKILLS_HASH}  agentkit-plugins.json")),
                "no entry for",
            ),
            (Ok("bad  agentkit-skills.json".into()), "malformed entry"),
        ] {
            let net = PackageNet::new(Ok(SKILLS_JSON), sums);
            let err = dispatch_with_network(
                Kind::Skills,
                &["install".into(), "--all".into()],
                Some(&root),
                Some(&net),
            )
            .unwrap_err();
            assert!(err.contains(reason), "{err}");
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(not(feature = "upgrade"))]
    #[test]
    fn custom_network_adapter_cannot_install_without_sha256_support() {
        let root = tmp("no-sha256");
        let net = PackageNet::new(
            Ok(SKILLS_JSON),
            Ok(format!("{SKILLS_HASH}  agentkit-skills.json")),
        );
        let err = dispatch_with_network(
            Kind::Skills,
            &["install".into(), "--all".into()],
            Some(&root),
            Some(&net),
        )
        .unwrap_err();
        assert!(err.contains("no SHA-256 support"), "{err}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "upgrade")]
    #[test]
    fn mismatched_plugin_checksum_prevents_installation() {
        let root = tmp("bad-plugin");
        let net = PackageNet::new(
            Ok(PLUGINS_JSON),
            Ok(format!("{SKILLS_HASH}  agentkit-plugins.json")),
        );
        let err = dispatch_with_network(
            Kind::Plugins,
            &["install".into(), "--all".into()],
            Some(&root),
            Some(&net),
        )
        .unwrap_err();
        assert!(
            err.contains("Checksum mismatch for agentkit-plugins.json"),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "upgrade")]
    #[test]
    fn interrupted_or_mismatched_download_never_replaces_an_installed_skill() {
        let root = tmp("bad-download");
        let skill = root.join("skills/review/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "original").unwrap();
        let wrong_hash = "0".repeat(64);
        for (body, hash, reason) in [
            (
                Err("transfer interrupted"),
                SKILLS_HASH,
                "transfer interrupted",
            ),
            (
                Ok(&SKILLS_JSON[..SKILLS_JSON.len() - 1]),
                SKILLS_HASH,
                "Checksum mismatch",
            ),
            (Ok(SKILLS_JSON), wrong_hash.as_str(), "Checksum mismatch"),
        ] {
            let net = PackageNet::new(body, Ok(format!("{hash}  agentkit-skills.json")));
            let err = dispatch_with_network(
                Kind::Skills,
                &["install".into(), "review".into()],
                Some(&root),
                Some(&net),
            )
            .unwrap_err();
            assert!(err.contains(reason), "{err}");
            assert_eq!(std::fs::read_to_string(&skill).unwrap(), "original");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
