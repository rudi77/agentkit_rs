//! Sub-Agent-Rollen — ein `task`-Tool im Stil von Claude Code.
//!
//! Der (Coding-)Agent bekommt EIN Tool — `task` — mit dem er eine Teilaufgabe an
//! einen eigenständigen Sub-Agenten delegiert (eigener Kontext, eigene Tool-Teilmenge).
//! Der Parameter `subagent_type` wählt die Rolle:
//!
//! - `general`  — voller Coding-Zugriff, für beliebige abgegrenzte Teilaufgaben.
//! - `explorer` — read-only Repo-Erkundung (list/glob/grep/read).
//! - `reviewer` — read-only Code-/Diff-Begutachtung.
//! - `tester`   — read-only + run_shell: führt Tests aus und berichtet.
//!
//! Eine Rolle ist reine Daten ([`AgentRole`]): ein System-Prompt + eine Tool-Teilmenge.
//! Eine neue Rolle = ein Eintrag mehr — oder eine **Markdown-Datei**
//! ([`load_roles_from_dir`], im CLI `--agents <ordner>`): je `.md` ein Custom-Agent,
//! Frontmatter = Metadaten, Body = System-Prompt — genau wie ein Skill.
//!
//! **Live-Trace:** Läuft der Orchestrator über einen EventBus, leitet das `task`-Tool
//! ALLE Events des Sub-Agenten in denselben Bus weiter — getaggt mit der Rolle als
//! `source`. Mehrere `task`-Aufrufe aus EINER Antwort laufen parallel.
//!
//! **Grenzen:** Sub-Agenten bekommen NUR ihre Coding-Tools (kein `task`-Tool) → genau
//! eine Ebene tief, keine Rekursion. Schreibfähige Sub-Agenten (`general`) teilen sich
//! den EINEN Workspace — parallele Schreiber können kollidieren.

use crate::agent::{Agent, RunHandle, Strategy};
use crate::coding::{CodingTools, HELPER_TOKEN_BUDGET, READ_ONLY_TOOLS};
use crate::llm::Llm;
use crate::mcp::McpHub;
use crate::skills::{body_after_frontmatter, parse_frontmatter};
use crate::tools::ToolRegistry;
use serde_json::{json, Value};
use std::sync::Arc;

/// Loop-Schritte eines Sub-Agenten. Der Builder-Default (12) reicht für eine
/// abgegrenzte Teilaufgabe nicht — ein Explorer verbraucht allein fürs Suchen und
/// Lesen mehrere Schritte. Derselbe Wert wie `SwarmLimits::max_steps`, damit
/// delegierte Arbeit überall gleich viel Luft hat.
///
/// Großzügig bemessen: die Schranke ist ein Schutz gegen Endlosschleifen, kein
/// Zeitbudget. Bei 40 endete ein Explorer, der ein größeres Repo erkundet, mitten
/// in der Arbeit mit "(max_steps erreicht)" — und der Aufrufer bekam eine halbe
/// Antwort, ohne zu erfahren, dass sie halb war. Was den Verbrauch wirklich
/// begrenzt, ist das Token-Budget und das Kontingent des Providers.
pub const SUBAGENT_MAX_STEPS: usize = 200;

/// Strategie aus einem Frontmatter-/CLI-String (Default ReAct).
pub fn strategy_from_str(s: &str) -> Strategy {
    match s.trim().to_lowercase().as_str() {
        "plan" => Strategy::Plan,
        "plain" => Strategy::Plain,
        _ => Strategy::React,
    }
}

/// Eine vordefinierte Sub-Agent-Rolle: System-Prompt + erlaubte Tool-Teilmenge.
#[derive(Clone)]
pub struct AgentRole {
    /// Rollenname (z. B. "explorer").
    pub name: String,
    /// WANN diese Rolle nutzen (fürs Orchestrator-LLM, wandert ins Schema).
    pub description: String,
    /// System-Prompt des Sub-Agenten.
    pub system: String,
    /// Coding-Tool-Namen; `None` = alle Tools.
    pub tools: Option<Vec<String>>,
    pub strategy: Strategy,
}

impl AgentRole {
    fn new(name: &str, description: &str, system: &str, tools: Option<&[&str]>) -> Self {
        AgentRole {
            name: name.to_string(),
            description: description.to_string(),
            system: system.to_string(),
            tools: tools.map(|t| t.iter().map(|s| s.to_string()).collect()),
            strategy: Strategy::React,
        }
    }
}

// --------------------------------------------------------------- Rollen-Presets
const EXPLORER_SYS: &str =
    "Du bist ein Explorer-Sub-Agent. Erkunde das Projekt mit list_files/glob_files/\
grep/read_file, finde die für den Auftrag relevanten Dateien und Stellen und \
gib eine KOMPAKTE Zusammenfassung zurück: relevante Pfade (mit Zeilen), \
Kernfunktionen/-klassen und wie sie zusammenhängen. Du änderst NICHTS.";

