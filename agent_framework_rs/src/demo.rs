//! Demo-LLM, Demo-Tools und LLM-Auswahl — der netzfreie Fallback, den sowohl die
//! Kommandozeile (`bin/agentkit`) als auch das TUI (`agentkit --tui`) nutzen.
//!
//! Bewusst hier in der Library (statt in einem einzelnen Binary), damit beide
//! Frontends denselben Code teilen: Ohne API-Key läuft ein winziges,
//! deterministisches Modell, das echte Tool-Calls auslöst — so ist die installierte
//! Executable auch ohne Netz/Schlüssel sofort interaktiv.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::llm::{chunk_stream, Chunk, ChunkStream, Llm, Message};
use crate::ToolRegistry;

/// Wählt den LLM: Azure -> OpenAI -> Anthropic -> Demo (Fallback). Gibt zusätzlich ein
/// Label für die Titelzeile / Statusausgabe zurück.
pub fn build_llm(force_demo: bool) -> (Arc<dyn Llm>, String) {
    build_llm_with(force_demo, false)
}

/// Wie [`build_llm`], aber mit erzwungenem JSON-Mode (Structured Outputs) für den
/// echten OpenAI/Azure-Pfad. Der Demo-LLM ignoriert das Flag (er kann kein JSON
/// garantieren) — der Aufrufer fällt dann auf Format-Validierung + Retries zurück.
pub fn build_llm_with(force_demo: bool, json_mode: bool) -> (Arc<dyn Llm>, String) {
    let fmt = json_mode.then(|| json!({"type": "json_object"}));
    select(force_demo, fmt.as_ref(), None, None)
}

/// Wie [`build_llm`], aber mit einem JSON-Schema, das der Anbieter selbst
/// erzwingt (`--schema`, `--check`): OpenAI/Azure über `response_format`
/// (`json_schema`, strikt), Anthropic über `output_config.format`. Nur für
/// Schemas, die [`crate::schema::native_compatible`] besteht — sonst lehnt
/// der Anbieter die Anfrage ab.
pub fn build_llm_with_schema(force_demo: bool, schema: &Value) -> (Arc<dyn Llm>, String) {
    build_llm_for_cli(force_demo, Some(schema), None)
}

/// Wählt den Anbieter und übernimmt die optionale Denktiefe aus dem CLI-Flag.
pub fn build_llm_for_cli(
    force_demo: bool,
    schema: Option<&Value>,
    reasoning_effort: Option<&str>,
) -> (Arc<dyn Llm>, String) {
    let fmt = schema.map(crate::schema::openai_response_format);
    select(force_demo, fmt.as_ref(), schema, reasoning_effort)
}

/// Die Auswahl selbst: `openai_format` geht als `response_format` an
/// OpenAI/Azure, `anthropic_schema` als `output_config.format` an Anthropic.
#[cfg_attr(not(feature = "openai"), allow(unused_variables))]
fn select(
    force_demo: bool,
    openai_format: Option<&Value>,
    anthropic_schema: Option<&Value>,
    reasoning_effort: Option<&str>,
) -> (Arc<dyn Llm>, String) {
    if !force_demo {
        #[cfg(feature = "openai")]
        {
            // An empty variable counts as not set, as in the providers' `from_env`.
            let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
            if set("AZURE_OPENAI_API_KEY") {
                match crate::azure_from_env() {
                    Ok(mut llm) => {
                        if let Some(fmt) = openai_format {
                            llm = llm.with_response_format(fmt.clone());
                        }
                        let label = llm.label();
                        return (
                            Arc::new(
                                llm.with_cli_reasoning_effort(reasoning_effort)
                                    .with_env_fallbacks(),
                            ),
                            label,
                        );
                    }
                    // Eingerichtet, aber unbrauchbar (z. B. --wire-api responses):
                    // nicht kommentarlos beim nächsten Anbieter landen.
                    Err(e) => eprintln!("[WARN] Azure-Pfad übersprungen: {e}"),
                }
            }
            // OPENAI_BASE_URL allein reicht: lokale OpenAI-kompatible Server
            // (Ollama, LM Studio, vLLM, …) brauchen keinen API-Key.
            if set("OPENAI_API_KEY") || set("OPENAI_BASE_URL") {
                match crate::openai_from_env() {
                    Ok(mut llm) => {
                        if let Some(fmt) = openai_format {
                            llm = llm.with_response_format(fmt.clone());
                        }
                        let label = llm.label();
                        return (
                            Arc::new(
                                llm.with_cli_reasoning_effort(reasoning_effort)
                                    .with_env_fallbacks(),
                            ),
                            label,
                        );
                    }
                    // Eingerichtet, aber unbrauchbar (z. B. Tippfehler in
                    // OPENAI_WIRE_API): nicht kommentarlos beim nächsten Anbieter landen.
                    Err(e) => eprintln!("[WARN] OpenAI-Pfad übersprungen: {e}"),
                }
            }
            // Anthropic hinter Azure/OpenAI: wer beides eingerichtet hat, soll
            // nicht still den Anbieter wechseln, nur weil ein weiterer Key in
            // der Umgebung liegt. Einen reinen JSON-Mode ohne Schema kennt
            // Anthropic nicht — `--format json` validiert dann über die
            // Wiederholungen.
            if let Ok(mut llm) = crate::anthropic_from_env() {
                if let Some(schema) = anthropic_schema {
                    llm = llm.with_output_schema(schema.clone());
                }
                return (Arc::new(llm.with_env_fallbacks()), anthropic_label());
            }
        }
    }
    (Arc::new(DemoLlm), "demo (kein Netz)".to_string())
}

