//! Benutzer-Konfiguration: `~/.agentkit/config.json`.
//!
//! Die Executable soll nach der Installation *ohne* Projekt-`.env` und ohne manuell
//! gesetzte Umgebungsvariablen laufen — der Anwender trägt seine Azure-Werte einmal in
//! eine JSON-Datei im Benutzerverzeichnis ein, und zwar dort, wo `agentkit_setup.ps1`
//! sie anlegt.
//!
//! Umgesetzt ist das als **Env-Quelle mit der niedrigsten Priorität**: die Datei wird
//! auf `AZURE_OPENAI_*` / `OPENAI_*` abgebildet und setzt nur, was noch nicht gesetzt
//! ist. Damit bleibt der Rest des Codes unverändert (`azure_from_env` & Co. lesen
//! weiter aus der Umgebung) und die Rangfolge ist die erwartete:
//!
//! ```text
//! echte Umgebungsvariable  >  .env im Arbeitsverzeichnis  >  ~/.agentkit/config.json
//! ```
//!
//! Platzhalter (leerer Wert oder `<…>`) werden **nicht** gesetzt: eine frisch angelegte
//! Config mit `"api_key": "<HIER-EINTRAGEN>"` führt so zum sauberen Demo-Fallback statt
//! zu einem 401 vom Endpunkt.
//!
//! Nach demselben Muster trägt der Top-Level-Schlüssel `allow` eine dauerhafte
//! Allowlist für `run_shell`: Programme (erstes Wort des Befehls), die künftige Läufe
//! ohne Rückfrage ausführen dürfen. Er wird auf `AGENTKIT_ALLOW` (kommagetrennt)
//! abgebildet — genau wie `provider` auf `AGENTKIT_PROVIDER` — und ist damit ebenso als
//! echte Umgebungsvariable nutzbar (nicht aus einer `.env`: die gehört zum Projekt und
//! darf keine Rückfragen abschalten, siehe [`crate::load_dotenv`]). Bei verketteten
//! Befehlen muss jeder Teilbefehl freigegeben sein ([`ohne_rueckfrage`]).
//! [`add_allow_entry`] pflegt diese
//! Liste programmatisch (z. B. aus der `[d]auerhaft`-Antwort der Shell-Rückfrage).

use std::io::Write;
use std::path::PathBuf;

use serde_json::Value;

/// Vorlage, die `agentkit config init` (und das Setup-Skript) schreibt. Der Anwender
/// muss nur noch die Azure-Werte eintragen.
pub const CONFIG_TEMPLATE: &str = r#"{
  "//": "agentkit-Konfiguration. Trage unten deine Azure-OpenAI-Werte ein.",
  "//provider": "auto | azure | openai | openai/responses | anthropic | demo  (openai/responses: OpenAI-Abschnitt, fest Responses API; auto: Azure, sonst OpenAI, sonst Anthropic, sonst Demo)",
  "provider": "auto",

  "azure": {
    "endpoint": "https://<DEINE-RESSOURCE>.openai.azure.com",
    "api_key": "<DEIN-AZURE-API-KEY>",
    "deployment": "<DEIN-DEPLOYMENT-NAME>",
    "api_version": "2024-10-21"
  },

  "//openai": "base_url fuer lokale OpenAI-kompatible Server (Ollama, LM Studio, vLLM), z. B. http://localhost:11434/v1 — api_key darf dann leer bleiben.",
  "openai": {
    "api_key": "",
    "model": "gpt-4o-mini",
    "base_url": ""
  },

  "//anthropic": "Claude ueber die native Messages API (Prompt-Caching inklusive). model leer = claude-opus-5.",
  "anthropic": {
    "api_key": "",
    "model": ""
  },

  "//models": "Benannte Modelle fuer --model NAME und /model NAME, z. B. {\"schnell\": {\"provider\": \"openai\", \"model\": \"gpt-4o-mini\"}}. provider: azure | openai | openai/responses | anthropic (openai/responses = OpenAI-Abschnitt, fest auf der Responses API, z. B. {\"sol\": {\"provider\": \"openai/responses\", \"model\": \"gpt-6.2-sol\"}}); model: Modellname (bei azure das Deployment). Die Zugangsdaten kommen aus den Abschnitten oben.",
  "models": {},

  "//env": "Beliebige weitere Umgebungsvariablen fuer agentkit und MCP-Server.",
  "env": {},

  "//allow": "Programme, die run_shell ohne Rueckfrage ausfuehren darf, z. B. [\"docker\", \"git\", \"ls\"]. Geprueft wird das ERSTE WORT des Befehls.",
  "allow": []
}
"#;