/// Der Reviewer prüft die ÄNDERUNG GEGEN DIE AUFGABE — nicht den Code an sich.
///
/// Vorher stand hier „Bugs, Grenzfälle, Risiken, Stil/Qualität": eine Frage an
/// den Code, nicht an das Ziel. Gemessen im SWE-bench-Lauf prompt-25: Der
/// Reviewer lief in 25 von 25 Aufgaben — und trotzdem endeten 8 damit, dass der
/// Agent die RICHTIGE Datei änderte und das Problem nicht löste. Sein eigener
/// Check war grün, weil er enger war als die Aufgabe. Genau diese Lücke ist die
/// Frage, die niemand gestellt hat.
///
/// Der dritte Punkt (wer benutzt die Stelle sonst noch) ersetzt das, wofür man
/// sonst einen Symbol-Index bräuchte: `grep` findet Aufrufer, wenn man es
/// systematisch tut. Er zielt auf die Regressionen — drei im selben Lauf.
const REVIEWER_SYS: &str = "Du bist ein Reviewer-Sub-Agent. Du prüfst NICHT, ob der \
Code hübsch ist, sondern ob er die AUFGABE löst. Beantworte genau drei Fragen und \
belege jede mit Datei:Zeile:\n\
1. VOLLSTÄNDIGKEIT: Geh die Aufgabenbeschreibung Satz für Satz durch. Welche darin \
genannten Fälle, Bedingungen oder Beispiele deckt die Änderung NICHT ab? Ein Fix, der \
nur den wörtlich genannten Beispielfall trifft, ist meist zu eng — nenne konkret, was \
noch fehlt.\n\
2. NACHWEIS: Zeigt der verwendete Check das Problem wirklich? Wäre er auch OHNE die \
Änderung grün, beweist er nichts — sag das deutlich.\n\
3. RÜCKWIRKUNG: Suche mit grep die Stellen, die den geänderten Code aufrufen oder \
überschreiben (Funktions-/Methodenname, Klassenname, auch Vererbung). Welche davon \
verhalten sich jetzt anders? Nenne die riskanteste zuerst.\n\
Findest du nichts zu beanstanden, sag das kurz — erfinde keine Findings. Du änderst \
NICHTS.";

const TESTER_SYS: &str =
    "Du bist ein Tester-Sub-Agent. Finde und führe die relevanten Tests/Befehle aus \
(z. B. 'pytest …') mit run_shell und berichte das Ergebnis: was lief, Pass/Fail \
und bei Fehlern die entscheidenden Fehlermeldungen. Du änderst KEINEN Code.";

pub const GENERAL_SUBAGENT_SYSTEM: &str =
    "Du bist ein fokussierter Sub-Agent. Erledige GENAU den übergebenen Auftrag \
eigenständig mit deinen Tools und gib am Ende ein knappes, in sich geschlossenes \
Ergebnis zurück — dein Aufrufer sieht nur diese finale Antwort, nicht deinen Verlauf.";

/// Hinweis für den Orchestrator-System-Prompt (wird angehängt, wenn `task` aktiv ist).
///
/// Steht bewusst HIER und nicht in [`crate::CODING_SYSTEM`]: mit `--no-subagents`
/// gibt es kein `task`-Tool, und ein Prompt, der ein fehlendes Werkzeug bewirbt,
/// wäre schlimmer als gar kein Hinweis. `app.rs` hängt den Block nur an, wenn
/// `cfg.subagents` gesetzt ist — dieselbe Bedingung, unter der
/// `coding::coding_system` die delegierende Orientierungsregel wählt. Die beiden
/// gehören zusammen: der Block hier nennt die Auslöser, die Orientierungsregel
/// dort sorgt dafür, dass ihnen keine gegenteilige Anweisung vorausgeht.
pub const SUBAGENT_SYSTEM: &str =
    "Du kannst Teilaufgaben an eigenständige Sub-Agenten delegieren — mit dem Tool \
'task'. Gib einen klaren 'prompt' (die Mission) und einen 'subagent_type' mit:\n\
- general: beliebige abgegrenzte Teilaufgabe (voller Coding-Zugriff)\n\
- explorer: Repo erkunden / relevante Stellen finden (read-only)\n\
- reviewer: prüft deine Änderung GEGEN die Aufgabe (read-only)\n\
- tester: Tests ausführen und Ergebnis berichten\n\
Optional kannst du mit 'system' einen eigenen System-Prompt für einen Ad-hoc-Agenten \
vorgeben.\n\
Von einem Sub-Agenten kommt NUR dessen finale Antwort zurück — die Dateiinhalte, \
Suchtreffer und Testausgaben, die er unterwegs gesehen hat, landen NICHT in deinem \
Kontext. Das ist der Hauptgrund zu delegieren: dein Kontext bleibt klein, und du \
behältst über den ganzen Auftrag den Überblick, statt ihn mit Zwischenergebnissen \
zuzuschütten.\n\
Umgekehrt gilt dasselbe, und daran scheitern Delegationen am häufigsten: Der \
Sub-Agent sieht NUR deinen 'prompt'. Nicht den Auftrag des Nutzers, nicht deinen \
bisherigen Verlauf, nicht die Regeln, unter denen du arbeitest. Schreibe die Mission \
deshalb so, dass sie für sich allein steht:\n\
- WAS zu tun ist, im Wortlaut — bei einem reviewer oder tester den relevanten Teil \
des Auftrags mitkopieren, nicht darauf verweisen.\n\
- WORAN er sich halten muss, soweit es für seine Teilaufgabe gilt: Sprache, gesperrte \
Dateien, geforderte Vorgehensweise.\n\
- WORAN man erkennt, dass er fertig ist: das exakte Kommando, die erwartete Ausgabe, \
das Format seiner Antwort.\n\
Ein Verweis wie \"prüfe das gegen die Aufgabe\" ist wertlos — er kennt die Aufgabe \
nicht.\n\
Delegiere deshalb:\n\
- Orientierung in unbekanntem Code, sobald dafür mehr als zwei, drei Dateien zu lesen \
wären -> explorer; lass dir die relevanten Stellen mit Pfad und Zeile nennen.\n\
- Tests, Builds oder Shell-Läufe mit langer Ausgabe -> tester; lass dir das Ergebnis \
und nur die entscheidenden Fehlermeldungen berichten.\n\
- Bevor du abschließt IMMER -> reviewer: gib ihm den WORTLAUT der Aufgabe und deinen \
Diff (git_diff) mit. Er sagt dir, was die Aufgabe verlangt und deine Änderung noch \
nicht abdeckt, und welche fremden Stellen sie berührt. Arbeite seine Punkte ab, statt \
sie abzunicken.\n\
- Mehrere unabhängige Teilaufgaben -> rufe 'task' MEHRFACH in DERSELBEN Antwort auf \
(sie laufen dann parallel).\n\
Selbst erledigst du: gezieltes Nachlesen einzelner Stellen, die du schon kennst, alle \
Datei-Änderungen und den finalen Zusammenbau samt Antwort an den Nutzer. Delegiere \
nichts Triviales — jeder Sub-Agent ist ein eigener Modell-Lauf, und mehrere \
gleichzeitig belasten dein Ratenlimit. Sub-Agenten teilen sich den Workspace: lass \
nicht mehrere gleichzeitig dieselben Dateien schreiben.";