/// Die ausdrücklich benennbaren Anbieter, die [`build_llm_provider`] baut.
pub const NAMED_PROVIDERS: [&str; 4] = ["azure", "openai", "openai/responses", "anthropic"];

/// All providers `--provider` and `AGENTKIT_PROVIDER` accept, in the order of
/// the main CLI: `auto`, the [`NAMED_PROVIDERS`], `demo`.
pub const PROVIDERS: [&str; 6] = [
    "auto",
    "azure",
    "openai",
    "openai/responses",
    "anthropic",
    "demo",
];

/// Trims and lowercases a provider value and checks it against [`PROVIDERS`].
/// `Err` is the user-visible message of the main CLI.
pub fn parse_provider(value: &str) -> Result<String, String> {
    let provider = value.trim().to_lowercase();
    if PROVIDERS.contains(&provider.as_str()) {
        Ok(provider)
    } else {
        Err(format!(
            "Unbekannter Anbieter »{provider}« — gültig: {}.",
            PROVIDERS.join(", ")
        ))
    }
}

/// Baut das LLM eines AUSDRÜCKLICH benannten Anbieters (`azure`, `openai`,
/// `openai/responses`, `anthropic`) aus der Umgebung — ohne Rückfall auf einen anderen. `Err`
/// nennt, was dem Anbieter fehlt.
#[cfg_attr(not(feature = "openai"), allow(unused_variables))]
pub fn build_llm_provider(
    provider: &str,
    schema: Option<&Value>,
    reasoning_effort: Option<&str>,
) -> Result<(Arc<dyn Llm>, String), String> {
    #[cfg(feature = "openai")]
    {
        let fmt = schema.map(crate::schema::openai_response_format);
        let mut llm = match provider {
            "azure" => crate::azure_from_env()?,
            "openai" => crate::openai_from_env()?,
            "openai/responses" => crate::openai_responses_from_env()?,
            "anthropic" => {
                let mut llm = crate::anthropic_from_env()?;
                if let Some(s) = schema {
                    llm = llm.with_output_schema(s.clone());
                }
                return Ok((Arc::new(llm.with_env_fallbacks()), anthropic_label()));
            }
            _ => {
                return Err(format!(
                "unbekannter Anbieter »{provider}« (azure | openai | openai/responses | anthropic)"
            ))
            }
        };
        if let Some(fmt) = fmt {
            llm = llm.with_response_format(fmt);
        }
        let label = llm.label();
        Ok((
            Arc::new(
                llm.with_cli_reasoning_effort(reasoning_effort)
                    .with_env_fallbacks(),
            ),
            label,
        ))
    }
    #[cfg(not(feature = "openai"))]
    {
        Err("dieses Build enthält keine echten Anbieter (ohne Feature `openai` gebaut)".into())
    }
}