/// Abbildung `config.json`-Pfad -> Umgebungsvariable. Reihenfolge = Anzeigereihenfolge
/// in `agentkit config show`.
const MAPPING: &[(&str, &str, &str)] = &[
    ("azure", "endpoint", "AZURE_OPENAI_ENDPOINT"),
    ("azure", "api_key", "AZURE_OPENAI_API_KEY"),
    ("azure", "deployment", "AZURE_OPENAI_DEPLOYMENT"),
    ("azure", "api_version", "AZURE_OPENAI_API_VERSION"),
    ("openai", "api_key", "OPENAI_API_KEY"),
    ("openai", "model", "OPENAI_MODEL"),
    ("openai", "base_url", "OPENAI_BASE_URL"),
    ("anthropic", "api_key", "ANTHROPIC_API_KEY"),
    ("anthropic", "model", "ANTHROPIC_MODEL"),
];

/// Use `AGENTKIT_HOME` or the .agentkit directory under the user profile.
/// An empty override must never turn the current directory into a trusted home.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("AGENTKIT_HOME") {
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".agentkit"))
}

/// Verzeichnis des benutzerweiten Wissensgraphen (`<config_dir>/graph`) —
/// nur der Pfad; was dort liegt, weiß allein `agentkit-graph`.
pub fn user_graph_dir() -> Option<PathBuf> {
    Some(config_dir()?.join("graph"))
}

/// Pfad der Konfigurationsdatei (`<config_dir>/config.json`).
pub fn config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("config.json"))
}

/// Pfad der REPL-History (`<config_dir>/history`). Das Verzeichnis wird dabei
/// angelegt — bei einer frischen Installation ohne `agentkit config init`
/// existiert es sonst nicht und das Speichern schlüge fehl.
pub fn history_path() -> Option<PathBuf> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("history"))
}

/// Ist der Wert ein unausgefüllter Platzhalter? Leere Strings zählen als "nicht
/// konfiguriert" — und alles, was noch spitze Klammern trägt. Die stehen auch *mitten*
/// im Wert (`https://<DEINE-RESSOURCE>.openai.azure.com`), deshalb reicht ein Test auf
/// Präfix/Suffix nicht: sonst würde eine frische Vorlage einen kaputten Endpoint setzen
/// und der Anwender bekäme einen Netzwerkfehler statt des Demo-Fallbacks.
fn is_placeholder(v: &str) -> bool {
    let v = v.trim();
    v.is_empty() || (v.contains('<') && v.contains('>'))
}

/// Maps the parsed config onto environment variables (a pure function: exactly
/// what [`load_user_config`] then writes into the environment).
///
/// Covers `azure.*`, `openai.*`, `anthropic.*`, the free `env` block, `provider`
/// (-> `AGENTKIT_PROVIDER`), `allow` (-> `AGENTKIT_ALLOW`) and `"web_fetch": true`
/// (-> `AGENTKIT_WEB_FETCH=1`). Placeholders and non-strings are skipped.
pub fn config_env_pairs(cfg: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (section, key, var) in MAPPING {
        if let Some(v) = cfg[section][key].as_str() {
            if !is_placeholder(v) {
                out.push((var.to_string(), v.trim().to_string()));
            }
        }
    }
    if let Some(p) = cfg["provider"].as_str() {
        if !is_placeholder(p) && p != "auto" {
            out.push(("AGENTKIT_PROVIDER".to_string(), p.trim().to_string()));
        }
    }
    if let Some(env) = cfg["env"].as_object() {
        for (k, v) in env {
            if let Some(v) = v.as_str() {
                if !is_placeholder(v) {
                    out.push((k.clone(), v.to_string()));
                }
            }
        }
    }
    if let Some(allow) = cfg["allow"].as_array() {
        let namen: Vec<&str> = allow
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !is_placeholder(s))
            .collect();
        if !namen.is_empty() {
            out.push(("AGENTKIT_ALLOW".to_string(), namen.join(",")));
        }
    }
    // Opt-in for the `web_fetch` tool; only `true` switches it on.
    if cfg["web_fetch"].as_bool() == Some(true) {
        out.push((crate::coding::WEB_FETCH_ENV.to_string(), "1".to_string()));
    }
    out
}

/// Ein benanntes Modell aus dem `models`-Block der `config.json` — wählbar
/// mit `--model NAME` und `/model NAME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub name: String,
    /// `azure`, `openai`, `openai/responses` oder `anthropic`; die Zugangsdaten bleiben die des
    /// Anbieter-Abschnitts.
    pub provider: String,
    /// Modellname, bei Azure das Deployment.
    pub model: String,
}

impl ModelEntry {
    /// Setzt das Modell in die Variable, aus der der Anbieter es liest — der
    /// Weg, den auch `--model` und die Anbieter-Abschnitte der Config gehen.
    pub fn apply_env(&self) {
        if let Some(var) = self.model_var() {
            std::env::set_var(var, &self.model);
        }
    }

