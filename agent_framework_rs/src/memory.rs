//! Memory — Kurzzeit (die Konversation) und Langzeit (über Sessions hinweg).
//!
//! - [`ShortTermMemory`]: die `messages`-Liste = das Arbeitsgedächtnis. Misst Tokens,
//!   kürzt (truncation) und fasst alte Historie zusammen (compaction).
//! - [`LongTermMemory`]: ein dateibasierter Notizspeicher (JSONL), der Sessions
//!   überdauert. Bewusst ohne Embeddings: Abruf per Stichwort-Overlap. Wird dem
//!   Agenten als Tools `remember` / `recall` angeboten.

use crate::llm::Llm;
use crate::tools::ToolRegistry;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Grobe Token-Schätzung (Zeichen/4) — entspricht Pythons Fallback ohne tiktoken.
/// Bewusst dieselbe Heuristik wie der Python-Port, damit Benchmarks vergleichbar sind.
pub fn count_tokens_text(text: &str) -> usize {
    text.chars().count() / 4
}

/// Kürzt riesige Tool-Outputs, statt sie ungefiltert anzuhängen (limit in Zeichen).
pub fn truncate(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{kept}\n…[{} Zeichen gekürzt]", total - limit)
}

/// Kürzt auf `limit` Zeichen, behält aber Anfang UND Ende und vermerkt die Lücke.
///
/// Für Tool-Ergebnisse statt [`truncate`]: bei Test-, Compiler- und
/// Build-Ausgaben steht das Entscheidende — der Fehler, das „3 failed" — am
/// ENDE. Ein Schnitt, der nur den Anfang behält, warf genau das weg. Das Ende
/// bekommt deshalb zwei Drittel des Platzes.
pub fn kuerze_mitte(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    let kopf_n = limit / 3;
    let kopf: String = text.chars().take(kopf_n).collect();
    let ende: String = text.chars().skip(total - (limit - kopf_n)).collect();
    format!("{kopf}\n…[{} Zeichen ausgelassen]…\n{ende}", total - limit)
}

/// Obergrenze (Zeichen), auf die Tool-Ergebnisse vor dem Anhängen an die Historie
/// gekürzt werden. Großzügig gewählt, damit ein Coding-Agent ganze Dateien, `grep`-
/// und `tree`-Ausgaben sieht (statt nach ~500 Tokens abzubrechen).
pub const TRUNCATE_LIMIT: usize = 16000;

/// Copy of a tool call for the history, with oversized `arguments` shortened
/// and malformed ones made valid.
///
/// Only tool results were capped before, so one huge `write_file` call stayed
/// in the history in full for the rest of the run. The call that is executed
/// is not touched, only the copy that is stored. The result stays valid JSON,
/// because providers reject history entries with broken arguments: a string
/// value over [`TRUNCATE_LIMIT`] characters is cut with [`kuerze_mitte`];
/// malformed arguments and large collections that still exceed twice this
/// limit are wrapped as `{"truncated_arguments": "…"}`.
pub(crate) fn kuerze_tool_call(tc: &Value) -> Value {
    let Some(args) = tc["function"]["arguments"].as_str() else {
        return tc.clone();
    };
    // No arguments at all, as some models call a tool without parameters.
    if args.trim().is_empty() {
        let mut kopie = tc.clone();
        kopie["function"]["arguments"] = json!("{}");
        return kopie;
    }
    let parsed = serde_json::from_str::<Value>(args).ok();
    if parsed.is_some() && args.chars().count() <= TRUNCATE_LIMIT {
        return tc.clone();
    }
    let kurz = parsed
        .map(|mut v| {
            kuerze_strings(&mut v);
            v.to_string()
        })
        // Leave room for field names and metadata alongside a clipped file.
        // Many small entries can still overflow without a per-call bound.
        .filter(|s| s.chars().count() <= 2 * TRUNCATE_LIMIT)
        .unwrap_or_else(|| {
            // A control character can grow to six characters when JSON-escaped.
            let excerpt = kuerze_mitte(args, TRUNCATE_LIMIT / 4);
            json!({ "truncated_arguments": excerpt }).to_string()
        });
    let mut kopie = tc.clone();
    kopie["function"]["arguments"] = Value::String(kurz);
    kopie
}