/// [`SUBAGENT_SYSTEM`] for the roles that exist: without the lines about a
/// built-in role that was removed or replaced, and with a line for each other
/// role. With the built-in roles alone it is the constant itself.
pub(crate) fn subagent_system(roles: &[AgentRole]) -> String {
    let builtin = builtin_roles();
    let unchanged = |role: &AgentRole| {
        let mut same = builtin.iter().filter(|b| b.name == role.name);
        same.any(|b| b.description == role.description)
    };
    let gone: Vec<&str> = builtin
        .iter()
        .map(|b| b.name.as_str())
        .filter(|name| !roles.iter().any(|r| r.name == *name && unchanged(r)))
        .collect();
    let mut lines: Vec<String> = Vec::new();
    for line in SUBAGENT_SYSTEM.lines() {
        let about = |name: &&str| {
            line.starts_with(&format!("- {name}:")) || line.contains(&format!("-> {name}"))
        };
        if gone.iter().any(about) {
            continue;
        }
        if gone.contains(&"reviewer") || gone.contains(&"tester") {
            let generic = "bei einem reviewer oder tester";
            lines.push(line.replace(generic, "bei einer Prüfung"));
        } else {
            lines.push(line.to_string());
        }
        if line.starts_with("- general:") {
            // A role of this name replaces the usual one, see [`add_task_tool`].
            if roles.iter().any(|r| r.name == "general") {
                lines.pop();
            }
            let others = roles.iter().filter(|r| !unchanged(r));
            lines.extend(
                others.map(|r| format!("- {}: {}", r.name, crate::one_line(&r.description, 200))),
            );
        }
    }
    lines.join("\n")
}

/// Die eingebauten Rollen (explorer, reviewer, tester) — in dieser Reihenfolge.
/// `general` ist implizit (voller Zugriff) und wird vom `task`-Tool ergänzt.
pub fn builtin_roles() -> Vec<AgentRole> {
    vec![
        AgentRole::new(
            "explorer",
            "Read-only Repo-Erkundung: relevante Dateien/Stellen finden und zusammenfassen.",
            EXPLORER_SYS,
            Some(READ_ONLY_TOOLS),
        ),
        AgentRole::new(
            "reviewer",
            "Read-only Code-/Diff-Begutachtung: Bugs, Risiken, Qualität mit konkreten Findings.",
            REVIEWER_SYS,
            Some(READ_ONLY_TOOLS),
        ),
        AgentRole::new(
            "tester",
            "Führt Tests/Befehle aus und berichtet Pass/Fail samt Fehlermeldungen (kein Code-Edit).",
            TESTER_SYS,
            Some(&["list_files", "glob_files", "grep", "read_file", "run_shell"]),
        ),
    ]
}

// ----------------------------------------------- Custom-Rollen aus Markdown

/// Claude Code tool names that deliberately have NO counterpart in agentkit.
/// The translation drops them (lower case, compared through `to_lowercase`).
///
/// `Task` is not here for convenience: by invariant sub-agents never get the
/// `task` tool (exactly one level of delegation, see the module doc comment and
/// `CLAUDE.md`). A `Task` imported from Claude Code role Markdown would otherwise
/// ask for a recursion tool that must not exist here. The other three are simply
/// tools agentkit does not have.
const OHNE_AGENTKIT_GEGENSTUECK: &[&str] = &["task", "todowrite", "websearch", "notebookedit"];

/// Übersetzt einen (bereits kleingeschriebenen) Claude-Code-Toolnamen in agentkits
/// Namen. `None` = kein bekannter Claude-Code-Name, der Aufrufer lässt ihn dann
/// unverändert stehen.
fn translate_tool_name(lower: &str) -> Option<&'static str> {
    match lower {
        "read" => Some("read_file"),
        "write" => Some("write_file"),
        "edit" | "multiedit" => Some("edit_file"),
        "bash" => Some("run_shell"),
        "grep" => Some("grep"),
        "glob" => Some("glob_files"),
        "ls" => Some("list_files"),
        // Grants nothing: the tool is registered only when the run opted in.
        "webfetch" => Some("web_fetch"),
        _ => None,
    }
}