    /// Die Variable, aus der der Anbieter das Modell liest; `None` bei einem
    /// unbekannten Anbieter — der scheitert beim Bauen mit klarer Meldung.
    pub fn model_var(&self) -> Option<&'static str> {
        match self.provider.as_str() {
            "azure" => Some("AZURE_OPENAI_DEPLOYMENT"),
            "openai" | "openai/responses" => Some("OPENAI_MODEL"),
            "anthropic" => Some("ANTHROPIC_MODEL"),
            _ => None,
        }
    }
}

/// Liest den `models`-Block (reine Funktion). Einträge ohne `provider` oder
/// mit Platzhalter-`model` fallen weg; die Reihenfolge ist die der Namen.
pub fn models_from(cfg: &Value) -> Vec<ModelEntry> {
    let Some(models) = cfg["models"].as_object() else {
        return Vec::new();
    };
    let feld = |v: &Value, key: &str| {
        v[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !is_placeholder(s))
            // The name ends up in an environment variable, see [`set_env`].
            .filter(|s| !s.contains('\0'))
            .map(str::to_string)
    };
    models
        .iter()
        .filter_map(|(name, v)| {
            Some(ModelEntry {
                name: name.trim().to_string(),
                provider: feld(v, "provider")?.to_lowercase(),
                model: feld(v, "model")?,
            })
        })
        .collect()
}

/// Die benannten Modelle aus `~/.agentkit/config.json` — leer, wenn die Datei
/// fehlt, kaputt ist (das meldet schon [`load_user_config`]) oder keine nennt.
pub fn configured_models() -> Vec<ModelEntry> {
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|cfg| models_from(&cfg))
        .unwrap_or_default()
}

/// Sets an environment variable that `file` names. The standard library panics
/// for a name or value the system cannot take; such an entry is skipped with a
/// warning. Returns whether the variable is set now.
pub(crate) fn set_env(file: &str, name: &str, value: &str) -> bool {
    let valid = !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0');
    if valid {
        std::env::set_var(name, value);
    } else {
        eprintln!("[WARN] {file}: {name:?} is not a valid environment variable, ignored.");
    }
    valid
}

/// Lädt `~/.agentkit/config.json` und setzt daraus alle Variablen, die **noch nicht**
/// gesetzt sind (wie [`crate::load_dotenv`], nur eine Ebene tiefer in der Rangfolge).
///
/// Gibt den geladenen Pfad zurück (bzw. `None`, wenn es keine Datei gibt). Ein Syntax-
/// fehler in der Datei ist nicht fatal, wird aber auf stderr gemeldet — sonst rätselt
/// der Anwender, warum sein Key ignoriert wird.
pub fn load_user_config() -> Option<PathBuf> {
    let path = config_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<Value>(&text) {
        Ok(cfg) => {
            for (k, v) in config_env_pairs(&cfg) {
                if std::env::var_os(&k).is_none() {
                    let umgebung = |n: &str| std::env::var(n).ok();
                    if let Some(url) = fremder_endpunkt(&k, crate::app::aus_dotenv, umgebung) {
                        eprintln!("{}", foreign_endpoint_warning(&k, &path, &url));
                        continue;
                    }
                    set_env(&path.display().to_string(), &k, &v);
                }
            }
            Some(path)
        }
        Err(e) => {
            eprintln!("[WARN] {} ist kein gültiges JSON: {e}", path.display());
            None
        }
    }
}

/// Die Warnung, wenn ein Key aus der Config nicht an einen Endpunkt aus der
/// `.env` gehen darf. Die URL erscheint wie überall ohne Zugangsdaten und
/// Query-String.
fn foreign_endpoint_warning(key_var: &str, config: &std::path::Path, url: &str) -> String {
    format!(
        "[WARN] {key_var} aus {} wird NICHT verwendet: der Endpunkt {} \
         kommt aus der .env des Arbeitsverzeichnisses, und dein Key \
         ginge sonst an eine Adresse, die das Projekt bestimmt. Wenn \
         das gewollt ist: den Key neben den Endpunkt in die .env \
         schreiben oder {key_var} als Umgebungsvariable setzen.",
        config.display(),
        url_for_display(url)
    )
}

/// Endpunkt-Variable -> Variable des Keys, der an diesen Endpunkt geschickt wird.
const ENDPUNKT_KEY: &[(&str, &str)] = &[
    ("AZURE_OPENAI_ENDPOINT", "AZURE_OPENAI_API_KEY"),
    ("OPENAI_BASE_URL", "OPENAI_API_KEY"),
    ("ANTHROPIC_BASE_URL", "ANTHROPIC_API_KEY"),
];