/// Cuts every string value in `v` to [`TRUNCATE_LIMIT`] characters.
fn kuerze_strings(v: &mut Value) {
    match v {
        Value::String(s) => *s = kuerze_mitte(s, TRUNCATE_LIMIT),
        Value::Array(a) => a.iter_mut().for_each(kuerze_strings),
        Value::Object(o) => o.values_mut().for_each(kuerze_strings),
        _ => {}
    }
}

/// Anfang der Notiz, die eine Kompaktierung hinterlässt — zugleich das
/// Erkennungszeichen, an dem die nächste Kompaktierung sie wiederfindet.
const COMPACT_NOTE: &str = "Bisheriger Verlauf (komprimiert):\n";

/// Whether `m` is the system prompt of the agent, and not the summary a
/// compaction leaves, which is a `system` message too.
pub(crate) fn is_system_prompt(m: &Value) -> bool {
    role(m) == "system" && !content(m).starts_with(COMPACT_NOTE)
}

/// Auftrag an das Modell beim Verdichten.
///
/// Feste Abschnitte statt „3-5 Stichpunkte": nach der Kompaktierung arbeitet
/// der Agent NUR mit dieser Notiz weiter. Was sie nicht enthält — welche
/// Dateien schon geändert sind, welcher Ansatz schon gescheitert ist —, das
/// macht er noch einmal.
pub(crate) const COMPACT_PROMPT: &str = "Fasse den folgenden Verlauf eines Agenten so zusammen, \
dass er seine Arbeit OHNE den Originalverlauf fortsetzen kann. Enthält der Verlauf \
eine frühere Zusammenfassung, nimm ihren Inhalt vollständig mit auf — sie wird durch \
deine ersetzt. Gliedere in diese Abschnitte (knappe Stichpunkte, Fakten aber \
vollständig; leere Abschnitte weglassen):\n\
ZIEL: der Auftrag in einem Satz.\n\
ERLEDIGT: was getan wurde.\n\
GEÄNDERTE DATEIEN: Pfad — was geändert wurde.\n\
ERKENNTNISSE: Fakten, die weiter gebraucht werden (Ursachen, Fundstellen mit \
Pfad:Zeile, Befehle, die funktionieren).\n\
FEHLVERSUCHE: was nicht funktioniert hat und warum — damit es nicht wiederholt wird.\n\
PLAN: der letzte Stand von update_plan mit Status, falls vorhanden.\n\
OFFEN: was als Nächstes zu tun ist.";

/// Höchstens so viele Zeichen EINER Nachricht gehen in den Digest. Ohne
/// Grenze wäre der Zusammenfassungs-Call so groß wie der Kontext, den er
/// verkleinern soll; die Fakten stehen fast immer am Anfang oder Ende.
const DIGEST_MSG_LIMIT: usize = 3000;

/// Höchstens so viele Zeichen der Argumente EINES Tool-Aufrufs im Digest —
/// genug für Pfade, Befehle und einen Plan, nicht für ganze Dateiinhalte.
const DIGEST_ARGS_LIMIT: usize = 1000;

/// Der zu verdichtende Verlauf als lesbarer Text für den Zusammenfassungs-Call.
///
/// Mit den Tool-Aufrufen: vorher gingen nur `role` und `content` hinein, und ein
/// Assistant-Zug, der nur aus Tool-Aufrufen bestand, war leer — die
/// Zusammenfassung erfuhr nie, WELCHE Dateien geschrieben und welche Befehle
/// ausgeführt wurden.
fn digest(messages: &[Value]) -> String {
    let mut out = String::new();
    for m in messages {
        // An earlier summary goes in complete: this one replaces it.
        let text = if role(m) == "system" && !is_system_prompt(m) {
            content(m).to_string()
        } else {
            kuerze_mitte(content(m), DIGEST_MSG_LIMIT)
        };
        let label = match role(m) {
            "system" => "frühere Zusammenfassung",
            r => r,
        };
        out.push_str(&format!("[{label}] {text}\n"));
        for tc in m
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = tc["function"]["name"].as_str().unwrap_or("?");
            let args = tc["function"]["arguments"].as_str().unwrap_or("");
            out.push_str(&format!(
                "  -> {name} {}\n",
                kuerze_mitte(args, DIGEST_ARGS_LIMIT)
            ));
        }
    }
    out
}