/// `tools:`-Feld -> Tool-Teilmenge. Fehlt/leer = `None` (**alle** Tools);
/// `read_only` = die read-only-Teilmenge; sonst eine Komma-/Leerzeichen-Liste von
/// Tool-Namen.
///
/// Jeder Name wird case-insensitiv von seinem Claude-Code-Namen auf agentkits
/// Gegenstück übersetzt (siehe [`translate_tool_name`]), Namen aus
/// [`OHNE_AGENTKIT_GEGENSTUECK`] fallen weg, Duplikate ebenfalls (Reihenfolge der
/// Erstnennung bleibt). Grund: Rollen-Markdown aus dem Claude-Code-Ökosystem
/// deklariert seine Tool-Teilmenge als `Read, Write, Bash, …` — ohne Übersetzung
/// matcht davon kein einziger Name, und die Rolle bekommt still gar keine Tools.
/// Ein Name, den weder die Übersetzung noch agentkit kennt, bleibt unverändert
/// stehen (kein Rate-Verhalten) und matcht in [`build_registry`] eben nichts; die
/// Warnung dort macht das sichtbar.
///
/// **Ein nicht-leeres Feld liefert nie `None`.** Bleibt nach Übersetzen und
/// Verwerfen kein Name übrig (`tools: Task, TodoWrite`), ist das Ergebnis eine
/// *leere* Liste und damit eine leere Registry — nicht `None`, denn das hieße
/// „alle Tools". Wer eine Tool-Auswahl hinschreibt, die agentkit nicht auflösen
/// kann, darf dadurch nicht MEHR Rechte bekommen als er verlangt hat.
///
/// Öffentlich, weil `agentkit-swarm` dieselbe Schreibweise für die Tool-Auswahl
/// seiner dynamisch erzeugten Schwarm-Mitglieder benutzt — eine Sprache für
/// Rollen-Markdown und Schwarm-Spezifikation. Die Übersetzung gilt dort also mit.
pub fn parse_tools_field(field: Option<&str>) -> Option<Vec<String>> {
    let field = field.unwrap_or("").trim();
    if field.is_empty() {
        return None;
    }
    if matches!(
        field.to_lowercase().as_str(),
        "read_only" | "readonly" | "read-only"
    ) {
        return Some(READ_ONLY_TOOLS.iter().map(|s| s.to_string()).collect());
    }
    let mut names: Vec<String> = Vec::new();
    for raw in field.split(|c: char| c == ',' || c.is_whitespace()) {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_lowercase();
        if OHNE_AGENTKIT_GEGENSTUECK.contains(&lower.as_str()) {
            continue;
        }
        let translated = translate_tool_name(&lower).unwrap_or(raw).to_string();
        if !names.contains(&translated) {
            names.push(translated);
        }
    }
    Some(names)
}

/// Lädt Custom-Rollen aus `*.md`-Dateien eines Verzeichnisses. Liefert eine (ggf.
/// leere) Liste in alphabetischer Dateireihenfolge. Gedacht zum Mergen über die
/// eingebauten Rollen via [`merge_roles`].
pub fn load_roles_from_dir(path: &str) -> Vec<AgentRole> {
    let dir = std::path::Path::new(path);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    files.sort();

    let mut out = Vec::new();
    for p in files {
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let fm = parse_frontmatter(&text);
        let get = |k: &str| fm.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        let name = get("name")
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            });
        out.push(AgentRole {
            name,
            description: get("description").unwrap_or("").to_string(),
            system: body_after_frontmatter(&text).trim().to_string(),
            tools: parse_tools_field(get("tools")),
            strategy: strategy_from_str(get("strategy").unwrap_or("react")),
        });
    }
    out
}

/// Mergt Custom-Rollen über die Basis-Rollen: gleichnamige `extra` überschreiben,
/// neue werden angehängt (entspricht Pythons `{**ROLES, **custom}`).
pub fn merge_roles(base: Vec<AgentRole>, extra: Vec<AgentRole>) -> Vec<AgentRole> {
    let mut out = base;
    for role in extra {
        if let Some(slot) = out.iter_mut().find(|r| r.name == role.name) {
            *slot = role;
        } else {
            out.push(role);
        }
    }
    out
}

// --------------------------------------------------------------- task-Tool

/// Ein fertig konfigurierter Rollen-Slot fürs `task`-Tool.
struct RoleEntry {
    registry: ToolRegistry,
    /// Die Rolle hat eine Tool-Auswahl (`tools:` bzw. read-only) — dann gilt
    /// sie auch für MCP-Tools, siehe [`register_mcp_read_only`].
    restricted: bool,
    system: String,
    strategy: Strategy,
    description: String,
}

fn build_registry(coding: &CodingTools, only: Option<&[String]>) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    match only {
        None => coding.register(&mut reg, None),
        Some(names) => {
            let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            coding.register(&mut reg, Some(&refs));
            // Hier ist die einzige Stelle, an der die GEWÜNSCHTE Liste und die
            // TATSÄCHLICH gebaute Registry nebeneinander liegen. Ohne diese
            // Meldung ist ein Tippfehler oder ein fremder Toolname im
            // `tools:`-Feld unsichtbar: die Rolle startet einfach ohne das
            // Werkzeug und scheitert später aus scheinbar unerklärlichem Grund.
            for name in names {
                if !reg.has(name) {
                    eprintln!(
                        "[WARN] unbekanntes Tool '{name}' in der Rollen-Tool-Liste — ignoriert"
                    );
                }
            }
        }
    }
    reg
}

/// Klinkt die aktiven MCP-Tools in die Registry einer EINGESCHRÄNKTEN Rolle
/// ein — ohne die schreibenden.
///
/// Vorher bekam jede Rolle alle MCP-Tools: ein `explorer` („read-only") konnte
/// über einen MCP-Server anlegen und löschen, was ihm `write_file` verwehrt.
/// Die Grenze ist dieselbe wie bei `--dry-run` ([`ToolRegistry::dry_run_blocking`]):
/// die Deklaration des Servers gewinnt, nur Undeklariertes fällt an die
/// Namens-Heuristik. Lesende Tools ohne Annotation (Doku-Suche u. ä.) bleiben
/// damit verfügbar.
fn register_mcp_read_only(mcp: &McpHub, reg: &mut ToolRegistry, run: &RunHandle) {
    let eigene = reg.names();
    mcp.register_enabled_for_run(reg, Some(run));
    drop_writing_tools(reg, &eigene);
}

/// Entfernt aus `reg` alle schreibenden Tools außer denen in `keep` (den
/// Coding-Tools, die die Rolle ausdrücklich bekommen hat).
fn drop_writing_tools(reg: &mut ToolRegistry, keep: &[String]) {
    let eigene = keep;
    let schreibend: Vec<String> = reg
        .names()
        .into_iter()
        .filter(|n| !eigene.contains(n))
        .filter(|n| match reg.effect(n) {
            Some(effect) => effect == crate::ToolEffect::Destructive,
            None => crate::is_likely_destructive(n),
        })
        .collect();
    reg.retain(|n| !schreibend.iter().any(|s| s == n));
}

