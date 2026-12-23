//! The specification of a swarm as the model (or the user) writes it: its
//! shape, its limits and the check that turns it into a valid build plan.
//! Building and running the swarm is [`crate::dynamic`].

use agentkit::SUBAGENT_MAX_STEPS;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Harte Obergrenzen für einen dynamisch erzeugten Schwarm. Das Modell darf
/// darunter bleiben, nie darüber — ein Schwarm sind N parallele Agent-Loops,
/// und die einzige Bremse gegen eine entgleiste Spezifikation ist diese Grenze.
#[derive(Clone, Debug)]
pub struct SwarmLimits {
    pub max_agents: usize,
    /// HARTE Obergrenze der Zustellungen — nicht der Regelwert. Den Default
    /// rechnet [`MESSAGES_PER_AGENT`] aus der Mitgliederzahl aus.
    pub max_messages: usize,
    /// Obergrenze der Laufzeit. `None` = KEINE — ein Schwarm darf beliebig lange
    /// arbeiten, solange er arbeitet. Der Hänge-Schutz ist der Leerlauf
    /// ([`max_idle_s`](Self::max_idle_s)), nicht die Wanduhr: die knappe
    /// Ressource ist das Modell-Kontingent, nicht die Zeit. Ein vom Modell
    /// gesetztes `max_laufzeit_s` gilt trotzdem und wird hierauf gedeckelt.
    pub max_runtime_s: Option<u64>,
    /// Token limit of every swarm (input plus output tokens of all members,
    /// see `SwarmBuilder::max_tokens`). `None` = no limit. Set only by
    /// the application that registers the tool; the model cannot choose or
    /// raise it. With a limit each swarm's members get a bus of their own.
    pub max_tokens: Option<u64>,
    /// Model-call limit of every swarm (see `SwarmBuilder::max_model_calls`).
    /// `None` = no limit; like `max_tokens` not open to the model.
    pub max_model_calls: Option<u64>,
    /// The swarm ends after this long without activity: with
    /// [`CompletionReason::Consensus`] if a proposal has its quorum by then,
    /// otherwise with [`CompletionReason::Idle`].
    pub max_idle_s: u64,
    /// Abstimmungsfrist in Sekunden nach Erreichen des Quorums; `0` = sofort
    /// entscheiden (siehe `runtime::DEFAULT_VOTE_WINDOW`).
    pub vote_window_s: u64,
    /// Loop-Schritte je Mitglied und Nachricht.
    pub max_steps: usize,
    pub mailbox_capacity: usize,
}

/// Nachrichten-Budget je Mitglied; daraus entsteht der Default von
/// `max_nachrichten`.
///
/// Warum nicht der frühere feste Wert (60): eine Zustellung ist die Einheit,
/// nicht eine Konversation — ein `swarm_broadcast` kostet eine Einheit PRO
/// Nachbar. Im Mesh zahlt also jeder Turn n-1. Bei vier Mitgliedern reichten 60
/// Zustellungen für rund 20 Turns im GANZEN Schwarm (fünf pro Mitglied), und der
/// Schwarm starb am Limit, bevor irgendjemand fertig recherchiert hatte. Mit der
/// Mitgliederzahl zu skalieren hält den Spielraum pro Mitglied konstant, statt
/// ihn mit jedem zusätzlichen Mitglied zu dritteln.
pub const MESSAGES_PER_AGENT: usize = 120;

impl Default for SwarmLimits {
    fn default() -> Self {
        SwarmLimits {
            max_agents: 6,
            max_messages: 2_000,
            max_runtime_s: None,
            max_tokens: None,
            max_model_calls: None,
            max_idle_s: 300,
            vote_window_s: 20,
            // Dieselbe Luft wie ein Sub-Agent — eine Quelle, kein zweites Literal.
            max_steps: SUBAGENT_MAX_STEPS,
            mailbox_capacity: crate::DEFAULT_MAILBOX_CAPACITY,
        }
    }
}

// --------------------------------------------------------------- Spezifikation