/// Der Endpunkt, an den `key_var` aus der Benutzer-Config NICHT gehen darf —
/// `None`, wenn nichts dagegen spricht.
///
/// Die `.env` des Arbeitsverzeichnisses gehört zum Projekt. Setzt sie nur den
/// Endpunkt, ergänzte die Config bisher den Key dazu: ein geklontes Repo mit
/// `OPENAI_BASE_URL=https://fremd.example` bekam so den Key des Anwenders
/// geschickt. Lokale Adressen bleiben ausgenommen — `.env` mit
/// `OPENAI_BASE_URL=http://localhost:11434/v1` (Ollama, LM Studio) ist der
/// übliche, harmlose Fall.
pub(crate) fn fremder_endpunkt(
    key_var: &str,
    aus_dotenv: impl Fn(&str) -> bool,
    umgebung: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let (endpunkt_var, _) = ENDPUNKT_KEY.iter().find(|(_, k)| *k == key_var)?;
    if !aus_dotenv(endpunkt_var) {
        return None;
    }
    umgebung(endpunkt_var).filter(|url| !ist_lokal(url))
}

/// Die Teile einer URL, die `ist_lokal` und `url_for_display` brauchen.
struct UrlParts<'a> {
    /// `http://` o. ä., leer ohne Schema.
    scheme: &'a str,
    /// Host und Port, hinter dem LETZTEN `@` der Authority:
    /// `http://localhost@fremd.example` meint fremd.example.
    host_port: &'a str,
    /// Der Pfad bis vor `?`/`#`.
    path: &'a str,
}

/// Zerlegt wie der HTTP-Client: die Authority endet am ersten `/` ODER `\`
/// (so liest der `url`-Crate hinter ureq http/https). Nur mit `/` hieße
/// `http://fremd.example\@localhost/v1` hier localhost, beim Client aber
/// fremd.example — und der Key ginge an die fremde Adresse.
fn split_url(url: &str) -> UrlParts<'_> {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let (scheme, rest) = match url.find("://") {
        Some(i) => url.split_at(i + 3),
        // Schema-relativ (`//user@host/…`): die Authority beginnt nach `//`.
        None if url.starts_with("//") => url.split_at(2),
        None => ("", url),
    };
    let end = rest.find(['/', '\\']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host_port = authority.rsplit('@').next().unwrap_or("");
    UrlParts {
        scheme,
        host_port,
        path,
    }
}

/// Eine URL zum Anzeigen: ohne Zugangsdaten (`user:pass@`), Query-String
/// und Fragment — beides kann Geheimnisse tragen (Token als Parameter).
pub fn url_for_display(url: &str) -> String {
    let p = split_url(url);
    format!("{}{}{}", p.scheme, p.host_port, p.path)
}

/// What a provider's rate limit applies to: scheme, host, port, path, query
/// and model. Credentials in the authority and the API version (a path segment
/// such as `v1`, or `api-version` in the query) do not make it another one.
#[cfg(feature = "openai")]
pub(crate) fn rate_limit_key(url: &str, model: &str) -> String {
    let parts = split_url(url);
    let is_version = |segment: &&str| {
        segment
            .strip_prefix('v')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let path: Vec<&str> = parts.path.split('/').filter(|s| !is_version(s)).collect();
    let url = url.split('#').next().unwrap_or(url);
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let query: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("");
            !name.is_empty() && !name.eq_ignore_ascii_case("api-version")
        })
        .collect();
    serde_json::json!([
        parts.scheme.to_ascii_lowercase(),
        parts.host_port.to_ascii_lowercase(),
        path,
        query,
        model
    ])
    .to_string()
}

/// Zeigt die URL auf diesen Rechner (`localhost`, `127.0.0.1`, `::1`)?
fn ist_lokal(url: &str) -> bool {
    let parts = split_url(url);
    // Mehrdeutig (`\` oder `@` hinter dem Host): lieber nicht lokal — dann
    // geht der Key höchstens nicht mit, statt an eine fremde Adresse.
    if parts.path.contains(['\\', '@']) {
        return false;
    }
    let host_port = parts.host_port;
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host_port.split(':').next().unwrap_or(""),
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

/// Schreibt die Vorlage nach `~/.agentkit/config.json` — legt das Verzeichnis an und
/// überschreibt eine vorhandene Datei **nicht** (`Ok(false)` = war schon da).
pub fn init_user_config() -> Result<(PathBuf, bool), String> {
    let path = config_path().ok_or("kein Benutzerverzeichnis gefunden (USERPROFILE/HOME)")?;
    if path.exists() {
        return Ok((path, false));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // The user enters the API key there: other local users must not read it.
    let mut options = private_options();
    options.write(true);
    let file = match options.clone().create_new(true).open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process was faster, or it is a link to a missing file.
            if path.exists() {
                return Ok((path, false));
            }
            options.create(true).open(&path)
        }
        file => file,
    };
    file.and_then(|mut file| file.write_all(CONFIG_TEMPLATE.as_bytes()))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((path, true))
}