/// Die Message-Historie + Context-Engineering darauf.
pub struct ShortTermMemory {
    pub messages: Vec<Value>,
}

impl ShortTermMemory {
    pub fn new(system: Option<&str>) -> Self {
        let mut messages = Vec::new();
        if let Some(s) = system {
            if !s.is_empty() {
                messages.push(json!({"role": "system", "content": s}));
            }
        }
        ShortTermMemory { messages }
    }

    pub fn add(&mut self, message: Value) {
        self.messages.push(message);
    }

    pub fn add_user(&mut self, content: &str) {
        self.messages
            .push(json!({"role": "user", "content": content}));
    }

    pub fn tokens(&self) -> usize {
        self.messages
            .iter()
            .map(|m| {
                let content = count_tokens_text(content(m));
                // Auch tool_calls-Argumente zählen — bei einem Coding-Agenten (große
                // write_file/edit_file-Argumente) sonst ein erheblicher Blindfleck.
                let calls = m
                    .get("tool_calls")
                    .map(|tc| count_tokens_text(&tc.to_string()))
                    .unwrap_or(0);
                content + calls
            })
            .sum()
    }

    /// Schreibt den kompletten Verlauf als JSON-Datei (Session-Persistenz). Zusammen
    /// mit [`ShortTermMemory::load`] überlebt eine Sitzung damit Prozess-Neustarts
    /// (CLI: `--session FILE`).
    pub fn save(&self, path: &str) -> Result<(), String> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let json = serde_json::to_string_pretty(&self.messages).map_err(|e| e.to_string())?;
        // Atomar: ein Abbruch mitten im Schreiben darf keine halbe Datei
        // hinterlassen — `load` wiese sie ab, und die Sitzung wäre verloren.
        crate::config::write_atomic(std::path::Path::new(path), &json).map_err(|e| e.to_string())
    }

    /// Lädt einen mit [`ShortTermMemory::save`] gespeicherten Verlauf. Eine fehlende
    /// Datei ist KEIN Fehler (frische Session); eine kaputte Datei schon.
    pub fn load(path: &str) -> Result<Self, String> {
        if !std::path::Path::new(path).exists() {
            return Ok(ShortTermMemory::new(None));
        }
        let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut messages: Vec<Value> = serde_json::from_str(&content)
            .map_err(|e| format!("Session-Datei {path} ist kein gültiges JSON: {e}"))?;
        repair_call_ids(&mut messages);
        // Sitzungen, die ein früherer Abbruch mit offenen Tool-Aufrufen
        // gespeichert hat, lehnte der Provider sonst bei JEDER Folgeanfrage ab.
        close_open_tool_calls(&mut messages);
        Ok(ShortTermMemory { messages })
    }

    /// Fasst alte Nachrichten zu einer kurzen Notiz zusammen; behält die letzten
    /// paar im Original. System-Nachricht bleibt erhalten. Achtet darauf, dass der
    /// behaltene Schwanz nicht mit verwaisten `tool`-Nachrichten beginnt (würde das
    /// tool_call/tool-Pairing brechen). Gibt `true` zurück, wenn komprimiert wurde.
    pub fn compact(&mut self, llm: &dyn Llm, keep_last: usize) -> bool {
        self.compact_with_hint(llm, keep_last, None)
    }

    /// Wie [`ShortTermMemory::compact`], aber mit einem Hinweis, worauf die
    /// Zusammenfassung achten soll („behalte die API-Details"). Für `/compact
    /// <hinweis>`: automatisch kompaktiert der Loop ohne Hinweis, von Hand
    /// weiß der Mensch oft, was gleich noch gebraucht wird.
    pub fn compact_with_hint(
        &mut self,
        llm: &dyn Llm,
        keep_last: usize,
        hint: Option<&str>,
    ) -> bool {
        self.compact_keeping_task(llm, keep_last, hint, None)
    }

    /// Die Kompaktierung selbst. `task` ist der Auftrag des laufenden Laufs:
    /// liegt er im verdichteten Teil, bleibt er WÖRTLICH erhalten. Ein Auftrag,
    /// der nur noch als Stichpunkt existiert, verliert genau die Details
    /// (Dateinamen, Randbedingungen), an denen ein langer Lauf später gemessen
    /// wird.
    ///
    /// Scheitert der Zusammenfassungs-Call (oder liefert er nichts), bleibt der
    /// Verlauf unverändert und es gibt `false`. Vorher wurde er trotzdem durch
    /// eine LEERE Notiz ersetzt — ein 429 im falschen Moment löschte alles bis
    /// auf die letzten Nachrichten.
    pub fn compact_keeping_task(
        &mut self,
        llm: &dyn Llm,
        keep_last: usize,
        hint: Option<&str>,
        task: Option<&str>,
    ) -> bool {
        // Nur die erste Nachricht kann der echte System-Prompt sein. Frühere
        // Notizen sind ebenfalls `system`, gehören aber in den Digest: vorher
        // fielen sie bei der ZWEITEN Kompaktierung ersatzlos weg, und der Agent
        // wusste nichts mehr über die Zeit vor der ersten.
        let hat_system = self.messages.first().is_some_and(is_system_prompt);
        let (system, body) = self.messages.split_at(usize::from(hat_system));
        if body.len() <= keep_last {
            return false;
        }

        let split = body.len() - keep_last;
        let mut head: Vec<Value> = body[..split].to_vec();
        let mut tail: Vec<Value> = body[split..].to_vec();
        while !tail.is_empty() && role(&tail[0]) == "tool" {
            head.push(tail.remove(0));
        }
        if head.is_empty() {
            return false;
        }

        let fokus = match hint.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => format!("\nAchte dabei besonders auf: {h}."),
            None => String::new(),
        };
        let prompt = format!("{COMPACT_PROMPT}{fokus}\n\nVerlauf:\n{}", digest(&head));
        let summary = match llm.complete(&[json!({"role": "user", "content": prompt})], None) {
            Ok(m) => m.content.unwrap_or_default(),
            Err(_) => return false,
        };
        if summary.trim().is_empty() {
            return false;
        }

        let pinned = task.and_then(|t| {
            head.iter()
                .find(|m| role(m) == "user" && content(m) == t)
                .cloned()
        });
        let mut rebuilt = system.to_vec();
        rebuilt.push(json!({
            "role": "system",
            "content": format!("{COMPACT_NOTE}{summary}"),
        }));
        rebuilt.extend(pinned);
        rebuilt.extend(tail);
        self.messages = rebuilt;
        true
    }

    /// How many messages at the end the model has not seen yet: all after its
    /// last answer, with that answer if it called tools. `None` = no answer yet.
    pub(crate) fn unseen(&self) -> Option<usize> {
        let answer = self.messages.iter().rposition(|m| role(m) == "assistant")?;
        let first = self.last_step().unwrap_or(answer + 1);
        Some(self.messages.len() - first)
    }

    /// Where the last step begins if it called tools: at the answer with the
    /// calls.
    pub(crate) fn last_step(&self) -> Option<usize> {
        let answer = self.messages.iter().rposition(|m| role(m) == "assistant")?;
        self.messages[answer].get("tool_calls").map(|_| answer)
    }

    /// Shortens the results of the last step to about half of `tokens`
    /// together, for a model that refused them as too big; the other half is for
    /// the rest of the request. `false` = they are not bigger.
    pub(crate) fn shorten_last_results(&mut self, tokens: usize) -> bool {
        let Some(step) = self.last_step() else {
            return false;
        };
        let results = &mut self.messages[step + 1..];
        let count = results.iter().filter(|m| role(m) == "tool").count();
        let limit = tokens.saturating_mul(2) / count.max(1);
        let mut shortened = false;
        for message in results {
            if role(message) == "tool" && content(message).chars().count() > limit {
                message["content"] = json!(kuerze_mitte(content(message), limit));
                shortened = true;
            }
        }
        shortened
    }

    /// Die Indizes der User-Nachrichten — die Zug-Grenzen des Gesprächs. Der
    /// System-Prompt zählt nicht mit. `turn_starts()[0]` ist der erste Zug.
    pub fn turn_starts(&self) -> Vec<usize> {
        self.messages
            .iter()
            .enumerate()
            .filter(|(_, m)| role(m) == "user")
            .map(|(i, _)| i)
            .collect()
    }

    /// Schneidet den Verlauf **vor** Zug `turn` ab (1-basiert): dieser Zug und
    /// alles danach fällt weg, der Zustand davor bleibt. Damit lässt sich ein
    /// missglückter Zug neu stellen (`/rewind`) oder ein Seitenast beginnen
    /// (`/fork`). Gibt die Zahl der entfernten Nachrichten zurück; `None`, wenn
    /// es den Zug nicht gibt.
    pub fn rewind_to_turn(&mut self, turn: usize) -> Option<usize> {
        let cut = *self.turn_starts().get(turn.checked_sub(1)?)?;
        let removed = self.messages.len() - cut;
        self.messages.truncate(cut);
        Some(removed)
    }
}