/// Die Schwarm-Spezifikation, wie das Modell sie liefert.
#[derive(Debug, Deserialize)]
pub(crate) struct SwarmSpec {
    pub auftrag: String,
    pub agenten: Vec<AgentSpec>,
    #[serde(default)]
    pub topologie: Option<String>,
    #[serde(default)]
    pub verbindungen: Vec<Vec<String>>,
    #[serde(default)]
    pub start_agent: Option<String>,
    #[serde(default)]
    pub erforderliche_zustimmungen: Option<usize>,
    #[serde(default)]
    pub max_nachrichten: Option<usize>,
    #[serde(default)]
    pub max_laufzeit_s: Option<u64>,
    /// Gestalt des erwarteten GESAMTergebnisses — siehe [`ergebnis_schema_block`].
    #[serde(default)]
    pub ergebnis_schema: Option<Value>,
}

/// Ein Mitglied der Spezifikation.
#[derive(Debug, Deserialize)]
pub(crate) struct AgentSpec {
    pub id: String,
    #[serde(default)]
    pub rolle: Option<String>,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub tools: Option<String>,
    #[serde(default)]
    pub strategie: Option<String>,
    #[serde(default)]
    pub skills: bool,
    /// Urteilsstil dieses Mitglieds — siehe [`charakter_block`].
    #[serde(default)]
    pub charakter: Option<String>,
}

// ------------------------------------------------------------------ Topologie

/// Löst `topologie`/`verbindungen` in konkrete Kantenpaare auf.
/// Explizite `verbindungen` gewinnen; ohne beides gilt `mesh`.
pub(crate) fn resolve_edges(
    spec: &SwarmSpec,
    ids: &[String],
) -> Result<Vec<(String, String)>, String> {
    if !spec.verbindungen.is_empty() {
        let mut out = Vec::new();
        for pair in &spec.verbindungen {
            let [a, b] = pair.as_slice() else {
                return Err(format!(
                    "'verbindungen' erwartet Paare [von, nach], bekam {pair:?}"
                ));
            };
            // Wie die IDs selbst getrimmt vergleichen — `ids` sind es bereits.
            let (a, b) = (a.trim().to_string(), b.trim().to_string());
            for endpoint in [&a, &b] {
                if !ids.contains(endpoint) {
                    return Err(format!(
                        "Verbindung verweist auf unbekannte Agent-ID '{endpoint}'"
                    ));
                }
            }
            if a == b {
                return Err(format!("Verbindung von '{a}' auf sich selbst"));
            }
            out.push((a, b));
        }
        return Ok(out);
    }
    let preset = spec
        .topologie
        .as_deref()
        .unwrap_or("mesh")
        .trim()
        .to_lowercase();
    let mut out = Vec::new();
    match preset.as_str() {
        "mesh" | "vollvermascht" => {
            for (i, a) in ids.iter().enumerate() {
                for b in &ids[i + 1..] {
                    out.push((a.clone(), b.clone()));
                }
            }
        }
        "kette" => {
            for pair in ids.windows(2) {
                out.push((pair[0].clone(), pair[1].clone()));
            }
        }
        "stern" => {
            for b in &ids[1..] {
                out.push((ids[0].clone(), b.clone()));
            }
        }
        other => {
            return Err(format!(
                "unbekannte 'topologie' '{other}' — erlaubt: mesh, kette, stern \
                 (oder 'verbindungen' als Liste von Paaren)"
            ))
        }
    }
    Ok(out)
}

