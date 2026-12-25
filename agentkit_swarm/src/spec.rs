//! The specification of a swarm as the model (or the user) writes it: its
//! shape, its limits and the check that turns it into a valid build plan.
//! Building and running the swarm is [`crate::dynamic`].

use crate::completion::CompletionPolicy;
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
    /// How many levels of swarms a tree may have: 1 means that no member can
    /// start a swarm itself. At most [`HARD_MAX_DEPTH`].
    pub max_depth: usize,
    /// All agents one `swarm` call of the orchestrator may start, over all
    /// levels of its tree. Depth alone is no brake: six members per swarm and
    /// three levels would already be 258 agents.
    pub max_tree_agents: usize,
}

/// See [`SwarmLimits::max_depth`]; a higher value is lowered to this.
pub const HARD_MAX_DEPTH: usize = 3;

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
            max_depth: 2,
            max_tree_agents: 24,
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
    /// The completion rule; without it the topology decides (see [`rule`]).
    #[serde(default)]
    pub abschluss: Option<String>,
    /// The deciding member.
    #[serde(default)]
    pub entscheider: Option<String>,
    /// The shared board; without it on wherever nobody votes.
    #[serde(default)]
    pub brett: Option<bool>,
    /// A working copy of its own for each writing member.
    #[serde(default)]
    pub arbeitskopien: Option<bool>,
}

/// The preset behind `topologie`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    Mesh,
    Chain,
    Star,
    Tree,
    Pool,
}

/// Models fill in fields they do not need with an empty text.
fn given(field: &Option<String>) -> Option<&str> {
    field.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// ... and numbers with a 0, which asks for nothing.
fn above_zero<T: Default + PartialOrd>(field: Option<T>) -> Option<T> {
    field.filter(|n| *n > T::default())
}

pub(crate) fn shape_of(spec: &SwarmSpec) -> Result<Shape, String> {
    let name = given(&spec.topologie).unwrap_or("mesh");
    Ok(match name.to_lowercase().as_str() {
        "mesh" | "vollvermascht" => Shape::Mesh,
        "kette" => Shape::Chain,
        "stern" => Shape::Star,
        "baum" => Shape::Tree,
        "pool" => Shape::Pool,
        // The pairs say it all then; the name was never read.
        _ if !spec.verbindungen.is_empty() => Shape::Mesh,
        other => {
            return Err(format!(
                "unbekannte 'topologie' '{other}' — erlaubt: mesh, kette, stern, baum, pool (oder \
                 'verbindungen' als Paar-Liste)"
            ))
        }
    })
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
    /// What the neighbours read about this member in `swarm_peers`.
    #[serde(default)]
    pub beschreibung: Option<String>,
    /// This member's part of the task, in its prompt.
    #[serde(default)]
    pub aufgabe: Option<String>,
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
    let mut out = Vec::new();
    match shape_of(spec)? {
        Shape::Mesh | Shape::Pool => {
            for (i, a) in ids.iter().enumerate() {
                for b in &ids[i + 1..] {
                    out.push((a.clone(), b.clone()));
                }
            }
        }
        Shape::Chain => {
            for pair in ids.windows(2) {
                out.push((pair[0].clone(), pair[1].clone()));
            }
        }
        Shape::Star => {
            for b in &ids[1..] {
                out.push((ids[0].clone(), b.clone()));
            }
        }
        // Each member has a part of its own; the caller combines them.
        Shape::Tree => {}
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
                        "charakter": {"type": "string", "description": "Urteilsstil dieses Mitglieds, UNABHÄNGIG von seiner Rolle: was es gewichtet, wie hartnäckig es nachbohrt, wann ihm etwas reicht. Gib den Mitgliedern DEUTLICH VERSCHIEDENE Charaktere — etwa vorsichtig-risikoscheu vs. pragmatisch, detailversessen vs. Überblick, fordernd-widersprechend vs. konsensorientiert, kurzfristig lauffähig vs. langfristig wartbar. Gleichartige Charaktere heben sich gegenseitig auf: der Sinn ist Reibung, nicht Schmuck. Der Belegmaßstab bleibt für alle gleich — der Charakter ändert die Gewichtung, nicht die Sorgfalt."},
                        "aufgabe": {"type": "string", "description": "This member's own part of 'auftrag'. Always set it in a 'baum': without it every member does the whole task."},
                        "beschreibung": {"type": "string", "description": "One line for the neighbours: what this member does, e.g. 'Checks invoices for VAT errors'. Default: the description of its 'rolle'. Set it if the ID does not say it."},
                        "skills": {"type": "boolean", "description": "Skills-Werkzeuge dazugeben (nur wirksam, wenn das Frontend Skills konfiguriert hat)."}
                    },
                    "required": ["id"]
                }
            },
            "topologie": {
                "type": "string",
                "enum": ["mesh", "kette", "stern", "baum", "pool"],
                "description": "The shape, chosen by the problem. mesh (default) = everyone talks to everyone and votes: debate, review, decisions. kette = in order, the last member submits the result: fixed steps. stern = the first member talks to all others and submits: a coordinator with specialists. baum = members work independently on their own part ('aufgabe'); YOU get all parts and combine them: large problems. pool = the first member posts tasks on the board, the others work through them, then it submits: many independent tasks."
            },
            "abschluss": {
                "type": "string",
                "enum": ["abstimmung", "entscheider", "sammeln"],
                "description": "When the swarm is done. Normally leave it out, the topology decides. abstimmung = a proposal needs approvals; entscheider = one member submits the result; sammeln = every member delivers its part (only without connections, i.e. 'baum')."
            },
            "entscheider": {"type": "string", "description": "ID of the member that submits the result (default: last of a kette, first of a stern or pool)."},
            "brett": {"type": "boolean", "description": "A shared board for tasks, findings and questions. Default: on, except where members vote."},
            "arbeitskopien": {"type": "boolean", "description": "For baum and pool in a Git repository: every WRITING member works in a copy of its own; the changes are merged at the end and conflicts are reported. Use it when several members write files."},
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
    pub max_messages: usize,
    pub max_runtime_s: Option<u64>,
    pub policy: CompletionPolicy,
    pub shape: Shape,
    pub board: bool,
}