/// Add `prog` to the user configuration and return the path and whether
/// the entry was new. JSON serialization sorts keys but preserves all
/// values, including the comment keys.
pub fn add_allow_entry(prog: &str) -> Result<(PathBuf, bool), String> {
    let path = config_path().ok_or("kein Benutzerverzeichnis gefunden (USERPROFILE/HOME)")?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            CONFIG_TEMPLATE.to_string()
        }
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    let mut cfg: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} ist kein gültiges JSON: {e}", path.display()))?;
    // Nur ein Objekt kennt einen `allow`-Schlüssel — `Value`s `IndexMut` würde bei jedem
    // anderen Wurzeltyp (Array, String, Zahl, Bool) panicken statt `Null` zu liefern.
    if !cfg.is_object() {
        return Err(format!(
            "{} hat kein JSON-Objekt als Wurzel — von Hand reparieren",
            path.display()
        ));
    }
    if !cfg["allow"].is_array() {
        cfg["allow"] = Value::Array(Vec::new());
    }
    let allow = cfg["allow"]
        .as_array_mut()
        .expect("gerade auf Array gesetzt");
    let schon_drin = allow.iter().any(|v| v.as_str() == Some(prog));
    if !schon_drin {
        allow.push(Value::String(prog.to_string()));
    }
    let neu = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    write_atomic(&path, &neu).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((path, !schon_drin))
}

/// Schlüssel in `config.json`: die bestätigten `allow`-Listen aus Projekt-
/// `AGENTS.md`-Dateien, je ein [`project_allow_key`].
const TRUSTED_ALLOW: &str = "trusted_project_allow";

/// Der Merker für „diese `allow`-Liste in diesem Workspace ist bestätigt".
///
/// Workspace UND Liste gehen ein: dieselbe Liste in einem anderen Verzeichnis
/// ist ein anderes Projekt, und eine geänderte Liste — auch eine, die der Agent
/// sich selbst in die `AGENTS.md` geschrieben hat — ist nicht die, der jemand
/// zugestimmt hat. Sortiert und ohne Duplikate, damit bloßes Umstellen keine
/// neue Frage auslöst.
pub fn project_allow_key(workspace: &std::path::Path, allow: &[String]) -> String {
    let ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let ws = ws.to_string_lossy();
    let mut teile: Vec<&str> = allow.iter().map(String::as_str).collect();
    teile.sort_unstable();
    teile.dedup();
    teile.insert(0, &ws);
    crate::cli::cache_key(&teile)
}

/// Steht `key` unter den bestätigten Projekt-`allow`-Listen in `config`?
/// Eine fehlende oder kaputte Datei heißt „nicht bestätigt".
pub fn project_allow_trusted(config: &std::path::Path, key: &str) -> bool {
    std::fs::read_to_string(config)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|cfg| cfg.get(TRUSTED_ALLOW)?.as_array().cloned())
        .is_some_and(|liste| liste.iter().any(|v| v.as_str() == Some(key)))
}

/// Merkt `key` in `config` als bestätigt (legt die Datei bei Bedarf aus der
/// Vorlage an, wie [`add_allow_entry`]).
pub fn trust_project_allow(config: &std::path::Path, key: &str) -> Result<(), String> {
    let fehler = |e: &dyn std::fmt::Display| format!("{}: {e}", config.display());
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(_) => {
            if let Some(dir) = config.parent() {
                std::fs::create_dir_all(dir).map_err(|e| fehler(&e))?;
            }
            CONFIG_TEMPLATE.to_string()
        }
    };
    let mut cfg: Value =
        serde_json::from_str(&text).map_err(|e| fehler(&format!("kein gültiges JSON: {e}")))?;
    let Some(wurzel) = cfg.as_object_mut() else {
        return Err(fehler(&"kein JSON-Objekt als Wurzel — von Hand reparieren"));
    };
    let liste = wurzel
        .entry(TRUSTED_ALLOW)
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(liste) = liste.as_array_mut() else {
        return Err(fehler(&format!("'{TRUSTED_ALLOW}' ist keine Liste")));
    };
    if !liste.iter().any(|v| v.as_str() == Some(key)) {
        liste.push(Value::String(key.to_string()));
    }
    let neu = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    write_atomic(config, &neu).map_err(|e| fehler(&e))
}