/// `/model NAME` für REPL und TUI: schaltet `switch` auf den Eintrag `name`
/// aus `models` und gibt das neue Label zurück. Schlägt es fehl, bleibt das
/// bisherige Modell aktiv.
pub fn switch_model(
    switch: &crate::SwitchLlm,
    models: &[crate::ModelEntry],
    name: &str,
    reasoning_effort: Option<&str>,
) -> Result<String, String> {
    // Der Demo-Agent hat nur die Demo-Werkzeuge — ein echtes Modell bekäme
    // weder Sandbox noch Sub-Agenten.
    if switch.label().starts_with("demo") {
        return Err("im Demo-Modus nicht umschaltbar — neu starten mit --model NAME".into());
    }
    let Some(entry) = models.iter().find(|m| m.name == name) else {
        let namen: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        return Err(if namen.is_empty() {
            format!("»{name}« unbekannt — config.json nennt unter \"models\" keine Modelle")
        } else {
            format!("»{name}« unbekannt — zur Auswahl: {}", namen.join(", "))
        });
    };
    // Scheitert der Bau, gilt wieder das bisherige Modell — auch in der Umgebung.
    let previous = entry.model_var().map(|var| (var, std::env::var_os(var)));
    entry.apply_env();
    let (llm, label) =
        build_llm_provider(&entry.provider, None, reasoning_effort).map_err(|e| {
            match &previous {
                Some((var, Some(value))) => std::env::set_var(var, value),
                Some((var, None)) => std::env::remove_var(var),
                None => {}
            }
            format!("»{name}« ({}) ist nicht nutzbar: {e}", entry.provider)
        })?;
    switch.set(llm, label.clone());
    Ok(label)
}

/// Anzeigename des Anthropic-Pfads (`anthropic:<modell>`) — für Titelzeile und
/// Statusausgabe beider Frontends.
#[cfg(feature = "openai")]
pub fn anthropic_label() -> String {
    let model = std::env::var("ANTHROPIC_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| crate::ANTHROPIC_DEFAULT_MODEL.to_string());
    format!("anthropic:{}", model.trim())
}

/// Ein kleiner Demo-Werkzeugkasten — dieselben Tools, die das `DemoLlm` ansteuert,
/// aber auch ein echtes Modell kann sie nutzen.
pub fn demo_tools() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.add(
        "add",
        "Addiert zwei ganze Zahlen a und b.",
        json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
        |args: Value| {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        },
    );
    reg.add(
        "wetter",
        "Liefert (frei erfundenes) Wetter für eine Stadt.",
        json!({"type":"object","properties":{"stadt":{"type":"string"}},"required":["stadt"]}),
        |args: Value| {
            let stadt = args["stadt"].as_str().unwrap_or("");
            Ok(format!("In {stadt}: 18°C, leicht bewölkt, schwacher Wind."))
        },
    );
    reg.add(
        "reverse",
        "Dreht eine Zeichenkette um.",
        json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
        |args: Value| {
            let t = args["text"].as_str().unwrap_or("");
            Ok(t.chars().rev().collect())
        },
    );
    reg
}

// ------------------------------------------------------------------------- Demo-LLM

/// Ein winziger, deterministischer LLM ohne Netz — für den Demo-Modus.
///
/// Er schaut auf die letzte Nachricht: liegt schon ein Tool-Ergebnis vor, fasst er
/// es zusammen; sonst sucht er in der letzten User-Nachricht nach einem passenden
/// Tool-Aufruf (Addition `a + b`, `wetter in <Stadt>`) und ruft es auf — andernfalls
/// antwortet er direkt. Dadurch ist die Anwendung auch ohne API-Key interaktiv.
pub struct DemoLlm;

impl DemoLlm {
    fn answer_chunks(text: &str) -> Vec<Chunk> {
        // Wort für Wort streamen — zeigt den Streaming-Pfad. `split_inclusive`
        // behält das trennende Leerzeichen am Wort, sodass die Stücke wieder den
        // Originaltext ergeben.
        text.split_inclusive(' ').map(Chunk::text).collect()
    }
}

impl Llm for DemoLlm {
    fn trace_label(&self) -> Option<String> {
        Some("demo".into())
    }

    fn complete(&self, _messages: &[Value], _tools: Option<&[Value]>) -> Result<Message, String> {
        Ok(Message {
            content: Some("(komprimierte Zusammenfassung)".to_string()),
            tool_calls: Vec::new(),
        })
    }

    fn stream(&self, messages: &[Value], _tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        if messages.iter().any(|m| {
            m["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"))
        }) {
            return Err("Demo mode cannot inspect images. Select a vision-capable model.".into());
        }
        let last = messages.last();
        let last_role = last.and_then(|m| m["role"].as_str()).unwrap_or("");

        // Schon ein Tool-Ergebnis da -> finale Antwort.
        if last_role == "tool" {
            let result = last.and_then(|m| m["content"].as_str()).unwrap_or("");
            let text = format!("Ergebnis: {result}");
            return Ok(chunk_stream(DemoLlm::answer_chunks(&text)));
        }

        // Letzte User-Nachricht heranziehen.
        let user = messages
            .iter()
            .rev()
            .find(|m| m["role"].as_str() == Some("user"))
            .and_then(|m| m["content"].as_str())
            .unwrap_or("")
            .to_string();
        let lower = user.to_lowercase();