/// Registriert das `task`-Tool im `registry` des Orchestrators.
///
/// `run` ist der geteilte Lauf-Kontext des Orchestrator-Agenten ([`Agent::run_handle`]),
/// der ZUR LAUFZEIT den aktiven Bus/Stop-Knopf liefert — so landen Sub-Agent-Events live
/// im selben Strom. Jeder Aufruf erzeugt einen FRISCHEN Sub-Agenten mit der Tool-Teilmenge
/// seiner Rolle.
///
/// `coding` sind die Sandbox-Tools des Orchestrators — dieselbe Instanz, damit
/// Sub-Agenten garantiert im selben Workspace und unter denselben Regeln arbeiten.
///
/// `mcp` ist der geteilte [`McpHub`]: beim Spawnen eines Sub-Agenten werden die GERADE
/// aktiven MCP-Server-Tools zusätzlich zu seinen Coding-Tools eingeklinkt — so wirkt ein
/// Toggle im Frontend sofort auch auf neue Sub-Agenten, ohne den Orchestrator neu zu bauen.
///
/// `dry_run` gilt für die FERTIGE Registry jedes Sub-Agenten (Coding- UND MCP-Tools):
/// `--dry-run` muss über die Delegationsgrenze hinweg halten, sonst schreibt der
/// Sub-Agent, was der Orchestrator selbst nicht darf.
/// Was das `task`-Tool von seinem Frontend braucht.
///
/// Als Struct und nicht als Parameterliste — dasselbe Muster wie
/// `agentkit_swarm::SwarmToolConfig` und aus demselben Grund: mit dem
/// Helfer-Kontext wären es acht Positionen, und clippy zieht bei sieben die
/// Grenze.
pub struct TaskToolConfig {
    /// Lauf-Kontext des Orchestrators (Bus + Stop-Knopf zur Laufzeit).
    pub run: RunHandle,
    /// Geteiltes LLM aller Sub-Agenten.
    pub llm: Arc<dyn Llm>,
    /// Die Sandbox-Tools des Orchestrators — dieselbe Instanz für alle.
    pub coding: CodingTools,
    /// Eingebaute + geladene Rollen (`--agents DIR`).
    pub roles: Vec<AgentRole>,
    /// Geteilter MCP-Hub; Sub-Agenten bekommen die beim Bau aktiven Server-Tools.
    pub mcp: Arc<McpHub>,
    /// `--dry-run` des Orchestrators — gilt auch für die Registry jedes Sub-Agenten.
    pub dry_run: bool,
    /// Token-Budget für einen verwalteten Helfer-Kontext (ctxman), oder `None`.
    /// Gesetzt, wenn das Frontend `--ctx` aktiviert hat — dann bekommt JEDER
    /// Sub-Agent seinen eigenen, nicht persistenten Kontext.
    pub helper_ctx_budget: Option<u32>,
}