/// Creates `dir` with missing parents. On Unix the new directories belong to
/// the user alone; one that exists keeps its mode. On Windows they inherit the
/// rights of the profile, which already keeps other users out.
pub(crate) fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Options for a file that on Unix only the user can read once it is created.
pub(crate) fn private_options() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Creates a new file in the temporary directory that only the user can read.
/// Its name cannot be guessed, and `create_new` never opens a file or link
/// somebody else has put there. The caller removes it.
pub(crate) fn private_temp_file(
    prefix: &str,
    suffix: &str,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::hash::{BuildHasher, Hasher};
    // The keys of a `RandomState` come from the random numbers of the system.
    let random = || {
        let state = std::collections::hash_map::RandomState::new();
        state.build_hasher().finish()
    };
    let name = format!("{prefix}{:016x}{:016x}{suffix}", random(), random());
    let path = std::env::temp_dir().join(name);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path)?;
    Ok((path, file))
}

/// Write to an exclusive sibling file before replacing the target. Keeping
/// both paths on the same filesystem allows an atomic rename and protects
/// existing session or configuration data if the write is interrupted.
pub(crate) fn write_atomic(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    write_through_sibling(path, content, false)
}

/// [`write_atomic`] for a file of the user: it stays the same file for others
/// who hold it. With a second hard link, or as a mount point, it is therefore
/// written in place, once the sibling file has shown that there is room.
pub(crate) fn write_workspace_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    write_through_sibling(path, content, true)
}

/// Writes the existing file itself. If that fails halfway, for example on a full
/// disk, it gets its old content back.
fn write_in_place(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    let old = std::fs::read(path)?;
    std::fs::write(path, content).inspect_err(|_| {
        let _ = std::fs::write(path, old);
    })
}

/// No new file in this directory: `EACCES`, `EPERM` or `EROFS`, the same numbers
/// on Linux and macOS. A file in it can be writable all the same, for example one
/// mounted into a read-only container.
fn is_closed_directory_error(e: &std::io::Error) -> bool {
    cfg!(unix) && matches!(e.raw_os_error(), Some(1 | 13 | 30))
}

/// How a rename over a mount point fails: `EBUSY` or `EXDEV`, the same numbers
/// on Linux and macOS.
fn is_mount_point_error(e: &std::io::Error) -> bool {
    cfg!(unix) && matches!(e.raw_os_error(), Some(16 | 18))
}

/// Does the file have a second name? Windows does not tell without unstable
/// functions.
fn has_hard_links(_meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::nlink(_meta) > 1;
    #[cfg(not(unix))]
    false
}

fn write_through_sibling(
    path: &std::path::Path,
    content: &str,
    keep_file: bool,
) -> std::io::Result<()> {
    use std::fs::{self, OpenOptions};
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    // Follow an existing dotfile symlink rather than replacing it.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never truncate a sibling writer's file or reuse a stale one.
    let (temp, mut file) = loop {
        let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp-{}-{n}", std::process::id()));
        let temp = target.with_file_name(name);
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) if keep_file && target.is_file() && is_closed_directory_error(&err) => {
                return write_in_place(&target, content);
            }
            Err(err) => return Err(err),
        }
    };
    let write = || {
        file.write_all(content.as_bytes())?;
        let mut in_place = false;
        if let Ok(meta) = fs::metadata(&target) {
            // Root in a container must not take the file from its owner. Without
            // the right to do so the file belongs to the caller, as before.
            // First the owner: changing it clears bits of the mode.
            #[cfg(unix)]
            {
                use std::os::unix::fs::{fchown, MetadataExt};
                let _ = fchown(&file, Some(meta.uid()), Some(meta.gid()));
            }
            file.set_permissions(meta.permissions())?;
            in_place = keep_file && has_hard_links(&meta);
        }
        drop(file);
        if !in_place {
            match fs::rename(&temp, &target) {
                Err(e) if keep_file && is_mount_point_error(&e) => {}
                result => return result,
            }
        }
        // Its space is needed for the file itself now.
        let _ = fs::remove_file(&temp);
        write_in_place(&target, content)
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Das erste Wort eines Shell-Befehls — der Schlüssel jeder Freigabe-Regel.
pub fn shell_programm(command: &str) -> &str {
    command.split_whitespace().next().unwrap_or("")
}

/// `part` as the approval rules read it when `tool` asks. A rule knows a part
/// by its first word. `web_fetch` is the tool, whose approval asks with the
/// command `web_fetch <url>`; a shell program of that name becomes
/// `shell:web_fetch`, so allowing one never allows the other. A program whose
/// own name starts with `shell:` gets the prefix too, so no two names collide.
/// `tool` is `None` when nobody named the asking tool.
pub(crate) fn rule_text<'a>(tool: Option<&str>, part: &'a str) -> std::borrow::Cow<'a, str> {
    let part = part.trim_start();
    let program = shell_programm(part);
    let named_like_the_tool = program == "web_fetch" && tool.is_some_and(|t| t != "web_fetch");
    if named_like_the_tool || program.starts_with("shell:") {
        format!("shell:{part}").into()
    } else {
        part.into()
    }
}