/// Ergebnis eines Tool-Aufrufs, der wegen eines Abbruchs nie lief — derselbe
/// Text, mit dem ctxman offene Aufrufe schließt (`context.rs`).
pub const ABGEBROCHEN_ERGEBNIS: &str = "(abgebrochen — kein Ergebnis geliefert)";

/// Sind die Argumente dieses Tool-Aufrufs vollständig angekommen (gültiges JSON)?
/// Ein mitten im Stream abgebrochener Aufruf endet mitten in den Argumenten.
pub(crate) fn tool_call_complete(tc: &Value) -> bool {
    let args = tc["function"]["arguments"].as_str().unwrap_or("");
    serde_json::from_str::<Value>(args).is_ok()
}

/// Schließt Tool-Aufrufe ohne Ergebnis: auf jede Assistant-Nachricht mit
/// `tool_calls` müssen deren `tool`-Ergebnisse folgen, sonst lehnt der Provider
/// den ganzen Verlauf ab (HTTP 400). Unvollständige Aufrufe (abgeschnittene
/// Argumente) fallen weg, vollständige bekommen [`ABGEBROCHEN_ERGEBNIS`]. Der
/// Text der Antwort bleibt in jedem Fall stehen.
fn close_open_tool_calls(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i < messages.len() {
        let Some(calls) = messages[i].get("tool_calls").and_then(Value::as_array) else {
            i += 1;
            continue;
        };
        let mut ende = i + 1;
        while ende < messages.len() && role(&messages[ende]) == "tool" {
            ende += 1;
        }
        let beantwortet = |tc: &Value| {
            messages[i + 1..ende]
                .iter()
                .any(|m| m["tool_call_id"] == tc["id"])
        };
        let behalten: Vec<Value> = calls
            .iter()
            .filter(|tc| beantwortet(tc) || tool_call_complete(tc))
            // An older version stored malformed arguments as they came.
            .map(|tc| match tool_call_complete(tc) {
                true => tc.clone(),
                false => kuerze_tool_call(tc),
            })
            .collect();
        let offen: Vec<Value> = behalten
            .iter()
            .filter(|tc| !beantwortet(tc))
            .map(|tc| {
                json!({"role": "tool", "tool_call_id": tc["id"], "content": ABGEBROCHEN_ERGEBNIS})
            })
            .collect();
        if behalten.is_empty() {
            if let Some(m) = messages[i].as_object_mut() {
                m.remove("tool_calls");
            }
        } else {
            messages[i]["tool_calls"] = Value::Array(behalten);
        }
        i = ende + offen.len();
        messages.splice(ende..ende, offen);
    }
}