pub fn add_task_tool(registry: &mut ToolRegistry, cfg: TaskToolConfig) {
    let TaskToolConfig {
        run,
        llm,
        coding,
        roles,
        mcp,
        dry_run,
        helper_ctx_budget,
    } = cfg;
    // Ohne Feature `ctxman` gibt es keinen Helfer-Kontext — das Feld bleibt Teil
    // der Konfiguration (die Frontends setzen es unabhängig vom Feature).
    #[cfg(not(feature = "ctxman"))]
    let _ = helper_ctx_budget;
    // Pro Rolle einen Slot bauen; 'general' (voller Zugriff) ergänzen, falls keine
    // Datei ihn überschreibt.
    let mut entries: Vec<(String, RoleEntry)> = Vec::new();
    let mut has_general = false;
    for role in &roles {
        if role.name == "general" {
            has_general = true;
        }
        entries.push((
            role.name.clone(),
            RoleEntry {
                registry: build_registry(&coding, role.tools.as_deref()),
                restricted: role.tools.is_some(),
                system: role.system.clone(),
                strategy: role.strategy,
                description: role.description.clone(),
            },
        ));
    }
    if !has_general {
        entries.push((
            "general".to_string(),
            RoleEntry {
                registry: build_registry(&coding, None),
                restricted: false,
                system: GENERAL_SUBAGENT_SYSTEM.to_string(),
                strategy: Strategy::React,
                description: "beliebige Teilaufgabe (voller Zugriff)".to_string(),
            },
        ));
    }

    // Typen fürs Schema: alle außer 'general', dann 'general' als letzten.
    let mut types: Vec<String> = roles
        .iter()
        .map(|r| r.name.clone())
        .filter(|n| n != "general")
        .collect();
    types.push("general".to_string());
    let type_doc = types
        .iter()
        .map(|k| {
            let desc = entries
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, e)| e.description.as_str())
                .unwrap_or("");
            format!("{k}: {desc}")
        })
        .collect::<Vec<_>>()
        .join("; ");

    let params = json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string",
                       "description": "Die Mission/Teilaufgabe für den Sub-Agenten, in Worten."},
            "subagent_type": {"type": "string", "enum": types, "default": "general",
                              "description": format!("Welche Rolle. Verfügbar — {type_doc}")},
            "system": {"type": "string",
                       "description": "Optional: eigener System-Prompt für einen Ad-hoc-Agenten (überschreibt die Rolle)."},
            "run_in_background": {"type": "boolean", "default": false,
                       "description": "true: Sub-Agent im Hintergrund starten; der Aufruf kehrt sofort mit einer ID zurück, \
    das Ergebnis kommt später automatisch als eigene Nachricht. Nur sinnvoll, wenn du bis dahin Unabhängiges zu tun hast."}
        },
        "required": ["prompt"]
    });

    let entries = Arc::new(entries);
    registry.add(
        "task",
        "Delegiert eine Teilaufgabe an einen eigenständigen Sub-Agenten und gibt dessen \
Ergebnis zurück. Für mehrere unabhängige Aufgaben mehrfach in DERSELBEN Antwort \
aufrufen (laufen parallel). Mit run_in_background arbeitest du weiter, während er läuft; \
kannst du ohne sein Ergebnis nicht weitermachen, beende deinen Zug ohne Tool-Aufruf — \
der Lauf wartet dann, bis es da ist.",
        params,
        move |args: Value| {
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if prompt.is_empty() {
                return Ok("ERROR: 'prompt' (die Mission) fehlt.".to_string());
            }
            let kind = args
                .get("subagent_type")
                .and_then(Value::as_str)
                .unwrap_or("general");
            // Ein unbekannter Typ ist ein weicher Fehler, kein stiller Rückfall
            // auf 'general': ein vertipptes `explorr` bekäme sonst vollen
            // Schreibzugriff, wo ein read-only-Helfer gemeint war.
            let Some((_, entry)) = entries.iter().find(|(k, _)| k.as_str() == kind) else {
                let gueltig: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
                return Ok(format!(
                    "ERROR: unbekannter subagent_type '{kind}'. Gültig sind: {}.",
                    gueltig.join(", ")
                ));
            };

            // Kann diese Rolle Dateien schreiben, muss der Orchestrator danach
            // neu prüfen; eine lesende Rolle ändert am geprüften Stand nichts.
            if entry.registry.has("write_file") || entry.registry.has("edit_file") {
                run.note_writer_delegated();
            }

            // System-Prompt: expliziter 'system'-Override > Rolle.
            let system = args
                .get("system")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| entry.system.clone());

            // Background tasks have a separate stop flag from the parent.
            let sub_run = RunHandle::new();
            let mut reg = entry.registry.clone();
            if entry.restricted {
                register_mcp_read_only(&mcp, &mut reg, &sub_run);
            } else {
                mcp.register_enabled_for_run(&mut reg, Some(&sub_run));
            }
            if dry_run {
                reg = reg.dry_run_blocking(crate::is_likely_destructive);
            }
            let builder = Agent::builder(llm.clone())
                .run_handle(sub_run)
                .tools(reg)
                .system(&system)
                .strategy(entry.strategy)
                .max_steps(SUBAGENT_MAX_STEPS)
                .token_budget(HELPER_TOKEN_BUDGET);
            // Attach each helper's own context before build() so the builder installs
            // the full system prompt (including the strategy) and expand_context_ref.
            #[cfg(feature = "ctxman")]
            let builder = {
                let context = helper_ctx_budget
                    .and_then(|b| crate::ManagedContext::ephemeral(b, llm.clone()).ok());
                match context {
                    Some(ctx) => builder.managed_context(ctx),
                    None => builder,
                }
            };
            let mut sub = builder.build();

            // Ein Sub-Agent ist ein normaler Agent — als Tool ausgeführt. Bus/Stop
            // kommen aus dem Lauf-Kontext des Orchestrators (live, nicht zur
            // Registrierzeit fixiert), damit Events sofort im selben Strom landen.
            let bus = run.bus();
            let cancel = run.cancel();
            let im_hintergrund = args
                .get("run_in_background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !im_hintergrund {
                let antwort = sub.run_as_subagent(&prompt, kind, bus.as_ref(), cancel.as_ref());
                if sub.run_handle().geprueft() {
                    run.note_sub_geprueft();
                }
                return Ok(antwort);
            }
            let name = kind.to_string();
            // Eigener Stop-Knopf statt `cancel` des Laufs: der Sub-Agent kann den
            // Lauf überleben, der ihn gestartet hat, und muss dann trotzdem
            // anhaltbar sein (siehe `Background::stop`). Ein Stopp des Laufs
            // erreicht ihn trotzdem: `drive` hält beim Verlassen alle an.
            let id = run.spawn_background(kind, move |stop| {
                sub.run_as_subagent(&prompt, &name, bus.as_ref(), Some(&stop))
            });
            Ok(format!(
                "Sub-Agent {id} ({kind}) läuft im Hintergrund. Sein Ergebnis kommt \
automatisch als eigene Nachricht, sobald er fertig ist. Arbeite bis dahin an \
Unabhängigem weiter; erfinde sein Ergebnis nicht und erledige seine Aufgabe nicht \
selbst. Kannst du ohne das Ergebnis nicht weitermachen, beende deinen Zug ohne \
Tool-Aufruf — der Lauf wartet dann darauf."
            ))
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Der Anlass der ganzen Übersetzung: importiertes Claude-Code-Rollen-Markdown
    /// (z. B. `tools: Read, Write, Edit, Bash, Grep, Glob`) muss auf agentkits
    /// Toolnamen matchen, sonst bekommt die Rolle still eine leere Registry.
    #[test]
    fn parse_tools_field_translates_claude_code_names() {
        let names = parse_tools_field(Some("Read, Write, Edit, Bash, Grep, Glob")).unwrap();
        assert_eq!(
            names,
            vec![
                "read_file",
                "write_file",
                "edit_file",
                "run_shell",
                "grep",
                "glob_files",
            ]
        );
    }

    /// Gemischte Gross-/Kleinschreibung und bereits-agentkit-eigene Namen
    /// nebeneinander: beide Formen müssen im selben Aufruf korrekt und ohne
    /// Duplikate landen.
    #[test]
    fn parse_tools_field_mixes_case_and_agentkit_names() {
        let names = parse_tools_field(Some("bash, read_file, GLOB")).unwrap();
        assert_eq!(names, vec!["run_shell", "read_file", "glob_files"]);
    }

    /// `Edit` und `MultiEdit` übersetzen beide auf `edit_file` — nach der
    /// Deduplizierung darf nur ein Eintrag übrig bleiben.
    #[test]
    fn parse_tools_field_dedupes_edit_and_multiedit() {
        let names = parse_tools_field(Some("Edit, MultiEdit")).unwrap();
        assert_eq!(names, vec!["edit_file"]);
    }

    /// `Task` und `TodoWrite` haben in agentkit bewusst kein Gegenstück und
    /// werden verworfen — `Task` insbesondere wegen der Ein-Ebenen-Invariante
    /// (Sub-Agenten bekommen nie das `task`-Tool). Übrig bleibt nur `Read`.
    #[test]
    fn parse_tools_field_drops_names_without_agentkit_counterpart() {
        let names = parse_tools_field(Some("Task, TodoWrite, Read")).unwrap();
        assert_eq!(names, vec!["read_file"]);
    }

    /// `WebFetch` selects `web_fetch`, but only a run that switched the tool on
    /// has it. Otherwise the role keeps its other tools.
    #[test]
    fn webfetch_maps_to_web_fetch_without_granting_it() {
        let names = parse_tools_field(Some("Read, WebFetch"));
        assert_eq!(
            names,
            Some(vec!["read_file".to_string(), "web_fetch".to_string()])
        );

        let off = build_registry(&CodingTools::new(".", false), names.as_deref());
        assert_eq!(off.names(), ["read_file"]);

        let on = CodingTools::new(".", false).with_web_fetch(true);
        let on = build_registry(&on, names.as_deref());
        assert!(on.has("read_file"));
        assert_eq!(on.has("web_fetch"), cfg!(feature = "web"));
    }

    /// Regression: das bestehende `read_only`-Sonderwort darf durch die neue
    /// Übersetzung nicht verändert werden.
    #[test]
    fn parse_tools_field_read_only_regression() {
        let names = parse_tools_field(Some("read_only")).unwrap();
        assert_eq!(names.len(), READ_ONLY_TOOLS.len());
        assert!(names.contains(&"read_file".to_string()));
    }

    /// Rechte-Grenze: bleibt nach dem Verwerfen KEIN Name übrig, muss das
    /// Ergebnis eine leere Liste sein — niemals `None`. `None` heißt in
    /// [`build_registry`] „alle Tools", eine unauflösbare Tool-Auswahl würde der
    /// Rolle also mehr Rechte geben (inkl. `run_shell`/`write_file`) als sie
    /// überhaupt verlangt hat.
    #[test]
    fn parse_tools_field_nur_verworfene_namen_ergeben_leere_auswahl() {
        assert_eq!(
            parse_tools_field(Some("Task, TodoWrite, WebSearch")),
            Some(Vec::new())
        );
    }

    /// Rechte-Grenze über die Dateigrenze hinweg: ein kaputter Block-Scalar im
    /// `tools:`-Feld (Fortsetzungszeile ohne Einrückung — kein gültiges YAML) darf
    /// die Rolle nicht auf „alle Tools" hochstufen. `parse_frontmatter` behält den
    /// Rohindikator, der hier als nicht auflösbarer Name ankommt und in einer
    /// leeren Auswahl endet.
    #[test]
    fn load_roles_from_dir_kaputter_block_scalar_eskaliert_keine_rechte() {
        let dir = std::env::temp_dir().join(format!("agentkit_roles_bs_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("kaputt.md"),
            "---\nname: kaputt\ndescription: Sieht read-only aus\ntools: >-\nread_only\n---\nDu änderst nichts.",
        )
        .unwrap();
        let roles = load_roles_from_dir(dir.to_str().unwrap());
        assert_eq!(roles.len(), 1);
        assert_eq!(
            roles[0].tools,
            Some(vec![">-".to_string()]),
            "darf NICHT None sein — None hieße alle Tools"
        );
        let coding = CodingTools::new(".", false);
        assert!(
            build_registry(&coding, roles[0].tools.as_deref())
                .names()
                .is_empty(),
            "unauflösbare Auswahl muss eine LEERE Registry ergeben"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Schutz gegen stilles Verrotten: jedes Übersetzungsziel muss ein Tool sein,
    /// das `CodingTools::register` auch wirklich anbietet. Wird ein Tool in
    /// `coding.rs` umbenannt, fällt die Übersetzung sonst unbemerkt auf genau den
    /// Fehler zurück, den sie beheben soll — eine leere Registry.
    #[test]
    fn uebersetzungsziele_sind_echte_tools() {
        let ziele = [
            "read",
            "write",
            "edit",
            "multiedit",
            "bash",
            "grep",
            "glob",
            "ls",
        ];
        let coding = CodingTools::new(".", false);
        let mut alle = ToolRegistry::new();
        coding.register(&mut alle, None);
        for name in ziele {
            let ziel = translate_tool_name(name).expect("Ziel im Mapping");
            assert!(alle.has(ziel), "'{name}' -> '{ziel}' gibt es nicht (mehr)");
        }
    }

    /// Ende-zu-Ende über `load_roles_from_dir`: eine Rollen-Markdown-Datei mit
    /// `tools: Read, Bash` (Claude-Code-Namen) muss nach dem Laden die
    /// übersetzte agentkit-Teilmenge tragen.
    #[test]
    fn load_roles_from_dir_translates_claude_code_tools() {
        let dir = std::env::temp_dir().join(format!("agentkit_roles_cc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("importiert.md"),
            "---\nname: importiert\ndescription: Aus Claude Code importiert\ntools: Read, Bash\n---\nDu bist ein importierter Sub-Agent.",
        )
        .unwrap();
        let roles = load_roles_from_dir(dir.to_str().unwrap());
        assert_eq!(roles.len(), 1);
        assert_eq!(
            roles[0].tools,
            Some(vec!["read_file".to_string(), "run_shell".to_string()])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Eine Rollen-Datei mit BOM (Windows-Editor) behält ihre Tool-Auswahl —
    /// vorher galt sie als „ohne Frontmatter" und bekam ALLE Tools.
    #[test]
    fn rolle_mit_bom_behaelt_ihre_tool_auswahl() {
        let dir = std::env::temp_dir().join(format!("agentkit_roles_bom_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("leser.md"),
            "\u{feff}---\nname: leser\ntools: read_only\n---\nDu liest nur.",
        )
        .unwrap();
        let roles = load_roles_from_dir(dir.to_str().unwrap());
        assert_eq!(roles[0].name, "leser");
        assert_eq!(
            roles[0].tools.as_deref().map(<[String]>::len),
            Some(READ_ONLY_TOOLS.len())
        );
        assert_eq!(roles[0].system, "Du liest nur.");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Eine eingeschränkte Rolle verliert die SCHREIBENDEN MCP-Tools — nach
    /// derselben Regel wie `--dry-run`: Deklaration vor Namens-Heuristik.
    /// Lesende Tools ohne Annotation bleiben, ebenso die eigenen Coding-Tools.
    #[test]
    fn eingeschraenkte_rolle_behaelt_nur_lesende_mcp_tools() {
        let mut reg = ToolRegistry::new();
        let tool = |reg: &mut ToolRegistry, name: &str| {
            reg.add(name, "", json!({"type": "object"}), |_| Ok(String::new()));
        };
        tool(&mut reg, "run_shell");
        let eigene = reg.names();
        for name in [
            "mcp__doku__search",
            "mcp__repo__create_issue",
            "mcp__repo__sync",
            "mcp__repo__update_view",
        ] {
            tool(&mut reg, name);
        }
        reg.declare("mcp__repo__sync", crate::ToolEffect::Destructive);
        reg.declare("mcp__repo__update_view", crate::ToolEffect::ReadOnly);

        drop_writing_tools(&mut reg, &eigene);
        let mut namen = reg.names();
        namen.sort();
        assert_eq!(
            namen,
            ["mcp__doku__search", "mcp__repo__update_view", "run_shell"]
        );
    }

    #[cfg(feature = "ctxman")]
    #[test]
    fn managed_helper_receives_strategy_preamble_and_context_tool() {
        use crate::agent::PLAN_PREAMBLE;
        use crate::llm::{chunk_stream, Chunk, ChunkStream, Message};

        struct Probe;

        impl Llm for Probe {
            fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
                unreachable!()
            }

            fn stream(
                &self,
                messages: &[Value],
                tools: Option<&[Value]>,
            ) -> Result<ChunkStream, String> {
                assert_eq!(messages[0]["role"], "system");
                let expected = format!("{PLAN_PREAMBLE}\n\nRole instructions");
                assert_eq!(messages[0]["content"], expected);
                // A fallback to plain history would also have the right prompt.
                assert!(tools
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "expand_context_ref"));
                Ok(chunk_stream(vec![Chunk::text("done")]))
            }
        }

        let mut role = AgentRole::new("probe", "Test helper", "Role instructions", None);
        role.strategy = Strategy::Plan;
        let mut reg = ToolRegistry::new();
        add_task_tool(
            &mut reg,
            TaskToolConfig {
                run: RunHandle::new(),
                llm: Arc::new(Probe),
                coding: CodingTools::new(".", false),
                roles: vec![role],
                mcp: Arc::new(McpHub::empty()),
                dry_run: false,
                helper_ctx_budget: Some(100_000),
            },
        );
        let args = json!({"prompt": "test", "subagent_type": "probe"});
        assert_eq!(reg.call("task", args).unwrap(), "done");
    }

    /// Ein unbekannter `subagent_type` ist ein weicher Fehler mit der Liste
    /// der gültigen Typen — kein stiller `general` mit vollem Zugriff.
    #[test]
    fn unbekannter_subagent_type_ist_ein_weicher_fehler() {
        let dir = std::env::temp_dir().join(format!("agentkit_roles_typ_{}", std::process::id()));
        let mut reg = ToolRegistry::new();
        add_task_tool(
            &mut reg,
            TaskToolConfig {
                run: RunHandle::new(),
                llm: Arc::new(crate::testing::FakeLlm::new(Vec::new())),
                coding: CodingTools::new(dir.to_str().unwrap(), false),
                roles: builtin_roles(),
                mcp: Arc::new(McpHub::empty()),
                dry_run: false,
                helper_ctx_budget: None,
            },
        );
        let out = reg
            .call(
                "task",
                json!({"prompt": "erkunde", "subagent_type": "explorr"}),
            )
            .unwrap();
        assert!(
            out.starts_with("ERROR:") && out.contains("explorr"),
            "{out}"
        );
        for typ in ["explorer", "reviewer", "tester", "general"] {
            assert!(out.contains(typ), "{typ} fehlt: {out}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The prompt names the roles that exist and no others (issue #581).
    #[test]
    fn the_prompt_names_the_roles_that_exist() {
        assert_eq!(subagent_system(&builtin_roles()), SUBAGENT_SYSTEM);

        let translator = AgentRole::new("translator", "Translates\ntexts.", "x", None);
        let only = subagent_system(std::slice::from_ref(&translator));
        assert!(
            only.contains("\n- translator: Translates texts.\n"),
            "{only}"
        );
        for name in ["explorer", "reviewer", "tester"] {
            assert!(!only.contains(name), "{name}: {only}");
        }

        // Added to the built-in ones, or in place of one of them.
        let mut roles = builtin_roles();
        roles.push(translator);
        roles[0].description = "Reads the wiki.".to_string();
        let mixed = subagent_system(&roles);
        assert!(mixed.contains("\n- explorer: Reads the wiki.\n- translator: "));
        assert!(mixed.contains("-> reviewer") && !mixed.contains("-> explorer"));

        roles.push(AgentRole::new("general", "Reads only.", "x", None));
        let own = subagent_system(&roles);
        assert!(own.contains("\n- general: Reads only.\n"), "{own}");
        assert!(!own.contains("- general: beliebige"), "{own}");
    }
}