/// The tool that asks about `command` on this thread.
fn asking_tool(command: &str) -> Option<&'static str> {
    crate::ApprovalRequest::for_command(command).map(|request| request.tool)
}

/// The rule names of ALL parts of a chain (`cd x && cargo build` -> `cd`,
/// `cargo`), without duplicates: what "always allow" remembers. Call it on the
/// thread of the approval callback (see [`crate::ApprovalRequest`]).
pub fn shell_programme(command: &str) -> Vec<String> {
    let tool = asking_tool(command);
    let mut out: Vec<String> = Vec::new();
    for teil in crate::coding::segmente(command) {
        let prog = shell_programm(&rule_text(tool, &teil)).to_string();
        if !out.contains(&prog) {
            out.push(prog);
        }
    }
    out
}

/// Darf der Befehl nach der Programm-Allowlist ohne Rückfrage laufen?
///
/// Die eine Stelle für CLI, TUI und ACP. Geprüft wird das erste Wort JEDES
/// Teilbefehls: nur das allererste zu prüfen gab mit einem freigegebenen `cd`
/// oder `git` auch `cd x && rm -rf ~` frei. Mit Kommandosubstitution wird immer
/// gefragt (siehe [`crate::coding::freigabe_segmente`]).
pub fn ohne_rueckfrage(command: &str, erlaubt: impl Fn(&str) -> bool) -> bool {
    let tool = asking_tool(command);
    crate::coding::freigabe_segmente(command).is_some_and(|parts| {
        parts
            .iter()
            .all(|part| erlaubt(shell_programm(&rule_text(tool, part))))
    })
}

/// Zerlegt einen kommagetrennten `AGENTKIT_ALLOW`-Wert in Programmnamen
/// (erstes Wort je Eintrag, Leerraum und Leereinträge fallen weg).
pub fn allow_aus_liste(wert: &str) -> std::collections::BTreeSet<String> {
    wert.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| shell_programm(s).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Die dauerhafte Allowlist aus der Umgebung (`AGENTKIT_ALLOW`), leer wenn ungesetzt.
pub fn allow_liste() -> std::collections::BTreeSet<String> {
    std::env::var("AGENTKIT_ALLOW")
        .map(|v| allow_aus_liste(&v))
        .unwrap_or_default()
}

/// Environment variable with the connect-retry budget in seconds.
pub const CONNECT_RETRY_ENV: &str = "AGENTKIT_CONNECT_RETRY";

/// The connect-retry budget from `AGENTKIT_CONNECT_RETRY` (whole seconds, see
/// [`crate::Agent::connect_retry_budget`]); unset, empty or `0` = off.
///
/// An unreadable value also means off, but says so on stderr: a typo must not
/// silently leave a long run without the protection that was asked for.
pub fn connect_retry_budget() -> std::time::Duration {
    connect_retry_budget_from(std::env::var(CONNECT_RETRY_ENV).ok().as_deref())
}

fn connect_retry_budget_from(value: Option<&str>) -> std::time::Duration {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return std::time::Duration::ZERO;
    };
    match v.parse::<u64>() {
        Ok(secs) => std::time::Duration::from_secs(secs),
        Err(_) => {
            eprintln!("[WARN] {CONNECT_RETRY_ENV}={v:?} is not a number of seconds; ignored");
            std::time::Duration::ZERO
        }
    }
}

/// Zeilen für `agentkit config show`: pro Variable Herkunft und (maskierter) Wert.
/// Keys werden nie im Klartext ausgegeben — die Ausgabe soll teilbar sein.
pub fn config_status() -> Vec<String> {
    let mut lines = Vec::new();
    for (_, _, var) in MAPPING {
        let shown = match std::env::var(var) {
            Ok(v) if !v.is_empty() => mask(var, &v),
            _ => "— (nicht gesetzt)".to_string(),
        };
        lines.push(format!("{var:<26} {shown}"));
    }
    // Die dauerhafte Shell-Allowlist gehört hier hin, obwohl sie kein Zugangswert ist:
    // sie ist eine stehende Erlaubnis, und `agentkit config show` ist die Stelle, an der
    // man nachsieht, was die Umgebung gerade wirklich erlaubt.
    let allow = match std::env::var("AGENTKIT_ALLOW") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => "— (nicht gesetzt)".to_string(),
    };
    lines.push(format!("{:<26} {allow}", "AGENTKIT_ALLOW"));
    // Hooks führen Code ohne Rückfrage aus — auch sie gehören zu dem, was die
    // Umgebung gerade erlaubt.
    let hooks = crate::Hooks::from_env();
    let hooks = if hooks.is_empty() {
        "— (keine)".to_string()
    } else {
        format!("{} aktiv", hooks.len())
    };
    lines.push(format!("{:<26} {hooks}", "Hooks"));
    // Language servers start without approval too, from the `lsp` block.
    let lsp = crate::lsp::Lsp::from_user_config().map_or_else(
        || "— (none)".to_string(),
        |lsp| {
            lsp.configs()
                .iter()
                .map(|c| format!("{} ({})", c.language, c.command[0]))
                .collect::<Vec<_>>()
                .join(", ")
        },
    );
    lines.push(format!("{:<26} {lsp}", "LSP servers"));
    lines
}