/// The IDs of all tool calls in `messages`.
pub(crate) fn call_ids(messages: &[Value]) -> HashSet<String> {
    messages
        .iter()
        .filter_map(|m| m.get("tool_calls")?.as_array())
        .flatten()
        .filter_map(|call| call["id"].as_str().map(str::to_string))
        .collect()
}

/// Gives every call an ID that is not in `used`, and adds it there. Some servers
/// send none or repeat them in later steps; results are paired by ID, so a
/// result would end up at the wrong call.
pub(crate) fn unique_call_ids(calls: &mut [Value], used: &mut HashSet<String>) {
    for call in calls {
        let id = call["id"].as_str().unwrap_or("").to_string();
        if !id.is_empty() && used.insert(id) {
            continue;
        }
        let id = (used.len()..)
            .map(|n| format!("call_{n}"))
            .find(|id| !used.contains(id))
            .expect("there is always another number");
        call["id"] = json!(id);
        used.insert(id);
    }
}

/// [`unique_call_ids`] for a session saved without it. The results of an answer
/// follow it, those of calls with the same ID in the order of the calls.
fn repair_call_ids(messages: &mut [Value]) {
    let mut used = HashSet::new();
    let id_of = |v: &Value| v.as_str().unwrap_or("").to_string();
    for at in 0..messages.len() {
        let (answer, results) = messages[at..].split_first_mut().expect("at < len");
        let Some(calls) = answer.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        let old: Vec<String> = calls.iter().map(|call| id_of(&call["id"])).collect();
        unique_call_ids(calls, &mut used);
        let mut open: Vec<_> = old.into_iter().zip(calls.iter()).collect();
        for result in results.iter_mut().take_while(|m| role(m) == "tool") {
            let id = id_of(&result["tool_call_id"]);
            if let Some(i) = open.iter().position(|(old, _)| *old == id) {
                result["tool_call_id"] = open.remove(i).1["id"].clone();
            }
        }
    }
}