        // 1) Addition "a + b"?
        if let Some((a, b)) = parse_addition(&user) {
            let args = json!({"a": a, "b": b}).to_string();
            return Ok(chunk_stream(vec![Chunk::tool(0, "demo-add", "add", &args)]));
        }

        // 2) Wetter?
        if lower.contains("wetter") || lower.contains("weather") {
            let stadt = parse_city(&user).unwrap_or_else(|| "Wien".to_string());
            let args = json!({"stadt": stadt}).to_string();
            return Ok(chunk_stream(vec![Chunk::tool(
                0,
                "demo-wetter",
                "wetter",
                &args,
            )]));
        }

        // 3) Sonst: direkte Demo-Antwort.
        let text = format!(
            "Demo-Modus (kein Netz): Ich habe »{}« erhalten. Setze einen API-Key \
             (OPENAI_API_KEY oder AZURE_OPENAI_*) oder OPENAI_BASE_URL für einen \
             lokalen Server (Ollama & Co.), um ein echtes Modell zu nutzen. \
             Probier z. B. »17 + 25« oder »Wetter in Berlin«.",
            user.trim()
        );
        Ok(chunk_stream(DemoLlm::answer_chunks(&text)))
    }
}

/// Findet das erste Muster `<int> + <int>` in einem Text: den Ziffernlauf direkt
/// links bzw. rechts vom ersten `+` (Satzzeichen/Wörter drumherum werden ignoriert).
fn parse_addition(text: &str) -> Option<(i64, i64)> {
    let (left, right) = text.split_once('+')?;
    let a = left
        .trim_end()
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()?;
    let b = right
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Sehr einfache Stadt-Extraktion: das Wort nach einem alleinstehenden "in".
fn parse_city(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if w.eq_ignore_ascii_case("in") {
            if let Some(next) = words.get(i + 1) {
                let city: String = next
                    .chars()
                    .filter(|c| c.is_alphabetic() || *c == '-')
                    .collect();
                if !city.is_empty() {
                    return Some(city);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, Strategy};

    #[test]
    fn providers_are_auto_named_demo() {
        assert_eq!(PROVIDERS[0], "auto");
        assert_eq!(PROVIDERS[1..5], NAMED_PROVIDERS);
        assert_eq!(PROVIDERS[5], "demo");
    }

    #[test]
    fn parse_provider_normalizes_and_rejects() {
        assert_eq!(parse_provider(" OpenAI ").as_deref(), Ok("openai"));
        assert_eq!(
            parse_provider("opnai"),
            Err(
                "Unbekannter Anbieter »opnai« — gültig: auto, azure, openai, \
                 openai/responses, anthropic, demo."
                    .to_string()
            )
        );
    }

    #[test]
    fn addition_is_parsed() {
        assert_eq!(parse_addition("Was ist 17 + 25?"), Some((17, 25)));
        assert_eq!(parse_addition("rechne 3+4"), Some((3, 4)));
        assert_eq!(parse_addition("kein plus hier"), None);
    }

    #[test]
    fn city_is_extracted() {
        assert_eq!(
            parse_city("Wie ist das Wetter in Berlin?").as_deref(),
            Some("Berlin")
        );
        assert_eq!(parse_city("Wetter heute").as_deref(), None);
    }

    /// Demo-LLM treibt einen echten Agent-Loop: Tool-Call -> Ergebnis -> Antwort.
    #[test]
    fn demo_agent_runs_tool_then_answers() {
        let mut agent = Agent::builder(Arc::new(DemoLlm))
            .tools(demo_tools())
            .strategy(Strategy::Plain)
            .build();
        let answer = agent.run("Was ist 17 + 25?");
        assert!(answer.contains("42"), "Antwort war: {answer}");
    }

    #[test]
    fn demo_agent_handles_weather() {
        let mut agent = Agent::builder(Arc::new(DemoLlm))
            .tools(demo_tools())
            .strategy(Strategy::Plain)
            .build();
        let answer = agent.run("Wie ist das Wetter in Graz?");
        assert!(
            answer.to_lowercase().contains("graz"),
            "Antwort war: {answer}"
        );
    }

    #[test]
    fn demo_agent_plain_reply_without_tool() {
        let mut agent = Agent::builder(Arc::new(DemoLlm))
            .tools(demo_tools())
            .strategy(Strategy::Plain)
            .build();
        let answer = agent.run("Hallo!");
        assert!(answer.contains("Demo-Modus"), "Antwort war: {answer}");
    }
}