pub(crate) fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "auftrag": {
                "type": "string",
                "description": "Die Mission des Schwarms — inklusive der Frage, woran der Schwarm erkennt, dass er fertig ist."
            },
            "agenten": {
                "type": "array",
                "description": "Die Mitglieder (2-4 sind der Regelfall). Gib jedem eine klar unterschiedliche Aufgabe.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string", "description": "Kurze eindeutige ID, z. B. 'architekt'."},
                        "system": {"type": "string", "description": "System-Prompt dieses Mitglieds (wer es ist, was es beiträgt)."},
                        "rolle": {"type": "string", "description": "Optional: Name einer vordefinierten Rolle statt eines eigenen System-Prompts."},
                        "tools": {"type": "string", "description": "Tool-Zugriff: 'read_only' (Default), 'alle' oder eine Komma-Liste von Tool-Namen."},
                        "strategie": {"type": "string", "enum": ["react", "plan", "plain"], "description": "Strategie dieses Mitglieds (Default: react)."},
                        "charakter": {"type": "string", "description": "Urteilsstil dieses Mitglieds, UNABHÄNGIG von seiner Rolle: was es gewichtet, wie hartnäckig es nachbohrt, wann ihm etwas reicht. Gib den Mitgliedern DEUTLICH VERSCHIEDENE Charaktere — etwa vorsichtig-risikoscheu vs. pragmatisch, detailversessen vs. Überblick, fordernd-widersprechend vs. konsensorientiert, kurzfristig lauffähig vs. langfristig wartbar. Gleichartige Charaktere heben sich gegenseitig auf: der Sinn ist Reibung, nicht Schmuck. Der Belegmaßstab bleibt für alle gleich (Fundstellen mit Datei:Zeile) — der Charakter ändert die Gewichtung, nicht die Sorgfalt."},
                        "skills": {"type": "boolean", "description": "Skills-Werkzeuge dazugeben (nur wirksam, wenn das Frontend Skills konfiguriert hat)."}
                    },
                    "required": ["id"]
                }
            },
            "topologie": {
                "type": "string",
                "enum": ["mesh", "kette", "stern"],
                "description": "Wer mit wem reden darf. mesh = alle mit allen (Default), kette = der Reihe nach, stern = das erste Mitglied mit allen anderen."
            },
            "verbindungen": {
                "type": "array",
                "description": "Alternative zu 'topologie': explizite Paare, z. B. [[\"a\",\"b\"],[\"b\",\"c\"]]. Verbindungen gelten in beide Richtungen.",
                "items": {"type": "array", "items": {"type": "string"}}
            },
            "start_agent": {"type": "string", "description": "Wer den Auftrag zuerst bekommt (Default: das erste Mitglied)."},
            "erforderliche_zustimmungen": {
                "type": "integer",
                "description": "Wie viele Nachbarn einem Abschluss-Vorschlag zustimmen müssen. Obergrenze sind die Nachbarn des am schwächsten verbundenen Mitglieds — nur wer einen Vorschlag sieht, kann über ihn abstimmen. Default ist die Mehrheit davon; setze den Wert nur, wenn du Einstimmigkeit brauchst."
            },
            "max_nachrichten": {"type": "integer", "description": "Obergrenze der Zustellungen im Schwarm (Default: 120 je Mitglied, höchstens 2000). Ein Broadcast kostet eine Zustellung pro Nachbar."},
            "ergebnis_schema": {
                "description": "Gestalt des erwarteten GESAMTergebnisses (JSON-Objekt oder Beschreibungstext). Steht im Prompt JEDES Mitglieds. Dringend empfohlen, sobald der Auftrag mehrere Perspektiven verlangt: ohne Schema kennt ein Mitglied nur seinen eigenen Teil und schlägt genau den als Abschluss vor — konkurrierende Teilvorschläge statt einer gemeinsamen Synthese."
            },
            "max_laufzeit_s": {"type": "integer", "description": "Harte Obergrenze der Laufzeit in Sekunden. Normalerweise WEGLASSEN — dann arbeitet der Schwarm so lange, wie er produktiv ist, und endet über Konsens, Nachrichtenbudget oder Leerlauf. Nur setzen, wenn der Lauf wirklich nach einer festen Zeit vorbei sein muss."}
        },
        "required": ["auftrag", "agenten"]
    })
}

/// Eine geprüfte Spezifikation: alles, was der Bau noch braucht, in gültiger Form.
pub(crate) struct Geprueft {
    pub auftrag: String,
    pub ids: Vec<String>,
    pub edges: Vec<(String, String)>,
    pub start_agent: String,
    pub quorum: usize,
    pub max_messages: usize,
    pub max_runtime_s: Option<u64>,
}