impl Geprueft {
    /// Puts `prefix` before every ID: members of a nested swarm need IDs of
    /// their own next to those of the swarms around them.
    pub fn with_prefix(mut self, prefix: &str) -> Self {
        let named = |id: &mut String| id.insert_str(0, prefix);
        self.ids.iter_mut().for_each(named);
        self.edges.iter_mut().for_each(|(a, b)| {
            named(a);
            named(b);
        });
        named(&mut self.start_agent);
        if let CompletionPolicy::Decider { agent } = &mut self.policy {
            named(agent);
        }
        self
    }
}

/// What the user prescribes for every swarm of the orchestrator
/// (`--swarm-spec FILE`): any part of a specification. It wins over what the
/// model writes; swarms inside a tree are not affected.
#[derive(Clone, Debug, PartialEq)]
pub struct SwarmPreset(serde_json::Map<String, Value>);

impl SwarmPreset {
    /// Reads a JSON object with the keys of the `swarm` tool. Errors are
    /// texts for the user.
    pub fn parse(text: &str, limits: &SwarmLimits) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
        let Value::Object(mut map) = value else {
            return Err("not a JSON object".to_string());
        };
        let schema = schema();
        let known = |schema: &Value, keys: &serde_json::Map<String, Value>| match keys
            .keys()
            .find(|k| schema["properties"].get(k).is_none())
        {
            Some(key) => Err(format!("unknown key '{key}'")),
            None => Ok(()),
        };
        known(&schema, &map)?;
        // Nothing in an optional field is no prescription.
        map.retain(|key, value| {
            let nothing = *value == json!([]) || *value == json!(0);
            let blank = value.as_str().is_some_and(|s| s.trim().is_empty());
            key == "auftrag" || key == "agenten" || !(nothing || blank)
        });
        for agent in map
            .get("agenten")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(agent) = agent.as_object() {
                known(&schema["properties"]["agenten"]["items"], agent)?;
            }
        }
        // Check it like a call, with placeholders for what the model adds.
        let mut call = map.clone();
        call.entry("auftrag").or_insert(json!("x"));
        let own_members = map.contains_key("agenten");
        if !own_members {
            let mut named: Vec<Value> = Vec::new();
            let pairs = map.get("verbindungen").and_then(Value::as_array);
            let ids = ["start_agent", "entscheider"]
                .iter()
                .filter_map(|key| map.get(*key))
                .chain(
                    pairs
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_array)
                        .flatten(),
                );
            // Prescribed pairs name every member.
            let more = match pairs {
                None => vec![json!("member-1"), json!("member-2")],
                Some(_) => vec![],
            };
            for id in ids.chain(&more) {
                let member = json!({ "id": id });
                if !named.contains(&member) && named.len() < limits.max_agents {
                    named.push(member);
                }
            }
            call.insert("agenten".into(), json!(named));
        }
        let mut spec: SwarmSpec =
            serde_json::from_value(Value::Object(call)).map_err(|e| e.to_string())?;
        if spec.agenten.len() > limits.max_tree_agents {
            return Err(format!(
                "{} members exceed the limit of {} agents",
                spec.agenten.len(),
                limits.max_tree_agents
            ));
        }
        let mut checked = pruefe(&spec, limits).map(|_| ());
        // Without a shape the model chooses one, so it is enough that one fits.
        if spec.verbindungen.is_empty() && given(&spec.topologie).is_none() {
            for shape in ["kette", "stern", "baum", "pool"] {
                spec.topologie = Some(shape.to_string());
                checked = checked.or_else(|e| pruefe(&spec, limits).map(|_| ()).map_err(|_| e));
            }
        }
        checked.map(|()| SwarmPreset(map))
    }

    /// Keys the model may not set: the prescribed ones, and with one way to
    /// describe the connections also the other one.
    fn fixed(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        if self.0.contains_key("topologie") {
            keys.push("verbindungen");
        } else if self.0.contains_key("verbindungen") {
            keys.push("topologie");
        }
        keys
    }

    pub(crate) fn apply(&self, args: &mut Value) {
        if let Some(args) = args.as_object_mut() {
            for key in self.fixed() {
                args.remove(key);
            }
            args.extend(self.0.clone());
        }
    }

    /// The tool's schema without what is prescribed.
    pub(crate) fn schema(&self) -> Value {
        let mut schema = schema();
        for key in self.fixed() {
            schema["properties"].as_object_mut().unwrap().remove(key);
            schema["required"]
                .as_array_mut()
                .unwrap()
                .retain(|k| k != key);
        }
        schema
    }

    pub(crate) fn describe(&self) -> String {
        Value::Object(self.0.clone()).to_string()
    }
}