/// Die Rolle einer Message (`system`/`user`/`assistant`/`tool`), leer wenn sie fehlt.
pub fn role(m: &Value) -> &str {
    m.get("role").and_then(Value::as_str).unwrap_or("")
}

/// Der Textinhalt einer Message, leer wenn er fehlt oder kein String ist.
pub fn content(m: &Value) -> &str {
    m.get("content").and_then(Value::as_str).unwrap_or("")
}

/// Auf eine Zeile normalisieren und auf `max` Zeichen kürzen (mit `…`).
/// Für einzeilige Anzeigen: Tool-Argumente im Export, Tool-Trace im TUI.
pub fn one_line(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if flat.chars().count() > max {
        format!("{}…", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct MemoryItem {
    text: String,
    #[serde(default)]
    tags: Vec<String>,
}

/// Persistentes Langzeitgedächtnis (JSONL-Datei) mit Stichwort-Abruf.
///
/// `Clone` über einen geteilten `Arc<Mutex<…>>`-Kern, damit die als Tools
/// registrierten Closures denselben Speicher sehen wie das `LongTermMemory`-Handle.
#[derive(Clone)]
pub struct LongTermMemory {
    path: PathBuf,
    items: Arc<Mutex<Vec<MemoryItem>>>,
}

/// Appends one item to a memory file. A line that a full disk has cut off is
/// lost, but must not take the next one with it.
fn append_item(path: &std::path::Path, item: &MemoryItem) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(item)? + "\n";
    let mut options = crate::config::private_options();
    let mut file = options.create(true).read(true).append(true).open(path)?;
    if file.seek(SeekFrom::End(0))? > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            line.insert(0, '\n');
        }
    }
    file.write_all(line.as_bytes())
}

/// [`append_item`] for a promoted fact, in the format of [`LongTermMemory`].
#[cfg(feature = "ctxman")]
pub(crate) fn append_fact(path: &std::path::Path, fact: &str, kind: &str) -> std::io::Result<()> {
    let item = MemoryItem {
        text: fact.to_string(),
        tags: vec!["ctxman".to_string(), kind.to_lowercase()],
    };
    append_item(path, &item)
}

impl LongTermMemory {
    pub fn new(path: &str) -> Self {
        let path = PathBuf::from(path);
        let mut items = Vec::new();
        if let Ok(content) = std::fs::read(&path) {
            // One damaged line must not cost the others.
            for line in String::from_utf8_lossy(&content).lines() {
                let line = line.trim();
                if !line.is_empty() {
                    if let Ok(item) = serde_json::from_str::<MemoryItem>(line) {
                        items.push(item);
                    }
                }
            }
        }
        LongTermMemory {
            path,
            items: Arc::new(Mutex::new(items)),
        }
    }