/// Prüft die Spezifikation und deckelt sie auf die [`SwarmLimits`]. Fehler sind
/// Texte fürs Modell (der Aufrufer macht `soft(...)` daraus), keine Panics.
pub(crate) fn pruefe(spec: &SwarmSpec, limits: &SwarmLimits) -> Result<Geprueft, String> {
    let auftrag = spec.auftrag.trim().to_string();
    if auftrag.is_empty() {
        return Err("'auftrag' fehlt — beschreibe die Mission des Schwarms.".to_string());
    }
    let ids: Vec<String> = spec
        .agenten
        .iter()
        .map(|a| a.id.trim().to_string())
        .collect();
    if ids.is_empty() {
        return Err(
            "'agenten' ist leer — ein Schwarm braucht mindestens ein Mitglied.".to_string(),
        );
    }
    if ids.len() > limits.max_agents {
        return Err(format!(
            "{} Mitglieder überschreiten das Limit von {} — fasse den Schwarm enger.",
            ids.len(),
            limits.max_agents
        ));
    }
    let mut gesehen = HashSet::new();
    for id in &ids {
        if id.is_empty() {
            return Err(
                "leere Agent-ID — jedes Mitglied braucht eine kurze eindeutige 'id'.".to_string(),
            );
        }
        if id == crate::RUNTIME_SENDER {
            return Err(format!("'{id}' ist als Agent-ID reserviert."));
        }
        if !gesehen.insert(id.clone()) {
            return Err(format!("doppelte Agent-ID '{id}'."));
        }
    }
    let start_agent = match spec.start_agent.as_deref().map(str::trim) {
        Some(s) if !ids.iter().any(|id| id == s) => {
            return Err(format!("unbekannter 'start_agent' '{s}'."))
        }
        Some(s) => s.to_string(),
        None => ids[0].clone(),
    };

    let edges = resolve_edges(spec, &ids)?;

    Ok(Geprueft {
        auftrag,
        quorum: quorum(spec.erforderliche_zustimmungen, &ids, &edges),
        // Default aus der Mitgliederzahl, gedeckelt auf die harte Obergrenze.
        max_messages: spec
            .max_nachrichten
            .unwrap_or(ids.len() * MESSAGES_PER_AGENT)
            .clamp(1, limits.max_messages),
        edges,
        ids,
        start_agent,
        // Ohne Angabe KEINE Laufzeitgrenze (siehe `SwarmLimits::max_runtime_s`).
        max_runtime_s: match (spec.max_laufzeit_s, limits.max_runtime_s) {
            (Some(s), Some(deckel)) => Some(s.clamp(1, deckel)),
            (Some(s), None) => Some(s.max(1)),
            (None, deckel) => deckel,
        },
    })
}

/// Wie viele Zustimmungen ein Abschluss-Vorschlag braucht.
///
/// Die OBERGRENZE ist NICHT `n-1`: `swarm_propose` stellt den Vorschlag nur den
/// direkten Nachbarn des Vorschlagenden zu, abstimmen kann also nur, wer ihn auch
/// sieht. In einer Kette a–b–c erreicht ein Vorschlag von `a` nur `b` — ein Quorum
/// von 2 wäre unerfüllbar und der Schwarm liefe stumm in den Leerlauf-Abbruch
/// (`max_idle_s`, Default 300 s). Maßgeblich ist deshalb der kleinste Knotengrad: so viele
/// Stimmen kann JEDES Mitglied einsammeln, ganz gleich wer vorschlägt.
///
/// Der DEFAULT ist die Mehrheit davon, nicht das Maximum. Im Mesh war der
/// Knotengrad `n-1`, das Default-Quorum also Einstimmigkeit: ein einziges
/// Mitglied, das sich enthält oder gerade in einem langen Turn steckt, machte den
/// Konsens unmöglich — der Schwarm lief zwangsläufig in ein Limit statt in ein
/// Ergebnis. Eine Mehrheit der Stimmberechtigten ist der Konsens, den die Policy
/// meint; wer Einstimmigkeit will, fordert sie über `erforderliche_zustimmungen`
/// ausdrücklich an.
///
/// Ein Solo-Schwarm landet bei 0 und schließt sofort beim Vorschlag ab.
pub(crate) fn quorum(
    gewuenscht: Option<usize>,
    ids: &[String],
    edges: &[(String, String)],
) -> usize {
    let erreichbar = ids
        .iter()
        .map(|id| edges.iter().filter(|(a, b)| a == id || b == id).count())
        .min()
        .unwrap_or(0);
    gewuenscht.unwrap_or(erreichbar.div_ceil(2)).min(erreichbar)
}

/// Die Nachbarn eines Agenten aus der aufgelösten (ungerichteten) Kantenliste.
pub(crate) fn peers_of(edges: &[(String, String)], id: &str) -> Vec<String> {
    let mut peers: Vec<String> = edges
        .iter()
        .filter_map(|(a, b)| match (a.as_str() == id, b.as_str() == id) {
            (true, false) => Some(b.clone()),
            (false, true) => Some(a.clone()),
            _ => None,
        })
        .collect();
    peers.sort();
    peers.dedup();
    peers
}