/// The completion rule: an explicit one wins, else the topology has a default.
/// A number of approvals asks for a vote, as it always did.
fn rule(
    spec: &SwarmSpec,
    shape: Shape,
    ids: &[String],
    edges: &[(String, String)],
) -> Result<CompletionPolicy, String> {
    let explicit_edges = !spec.verbindungen.is_empty();
    let approvals = above_zero(spec.erforderliche_zustimmungen);
    let wants_vote = approvals.is_some();
    let decider = given(&spec.entscheider);
    let name = match given(&spec.abschluss) {
        Some(name) => name,
        None if wants_vote => "abstimmung",
        None if decider.is_some() => "entscheider",
        None if explicit_edges => "abstimmung",
        None => match shape {
            Shape::Mesh => "abstimmung",
            Shape::Chain | Shape::Star | Shape::Pool => "entscheider",
            Shape::Tree => "sammeln",
        },
    };
    if explicit_edges && matches!(shape, Shape::Tree | Shape::Pool) {
        return Err("'baum' and 'pool' have fixed connections — leave out 'verbindungen'".into());
    }
    if wants_vote && name != "abstimmung" {
        return Err("'erforderliche_zustimmungen' only fits the rule 'abstimmung'".into());
    }
    if decider.is_some() && name != "entscheider" {
        return Err("'entscheider' only fits the rule 'entscheider'".into());
    }
    if (shape == Shape::Tree && name != "sammeln")
        || (shape == Shape::Pool && name != "entscheider")
    {
        return Err(format!(
            "the rule '{name}' does not fit this topology: 'baum' ends with 'sammeln', 'pool' \
             with 'entscheider'"
        ));
    }
    match name {
        "abstimmung" => Ok(CompletionPolicy::Consensus {
            required_approvals: quorum(approvals, ids, edges),
        }),
        "entscheider" => {
            let default = if shape == Shape::Chain && !explicit_edges {
                ids.last()
            } else {
                ids.first()
            };
            let agent = match decider {
                Some(id) => ids
                    .iter()
                    .find(|i| *i == id)
                    .ok_or_else(|| format!("unknown 'entscheider' '{id}'"))?,
                None => default.expect("checked: at least one member"),
            };
            if let Some(id) = ids.iter().find(|id| next_hop(edges, id, agent).is_none()) {
                return Err(format!(
                    "'{id}' has no connection to '{agent}', who submits the result"
                ));
            }
            Ok(CompletionPolicy::Decider {
                agent: agent.clone(),
            })
        }
        "sammeln" if edges.is_empty() => Ok(CompletionPolicy::Collect),
        "sammeln" => {
            Err("'sammeln' needs members without connections — use the topology 'baum'".into())
        }
        other => Err(format!(
            "unknown 'abschluss' '{other}' — allowed: abstimmung, entscheider, sammeln"
        )),
    }
}