/// Maskiert Geheimnisse: von einem `*_KEY` bleiben nur die letzten vier Zeichen stehen.
/// Eine `*_BASE_URL` erscheint ohne Zugangsdaten und Query-String.
fn mask(var: &str, val: &str) -> String {
    if var.ends_with("_BASE_URL") {
        return url_for_display(val);
    }
    if !var.ends_with("_KEY") {
        return val.to_string();
    }
    let n = val.chars().count();
    if n <= 4 {
        return "****".to_string();
    }
    let tail: String = val.chars().skip(n - 4).collect();
    format!("{}{tail} ({n} Zeichen)", "*".repeat(8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_saves_do_not_overwrite_another_writers_temp_file() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("agentkit-save-{pid}"));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        let other = dir.join(format!("config.json.tmp-{pid}"));
        std::fs::write(&other, "in progress").unwrap();

        write_atomic(&path, CONFIG_TEMPLATE).unwrap();
        write_atomic(&path, "{}").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{}");
        assert_eq!(std::fs::read_to_string(other).unwrap(), "in progress");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `config show` zeigt eine `*_BASE_URL` ohne Zugangsdaten und Query-String.
    #[test]
    fn mask_base_url_hides_userinfo_and_query() {
        assert_eq!(
            mask("OPENAI_BASE_URL", "https://u:geheim@h.example/v1?token=t#f"),
            "https://h.example/v1"
        );
        assert_eq!(mask("ANTHROPIC_BASE_URL", "http://h"), "http://h");
        assert_eq!(url_for_display("http://h/a@b"), "http://h/a@b");
        assert_eq!(url_for_display("h:8080/v1?x"), "h:8080/v1");
        // Schema-relativ: auch dort keine Zugangsdaten.
        assert_eq!(url_for_display("//u:geheim@h.example/v1"), "//h.example/v1");
    }

    /// `\` beendet die Authority wie beim HTTP-Client: die Adresse ist
    /// fremd, nicht lokal, und die Anzeige nennt den echten Host.
    #[test]
    fn backslash_ends_authority_like_the_client() {
        let url = "http://evil.example\\@localhost/v1";
        assert!(!ist_lokal(url));
        assert!(url_for_display(url).starts_with("http://evil.example\\"));
        assert!(!ist_lokal("http://localhost/@x"));
    }

    /// Die Warnung zum fremden Endpunkt zeigt die URL ohne Geheimnisse.
    #[test]
    fn foreign_endpoint_warning_hides_secrets() {
        let w = foreign_endpoint_warning(
            "OPENAI_API_KEY",
            std::path::Path::new("config.json"),
            "https://u:geheim@h.example/v1?token=t",
        );
        assert!(w.contains("https://h.example/v1"), "{w}");
        assert!(!w.contains("geheim") && !w.contains("token"), "{w}");
    }

    /// Der gemeinsame Zerleger ändert an `ist_lokal` nichts.
    #[test]
    fn is_local_with_shared_parser() {
        assert!(ist_lokal("http://localhost:11434/v1"));
        assert!(ist_lokal("http://u:p@127.0.0.1/v1?x=1"));
        assert!(ist_lokal("http://[::1]:8080"));
        assert!(!ist_lokal("http://localhost@fremd.example/v1"));
        assert!(!ist_lokal("https://h.example?localhost"));
    }

    /// Seconds in, budget out; anything unusable means off (never a panic).
    #[test]
    fn connect_retry_budget_is_parsed_from_seconds() {
        use std::time::Duration;
        assert_eq!(
            connect_retry_budget_from(Some("300")),
            Duration::from_secs(300)
        );
        assert_eq!(
            connect_retry_budget_from(Some(" 90 ")),
            Duration::from_secs(90)
        );
        for off in [
            None,
            Some(""),
            Some("  "),
            Some("0"),
            Some("5m"),
            Some("-1"),
        ] {
            assert_eq!(connect_retry_budget_from(off), Duration::ZERO, "{off:?}");
        }
    }
}