    pub fn len(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Remembers `text` for this instance and in the file. The answer is for the
    /// model: `ERROR: …` when the file could not be written.
    pub fn remember(&self, text: &str, tags: Vec<String>) -> String {
        let item = MemoryItem {
            text: text.to_string(),
            tags: tags.iter().map(|t| t.to_lowercase()).collect(),
        };
        let written = append_item(&self.path, &item);
        self.items.lock().unwrap().push(item);
        match written {
            Ok(()) => "gespeichert.".to_string(),
            Err(e) => format!(
                "ERROR: remembered for this session only, the memory file cannot be written: {e}"
            ),
        }
    }

    pub fn recall(&self, query: &str, k: usize) -> String {
        use std::collections::HashSet;
        let q_lower = query.to_lowercase();
        let q: HashSet<&str> = q_lower.split_whitespace().collect();
        let items = self.items.lock().unwrap();
        // Treffer als (score, &text) sammeln — erst die Top-k werden kopiert.
        let mut scored: Vec<(usize, &str)> = Vec::new();
        for it in items.iter() {
            let text_lower = it.text.to_lowercase();
            let mut words: HashSet<&str> = text_lower.split_whitespace().collect();
            words.extend(it.tags.iter().map(String::as_str));
            let score = q.intersection(&words).count();
            if score > 0 {
                scored.push((score, it.text.as_str()));
            }
        }
        scored.sort_by_key(|s| std::cmp::Reverse(s.0));
        let hits: Vec<String> = scored
            .into_iter()
            .take(k)
            .map(|(_, t)| format!("- {t}"))
            .collect();
        if hits.is_empty() {
            format!("(nichts zu '{query}' gefunden)")
        } else {
            hits.join("\n")
        }
    }

    /// Bietet dem Agenten `remember`/`recall` als Tools an.
    pub fn register_tools(&self, registry: &mut ToolRegistry) {
        let me = self.clone();
        registry.add(
            "remember",
            "Speichert eine wichtige Information dauerhaft im Langzeitgedächtnis.",
            json!({"type": "object",
                   "properties": {"text": {"type": "string", "description": "Die zu merkende Information."}},
                   "required": ["text"]}),
            move |args: Value| {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                Ok(me.remember(text, Vec::new()))
            },
        );
        let me = self.clone();
        registry.add(
            "recall",
            "Durchsucht das Langzeitgedächtnis nach relevanten, früher gespeicherten Informationen.",
            json!({"type": "object",
                   "properties": {"query": {"type": "string", "description": "Wonach gesucht wird."}},
                   "required": ["query"]}),
            move |args: Value| {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                Ok(me.recall(query, 3))
            },
        );
        registry.declare("remember", crate::tools::ToolEffect::Destructive);
        registry.declare("recall", crate::tools::ToolEffect::ReadOnly);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_small_arguments_are_bounded_in_the_history_copy() {
        let args = json!({"lines": vec!["abc"; TRUNCATE_LIMIT]}).to_string();
        let call = json!({"function": {"arguments": args}});
        let stored = kuerze_tool_call(&call);
        let text = stored["function"]["arguments"].as_str().unwrap();

        assert!(text.chars().count() <= 2 * TRUNCATE_LIMIT);
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert!(parsed["truncated_arguments"].is_string());
        assert_eq!(call["function"]["arguments"], args);
    }

    /// Providers refuse a history with broken arguments, whatever their length.
    #[test]
    fn malformed_arguments_are_stored_as_valid_json() {
        for (args, stored) in [
            (
                r#"{"path": a.txt}"#,
                r#"{"truncated_arguments":"{\"path\": a.txt}"}"#,
            ),
            ("", "{}"),
            // Valid ones stay as they are, down to the white space.
            (r#"{ "path": "a.txt" }"#, r#"{ "path": "a.txt" }"#),
        ] {
            let call = json!({"id": "c", "function": {"name": "read_file", "arguments": args}});
            assert_eq!(kuerze_tool_call(&call)["function"]["arguments"], stored);
        }
    }

    #[test]
    fn malformed_arguments_of_an_older_session_are_repaired() {
        let call = json!({"id": "c", "function": {"name": "f", "arguments": "{\"a\": b}"}});
        let mut messages = vec![
            json!({"role": "assistant", "content": "", "tool_calls": [call]}),
            json!({"role": "tool", "tool_call_id": "c", "content": "Error"}),
        ];
        close_open_tool_calls(&mut messages);
        assert_eq!(messages.len(), 2);
        assert!(
            tool_call_complete(&messages[0]["tool_calls"][0]),
            "{messages:?}"
        );
    }

    #[test]
    fn the_digest_cuts_messages_but_not_an_earlier_summary() {
        let long = format!("{}FACT{}", "a".repeat(3000), "b".repeat(3000));
        let digest = digest(&[
            json!({"role": "system", "content": format!("{COMPACT_NOTE}{long}")}),
            json!({"role": "user", "content": format!("{COMPACT_NOTE}{long}")}),
        ]);
        assert_eq!(digest.matches("FACT").count(), 1);
        assert!(digest.starts_with("[frühere Zusammenfassung]") && digest.contains(&long));
    }
}