/// The neighbour of `from` on a shortest path to `to`; `from` itself if it is
/// `to` already, `None` without a path.
pub(crate) fn next_hop(edges: &[(String, String)], from: &str, to: &str) -> Option<String> {
    // Breadth-first from the target, so the first hit next to `from` is the
    // next step.
    let mut reached = vec![to.to_string()];
    let mut i = 0;
    while i < reached.len() {
        let current = reached[i].clone();
        if from == to || peers_of(edges, from).contains(&current) {
            return Some(current);
        }
        for peer in peers_of(edges, &current) {
            if !reached.contains(&peer) {
                reached.push(peer);
            }
        }
        i += 1;
    }
    None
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
    if shape_of(spec) == Ok(Shape::Tree) {
        // `/` separates the levels in the IDs of a tree (`parent/child`).
        if let Some(id) = ids.iter().find(|id| id.contains('/')) {
            return Err(format!("the ID '{id}' must not contain '/' in a 'baum'"));
        }
    }
    let start_agent = match given(&spec.start_agent) {
        Some(s) if !ids.iter().any(|id| id == s) => {
            return Err(format!("unbekannter 'start_agent' '{s}'."))
        }
        Some(s) => s.to_string(),
        None => ids[0].clone(),
    };

    let edges = resolve_edges(spec, &ids)?;
    let shape = shape_of(spec)?;
    let policy = rule(spec, shape, &ids, &edges)?;
    if policy == CompletionPolicy::Collect && given(&spec.start_agent).is_some() {
        return Err("every member starts at once here — leave out 'start_agent'".to_string());
    }
    if shape == Shape::Pool && spec.brett == Some(false) {
        return Err("a 'pool' works through the board — leave out 'brett'".to_string());
    }
    if spec.arbeitskopien == Some(true) && !matches!(shape, Shape::Tree | Shape::Pool) {
        return Err(
            "'arbeitskopien' only fits 'baum' and 'pool': elsewhere the members build on each \
             other's files, which they would not see"
                .to_string(),
        );
    }

    Ok(Geprueft {
        auftrag,
        // Nobody to share with alone; a vote stays as lean as it was.
        board: spec.brett.unwrap_or(!policy.is_vote() && ids.len() > 1),
        policy,
        shape,
        // Default aus der Mitgliederzahl, gedeckelt auf die harte Obergrenze.
        max_messages: above_zero(spec.max_nachrichten)
            .unwrap_or(ids.len() * MESSAGES_PER_AGENT)
            .clamp(1, limits.max_messages),
        edges,
        ids,
        start_agent,
        // Ohne Angabe KEINE Laufzeitgrenze (siehe `SwarmLimits::max_runtime_s`).
        max_runtime_s: match (above_zero(spec.max_laufzeit_s), limits.max_runtime_s) {
            (Some(s), Some(deckel)) => Some(s.clamp(1, deckel)),
            (Some(s), None) => Some(s),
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
        // Neighbours, not pairs: the model may list a connection in both directions.
        .map(|id| peers_of(edges, id).len())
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
