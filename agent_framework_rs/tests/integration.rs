//! Tests ohne Netz — Tools, Memory, Events, MCP-Konvertierung und der Agent-Loop
//! mit einem FakeLlm, das OpenAI-Streaming-Chunks nachstellt. Spiegelt
//! `agent_framework/tests/test_agentkit.py`.

use std::sync::Arc;

use agentkit::events::{DONE, FINAL, TEXT_DELTA, TOOL_CALL, TOOL_RESULT};
use agentkit::llm::Chunk;
use agentkit::mcp::mcp_tools_to_schemas;
use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, EventBus, EventData, Strategy};
use agentkit::{
    Agent, CodingTools, LongTermMemory, Plan, ShortTermMemory, Skills, Step, ToolRegistry,
};
use serde_json::{json, Value};

// ------------------------------------------------------------------ Tools
#[test]
fn tool_add_and_call() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "add",
        "Addiert zwei Zahlen.",
        json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
        |args: Value| {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        },
    );
    let schema = &reg.schemas().unwrap()[0]["function"];
    assert_eq!(schema["name"], "add");
    assert_eq!(schema["description"], "Addiert zwei Zahlen.");
    assert_eq!(reg.call("add", json!({"a":2,"b":3})).unwrap(), "5");
}

#[test]
fn tool_unknown_is_soft_error() {
    let reg = ToolRegistry::new();
    assert!(reg.call("nope", json!({})).unwrap().contains("ERROR"));
}

#[test]
fn destructive_heuristic_flags_writers_not_readers() {
    use agentkit::is_likely_destructive;
    for d in [
        "write_file",
        "edit_file",
        "run_shell",
        "remember",
        "delete_x",
        "mcp__fs__put_object",
        "createIssue",
    ] {
        assert!(
            is_likely_destructive(d),
            "{d} sollte als zerstörerisch gelten"
        );
    }
    // "kill" steckt in "skill": eine reine Substring-Suche hätte den kompletten
    // Skills-Lesepfad unter --dry-run blockiert.
    for safe in [
        "read_file",
        "list_files",
        "recall",
        "add",
        "wetter",
        "read_skill",
        "list_skills",
        "expand_context_ref",
        "git_diff",
    ] {
        assert!(
            !is_likely_destructive(safe),
            "{safe} sollte erlaubt bleiben"
        );
    }
}

/// Names of MCP tools without annotations (issue #571).
#[test]
fn destructive_heuristic_knows_the_names_of_mcp_tools() {
    use agentkit::is_likely_destructive;
    for writer in [
        "mcp__notes__page-delete",
        "mcp__notes__page_delete",
        "mcp__notion__notion-create-pages",
        "mcp__github__merge_pull_request",
        "mcp__jira__add_comment",
        "mcp__jira__addComment",
        "mcp__k8s__apply_manifest",
        "mcp__db__truncate_table",
        "mcp__home__light.set",
        "mcp__db__find-one-and-delete",
        "mcp__wiki__getOrCreatePage",
        "mcp__team__read__page-delete",
        "own__page-delete",
    ] {
        assert!(is_likely_destructive(writer), "{writer} writes");
    }
    for reader in [
        "mcp__gitlab__list_merge_requests",
        "mcp__cal__get-start-date",
        "mcp__maps__address_lookup",
        "mcp__app__getSettings",
        "mcp__docs__search-docs",
        "mcp__close-crm__list-leads",
        "mcp__maps__lookup-postal-code",
    ] {
        assert!(!is_likely_destructive(reader), "{reader} only reads");
    }
}

#[test]
fn dry_run_blocks_destructive_keeps_schemas_and_readers() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "write_file",
        "Schreibt eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        |_args: Value| Ok("WIRKLICH GESCHRIEBEN".to_string()),
    );
    reg.add(
        "read_file",
        "Liest eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        |_args: Value| Ok("inhalt".to_string()),
    );

    let dry = reg.dry_run_blocking(agentkit::is_likely_destructive);
    // Schemas unverändert (Modell sieht denselben Werkzeugkasten).
    assert_eq!(dry.schemas().unwrap().len(), 2);
    // Schreib-Tool wird NICHT ausgeführt, sondern nur als Hinweis gemeldet.
    let blocked = dry.call("write_file", json!({"path": "x"})).unwrap();
    assert!(blocked.contains("[dry-run]") && !blocked.contains("WIRKLICH GESCHRIEBEN"));
    // Lese-Tool bleibt aktiv.
    assert_eq!(
        dry.call("read_file", json!({"path": "x"})).unwrap(),
        "inhalt"
    );
}

/// Eine Deklaration schlägt die Namens-Heuristik in beide Richtungen: der
/// Plan bleibt unter `--dry-run` bedienbar, obwohl `update_plan` mit „update"
/// beginnt, und ein harmlos benanntes, aber als schreibend deklariertes Tool
/// wird blockiert.
#[test]
fn dry_run_folgt_der_deklaration_vor_der_heuristik() {
    use agentkit::ToolEffect;
    let mut reg = ToolRegistry::new();
    Plan::new().register_tool(&mut reg);
    reg.add("sync_data", "Gleicht ab.", json!({"type":"object"}), |_| {
        Ok("WIRKLICH GESCHRIEBEN".into())
    });
    reg.declare("sync_data", ToolEffect::Destructive);
    assert_eq!(reg.effect("update_plan"), Some(ToolEffect::ReadOnly));

    let dry = reg.dry_run_blocking(agentkit::is_likely_destructive);
    let plan = dry
        .call(
            "update_plan",
            json!({"steps": [{"step": "a", "status": "done"}]}),
        )
        .unwrap();
    assert!(!plan.contains("[dry-run]"), "{plan}");
    assert!(dry
        .call("sync_data", json!({}))
        .unwrap()
        .contains("[dry-run]"));
    // Die Deklarationen überleben den Umbau.
    assert_eq!(dry.effect("sync_data"), Some(ToolEffect::Destructive));
}

/// Die Coding-Tools deklarieren ihre Wirkung aus `READ_ONLY_TOOLS` — die eine
/// Liste bleibt die Wahrheit.
#[test]
fn coding_tools_deklarieren_ihre_wirkung() {
    use agentkit::ToolEffect;
    let ws = std::env::temp_dir().join(format!("agentkit_effect_{}", std::process::id()));
    let mut reg = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false).register(&mut reg, None);
    for name in agentkit::READ_ONLY_TOOLS {
        if reg.has(name) {
            assert_eq!(reg.effect(name), Some(ToolEffect::ReadOnly), "{name}");
        }
    }
    for name in ["write_file", "edit_file", "run_shell"] {
        assert_eq!(reg.effect(name), Some(ToolEffect::Destructive), "{name}");
    }
}

/// The agent loop with `web_fetch` (feature `web`): the model asks for a local
/// address, gets a soft error back (no ERROR event, no connection) and answers.
#[cfg(feature = "web")]
#[test]
fn web_fetch_refuses_a_local_address_in_the_loop() {
    let ws = std::env::temp_dir().join(format!("agentkit_web_it_{}", std::process::id()));
    let mut reg = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false)
        .with_web_fetch(true)
        .register(&mut reg, None);
    let turns = vec![
        vec![Chunk::tool(
            0,
            "c1",
            "web_fetch",
            &json!({"url": "http://169.254.169.254/latest/meta-data/"}).to_string(),
        )],
        vec![Chunk::text("Blocked.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();
    let mut events = Vec::new();
    agent.run_cb("fetch it", None, |ev| events.push(ev));
    let result = events
        .iter()
        .find_map(|e| match &e.data {
            EventData::ToolResult { name, result } if name == "web_fetch" => Some(result.clone()),
            _ => None,
        })
        .expect("web_fetch result");
    assert!(
        result.starts_with("ERROR: ") && result.contains("no public address"),
        "{result}"
    );
    assert!(events.iter().all(|e| e.etype != agentkit::events::ERROR));
    assert!(events.iter().any(|e| e.etype == FINAL));
    let _ = std::fs::remove_dir_all(ws);
}

/// Hooks hängen an den Coding-Tools: ein Pre-Hook mit Exit 2 verhindert das
/// Schreiben, ein Post-Hook sieht die geschriebene Datei — und jede Registry,
/// die aus derselben Instanz entsteht (Sub-Agenten, Schwarm), erbt sie.
#[cfg(unix)]
#[test]
fn hooks_greifen_an_den_coding_tools() {
    let ws = std::env::temp_dir().join(format!("agentkit_hooks_it_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    let hooks = agentkit::Hooks::from_json(
        r#"{"pre_tool": [{"matcher": "write_file", "command": "case \"$AGENTKIT_TOOL_ARGS\" in *geheim*) echo gesperrt >&2; exit 2;; esac"}],
            "post_tool": [{"matcher": "write_file", "command": "wc -c < erlaubt.txt; exit 2"}]}"#,
    )
    .unwrap();
    let coding = CodingTools::new(ws.to_str().unwrap(), false).with_hooks(hooks);
    for _ in 0..2 {
        let mut reg = ToolRegistry::new();
        coding.register(&mut reg, None);
        let out = reg
            .call("write_file", json!({"path": "geheim.txt", "content": "x"}))
            .unwrap();
        assert!(
            out.contains("ABGELEHNT durch Hook") && out.contains("gesperrt"),
            "{out}"
        );
        assert!(!ws.join("geheim.txt").exists());
        let out = reg
            .call(
                "write_file",
                json!({"path": "erlaubt.txt", "content": "hallo"}),
            )
            .unwrap();
        assert!(out.contains("meldet]\n5"), "{out}");
    }
}

#[test]
fn json_mode_roundtrip_via_extract() {
    // Ein Modell, das JSON in einen Code-Fence verpackt — extract_json holt es heraus.
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text(
        "```json\n{\"status\": \"ok\", \"n\": 42}\n```",
    )]]));
    let mut agent = Agent::builder(llm)
        .system(agentkit::JSON_SYSTEM)
        .strategy(Strategy::Plain)
        .build();
    let raw = agent.run("Gib JSON");
    let clean = agentkit::extract_json(&raw).expect("gültiges JSON erwartet");
    assert_eq!(clean, r#"{"n":42,"status":"ok"}"#);
}

// ----------------------------------------------------------------- Memory

/// Ein Verlauf mit allen vier Rollen — Grundlage der Export-Tests.
fn memory_mit_werkzeuglauf() -> ShortTermMemory {
    let mut m = ShortTermMemory::new(Some("Du bist ein Coding-Agent."));
    m.add_user("Was ist 2+3?");
    m.add(agentkit::to_assistant_dict(
        None,
        &[json!({"id":"c1","type":"function",
                 "function":{"name":"add","arguments":"{\"a\":2,\"b\":3}"}})],
    ));
    m.add(json!({"role":"tool","tool_call_id":"c1","content":"5"}));
    m.add(agentkit::to_assistant_dict(
        Some("Das Ergebnis ist 5."),
        &[],
    ));
    m
}

#[test]
fn export_markdown_zeigt_zuege_rollen_und_werkzeuge() {
    let md = memory_mit_werkzeuglauf().to_markdown(true);
    assert!(md.contains("## System-Prompt"), "{md}");
    assert!(md.contains("## Zug 1 · Du"), "{md}");
    assert!(md.contains("Was ist 2+3?"));
    // Tool-Aufruf mit Argumenten und das zugehörige Ergebnis.
    assert!(md.contains("**add**"), "{md}");
    assert!(md.contains(r#"{"a":2,"b":3}"#), "{md}");
    assert!(md.contains("Ergebnis:"), "{md}");
    assert!(md.contains("Das Ergebnis ist 5."));
    // Volle Fassung kürzt nichts.
    assert!(!md.contains("Zeichen gekürzt"));
}

#[test]
fn export_markdown_kuerzt_ohne_full() {
    let mut m = memory_mit_werkzeuglauf();
    m.add(json!({"role":"tool","tool_call_id":"c2","content":"x".repeat(5000)}));
    let kurz = m.to_markdown(false);
    assert!(kurz.contains("Zeichen gekürzt"), "{kurz}");
    assert!(kurz.len() < 3000, "Kurzfassung war {} Zeichen", kurz.len());
    // Voll bleibt vollständig.
    assert!(m.to_markdown(true).contains(&"x".repeat(5000)));
}

/// Ein Tool-Ergebnis, das selbst ``` enthält (z. B. eine gelesene
/// Markdown-Datei), darf den umschließenden Code-Block nicht aufbrechen.
#[test]
fn export_markdown_verschachtelt_code_zaeune() {
    let mut m = ShortTermMemory::new(None);
    m.add_user("lies readme");
    m.add(json!({"role":"tool","tool_call_id":"c1",
                 "content":"# Titel\n```rust\nfn main() {}\n```\nEnde"}));
    let md = m.to_markdown(true);
    // Der äußere Zaun ist länger als der innere und der Inhalt bleibt drin.
    assert!(md.contains("````"), "{md}");
    assert!(md.contains("fn main() {}"), "{md}");
}

/// `/undo` nimmt Datei-Änderungen zurück: eine neu angelegte Datei wird
/// gelöscht, eine überschriebene bekommt ihren alten Inhalt zurück — in
/// umgekehrter Reihenfolge.
#[test]
fn checkpoints_nehmen_dateiaenderungen_zurueck() {
    let dir = std::env::temp_dir().join(format!("agentkit_undo_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    std::fs::write(dir.join("alt.txt"), "urspruenglich").unwrap();

    assert_eq!(tools.checkpoint_count(), 0);
    tools.write_file("neu.txt", "frisch").unwrap();
    tools.write_file("alt.txt", "ueberschrieben").unwrap();
    assert_eq!(tools.checkpoint_count(), 2);
    assert_eq!(tools.checkpoint_paths(), vec!["alt.txt", "neu.txt"]);

    // Jüngste zuerst: alt.txt bekommt seinen Inhalt zurück.
    assert!(tools.undo_last().unwrap().contains("wiederhergestellt"));
    assert_eq!(
        std::fs::read_to_string(dir.join("alt.txt")).unwrap(),
        "urspruenglich"
    );
    assert!(dir.join("neu.txt").exists(), "noch nicht dran");

    // Dann neu.txt — die gab es vorher nicht, wird also gelöscht.
    assert!(tools.undo_last().unwrap().contains("gelöscht"));
    assert!(!dir.join("neu.txt").exists());

    assert!(tools.undo_last().is_none(), "Stapel ist leer");
    std::fs::remove_dir_all(&dir).ok();
}

/// Der Undo-Stapel ist gedeckelt: ein langer Lauf darf nicht jede Vorversion
/// bis zum Prozessende im Speicher halten. Die ältesten Einträge fallen raus,
/// die jüngsten bleiben rücknehmbar.
#[test]
fn checkpoint_stapel_ist_gedeckelt() {
    let dir = std::env::temp_dir().join(format!("agentkit_undocap_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);

    // Deutlich mehr Änderungen als der Deckel zulässt.
    for i in 0..200 {
        tools.write_file(&format!("f{i}.txt"), "inhalt").unwrap();
    }
    let n = tools.checkpoint_count();
    assert!(n <= 50, "Stapel unbegrenzt gewachsen: {n}");

    // Die JÜNGSTE Änderung ist noch da — gedeckelt heißt nicht nutzlos.
    assert_eq!(tools.checkpoint_paths().first().unwrap(), "f199.txt");
    assert!(tools.undo_last().unwrap().contains("gelöscht"));
    assert!(!dir.join("f199.txt").exists());

    std::fs::remove_dir_all(&dir).ok();
}

/// Auch wenige, aber sehr große Dateien dürfen den Stapel nicht aufblähen —
/// dafür gibt es neben der Anzahl- die Byte-Grenze.
#[test]
fn checkpoint_stapel_deckelt_auch_grosse_dateien() {
    let dir = std::env::temp_dir().join(format!("agentkit_undobytes_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);

    // 20 × ~0,9 MB Vorversion = weit über der Byte-Grenze, aber unter der
    // Anzahl-Grenze: nur die Byte-Grenze kann hier greifen.
    let gross = "x".repeat(900 * 1024);
    for i in 0..20 {
        let name = format!("g{i}.txt");
        std::fs::write(dir.join(&name), &gross).unwrap();
        tools.write_file(&name, "klein").unwrap();
    }
    let n = tools.checkpoint_count();
    assert!(n < 20, "Byte-Grenze hat nicht gegriffen: {n} Einträge");

    std::fs::remove_dir_all(&dir).ok();
}

/// Ein `edit_file`, das gar nichts ändert (Muster nicht gefunden oder
/// mehrdeutig), darf KEINEN Checkpoint hinterlassen — sonst nähme `/undo`
/// eine Änderung zurück, die nie stattgefunden hat.
#[test]
fn abgelehnter_edit_erzeugt_keinen_checkpoint() {
    let dir = std::env::temp_dir().join(format!("agentkit_undo2_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    std::fs::write(dir.join("d.txt"), "eins zwei zwei").unwrap();

    // Muster gibt es nicht.
    assert!(tools
        .edit_file("d.txt", "drei", "x")
        .unwrap()
        .contains("ERROR"));
    assert_eq!(tools.checkpoint_count(), 0);
    // Muster ist mehrdeutig.
    assert!(tools
        .edit_file("d.txt", "zwei", "x")
        .unwrap()
        .contains("ERROR"));
    assert_eq!(tools.checkpoint_count(), 0);

    // Der echte Edit dagegen schon.
    tools.edit_file("d.txt", "eins", "drei").unwrap();
    assert_eq!(tools.checkpoint_count(), 1);
    tools.undo_last().unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("d.txt")).unwrap(),
        "eins zwei zwei"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Lenkt `AGENTKIT_HOME` auf ein leeres, test-eigenes Verzeichnis um und gibt es
/// zurück. **Jeder** Test, der Projekt-Instruktionen lädt, muss das zuerst
/// aufrufen: `load_project_instructions` liest auch `<config_dir>/AGENTS.md`,
/// und ohne die Umlenkung hinge das Ergebnis daran, ob die Entwicklerin
/// zufällig eine globale Datei hat.
///
/// Der zurückgegebene Guard serialisiert diese Tests gegeneinander — eine
/// Umgebungsvariable ist prozessweit, und die Tests laufen parallel. Ohne ihn
/// sah ein Test das globale `AGENTS.md`, das ein anderer gerade angelegt hatte.
/// Vergiftung wird bewusst ignoriert: ein fehlgeschlagener Test soll die
/// übrigen mit seiner eigenen Meldung scheitern lassen, nicht mit „poisoned".
fn isoliertes_home(name: &str) -> (std::path::PathBuf, std::sync::MutexGuard<'static, ()>) {
    static ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let guard = ENV_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("agentkit_home_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("AGENTKIT_HOME", &dir);
    (dir, guard)
}

/// `AGENTS.md` im Workspace landet im System-Prompt — sonst wäre die
/// Datei stille Dekoration. Eine leere Datei zählt als nicht vorhanden.
/// EIN System-Prompt: `--system` ERSETZT den eingebauten, es hängt nicht an.
///
/// Vorher war er die letzte von fünf Schichten. Das las sich harmlos, war es
/// aber nicht: Im Benchmark-Harness stand am Ende ein Prompt mit „the following
/// rules override everything above" — zwei Regelwerke im selben Text, die
/// einander widersprachen. Wer den Prompt von außen setzt, setzt ihn ganz;
/// diese eine Regel muss man sich merken können.
#[test]
fn ein_eigener_system_prompt_ersetzt_den_eingebauten() {
    let (_home, _env) = isoliertes_home("sysprompt");
    let dir = std::env::temp_dir().join(format!("agentkit_sysprompt_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();
    // Projekt-Instruktionen liegen bereit — auch sie dürfen nicht durchsickern.
    // Mit Leitplanke: die ist KEINE Arbeitsanweisung und muss deshalb bleiben.
    std::fs::write(
        dir.join(agentkit::PROJECT_INSTRUCTIONS),
        "---\ndeny: git push\n---\n\nPROJEKTREGEL",
    )
    .unwrap();

    let bauen = |system: Option<&str>| {
        let cfg = agentkit::CodingAgentConfig {
            workspace: ws,
            strategy: Strategy::Plain,
            max_steps: 4,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &[],
            allow_read: &[],
            memory: None,
            subagents: true,
            system,
            tool_system: Some("## Wissensgraph\n\nDir steht ein Graph zur Verfügung."),
            verify: false,
            shell_timeout: 5,
            dry_run: false,
            extra_tools: None,
            helper_ctx_budget: None,
            project_instructions: true,
        };
        let (agent, ..) = agentkit::build_coding_agent(
            Arc::new(FakeLlm::new(vec![])),
            &cfg,
            Arc::new(|_: &str| true),
            Arc::new(agentkit::McpHub::empty()),
        );
        agent.memory.messages[0]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // Ohne eigenen Prompt: der eingebaute, samt Sub-Agenten-Block und Projektregel.
    let eingebaut = bauen(None);
    assert!(
        eingebaut.contains("erfahrener Software-Entwickler"),
        "{eingebaut}"
    );
    assert!(eingebaut.contains("PROJEKTREGEL"), "{eingebaut}");

    // Mit eigener Anweisung: NUR diese. Nichts von der eingebauten, nichts vom
    // Projekt — sie steht am Anfang, danach folgen nur Werkzeug-Erklärungen.
    let eigen = bauen(Some(
        "Du bist eine Extraktionsstufe. Antworte nur mit JSON.",
    ));
    assert!(eigen.starts_with("Du bist eine Extraktionsstufe. Antworte nur mit JSON."));
    assert!(!eigen.contains("erfahrener Software-Entwickler"), "{eigen}");
    assert!(!eigen.contains("PROJEKTREGEL"), "{eigen}");

    // Werkzeug-Erklärungen überleben BEIDE Wege: sie sagen, was da IST, nicht
    // wie gearbeitet wird. Genau hier ging es einmal schief — die
    // Frontend-Blöcke (Schwarm, Graph) liefen über dasselbe Feld und
    // verdrängten beim Umstieg die ganze Coding-Anleitung. Im Trace stand als
    // System-Prompt dann nur noch Schwarm und Graph.
    assert!(eingebaut.contains("Wissensgraph"), "{eingebaut}");
    assert!(eigen.contains("Wissensgraph"), "{eigen}");

    // Dasselbe gilt für die Leitplanken: sie beschreiben, was `run_shell` TUT,
    // und werden durchgesetzt, egal wer die Arbeitsanweisung schreibt. Stünden
    // sie nicht im Prompt, liefe der Agent blind in die Sperre.
    assert!(eingebaut.contains("git push"), "{eingebaut}");
    assert!(eigen.contains("git push"), "{eigen}");

    // Leerraum zählt nicht als eigene Anweisung — sonst stünde der Agent ohne da.
    assert!(bauen(Some("   \n ")).contains("erfahrener Software-Entwickler"));

    std::fs::remove_dir_all(&dir).ok();
}

/// Baut einen Coding-Agenten für einen Workspace und gibt seinen System-Prompt
/// zurück. `project_instructions` ist der einzige Knopf, der hier interessiert.
fn system_prompt_fuer(ws: &str, project_instructions: bool) -> String {
    let cfg = agentkit::CodingAgentConfig {
        workspace: ws,
        strategy: Strategy::Plain,
        max_steps: 4,
        skills: None,
        agents: None,
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: false,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 5,
        dry_run: false,
        extra_tools: None,
        helper_ctx_budget: None,
        project_instructions,
    };
    let (agent, ..) = agentkit::build_coding_agent(
        Arc::new(FakeLlm::new(vec![])),
        &cfg,
        Arc::new(|_: &str| true),
        Arc::new(agentkit::McpHub::empty()),
    );
    agent.memory.messages[0]["content"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `--agents` nimmt wie `--skills` mehrere Verzeichnisse mit `;`. Bei gleichem
/// Rollennamen gewinnt das später genannte — dort stehen die ausdrücklichen
/// Verzeichnisse hinter denen installierter Plugins.
#[test]
fn agents_laedt_mehrere_verzeichnisse_und_das_letzte_gewinnt() {
    let dir = std::env::temp_dir().join(format!("agentkit_agents_multi_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    for (sub, name, text) in [
        ("plugin", "leser", "aus dem Plugin"),
        ("plugin", "pruefer", "nur im Plugin"),
        ("eigen", "leser", "ausdrücklich"),
    ] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
        std::fs::write(
            dir.join(sub).join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: x\n---\n\n{text}\n"),
        )
        .unwrap();
    }
    let agents = format!(
        "{};{}",
        dir.join("plugin").display(),
        dir.join("eigen").display()
    );
    let ws = dir.to_str().unwrap();
    let cfg = agentkit::CodingAgentConfig {
        workspace: ws,
        strategy: Strategy::Plain,
        max_steps: 4,
        skills: None,
        agents: Some(&agents),
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: true,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 5,
        dry_run: false,
        extra_tools: None,
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let (_, _, _, roles, ..) = agentkit::build_coding_agent(
        Arc::new(FakeLlm::new(vec![])),
        &cfg,
        Arc::new(|_: &str| true),
        Arc::new(agentkit::McpHub::empty()),
    );
    let system = |n: &str| roles.iter().find(|r| r.name == n).map(|r| r.system.clone());
    assert_eq!(system("leser").as_deref(), Some("ausdrücklich"));
    assert_eq!(system("pruefer").as_deref(), Some("nur im Plugin"));
    assert!(system("explorer").is_some(), "eingebaute Rollen bleiben");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn projekt_instruktionen_landen_im_system_prompt() {
    let (_home, _env) = isoliertes_home("proj");
    let dir = std::env::temp_dir().join(format!("agentkit_proj_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();
    let datei = dir.join(agentkit::PROJECT_INSTRUCTIONS);

    // Ohne Datei: nichts im Prompt.
    assert!(agentkit::load_project_instructions(ws).is_none());

    // Leer bzw. nur Leerraum zählt nicht.
    std::fs::write(&datei, "   \n\n").unwrap();
    assert!(agentkit::load_project_instructions(ws).is_none());

    std::fs::write(&datei, "Immer auf Deutsch antworten.").unwrap();
    let instr = agentkit::load_project_instructions(ws).expect("Datei da, also Some");
    assert!(instr.text.contains("Immer auf Deutsch antworten."));
    assert_eq!(instr.sources, vec![datei.clone()]);
    assert!(
        instr.guardrails.is_empty(),
        "kein Frontmatter, keine Regeln"
    );

    // Und der gebaute Agent trägt sie im System-Prompt — mit ihrer Herkunft,
    // damit bei zwei Dateien ablesbar bleibt, welche Regel woher kommt.
    let sys = system_prompt_fuer(ws, true);
    assert!(sys.contains("Immer auf Deutsch antworten."), "{sys}");
    assert!(sys.contains(agentkit::PROJECT_INSTRUCTIONS), "{sys}");

    std::fs::remove_dir_all(&dir).ok();
}

/// Die persönliche `AGENTS.md` aus dem Konfigurationsverzeichnis gilt überall,
/// die des Projekts steht dahinter — bei Widerspruch gewinnt damit das Projekt,
/// weil das Modell die spätere Anweisung liest.
#[test]
fn globale_projekt_instruktionen_stehen_vor_denen_des_projekts() {
    let (home, _env) = isoliertes_home("global");
    let dir = std::env::temp_dir().join(format!("agentkit_global_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();

    let global = home.join(agentkit::PROJECT_INSTRUCTIONS);
    std::fs::write(&global, "---\ndeny: rm -rf\n---\n\nGLOBALREGEL").unwrap();
    std::fs::write(
        dir.join(agentkit::PROJECT_INSTRUCTIONS),
        "---\ndeny: git push\nallow: cargo\n---\n\nPROJEKTREGEL",
    )
    .unwrap();

    let instr = agentkit::load_project_instructions(ws).expect("beide Dateien da");
    let g = instr.text.find("GLOBALREGEL").expect("global im Text");
    let p = instr.text.find("PROJEKTREGEL").expect("Projekt im Text");
    assert!(g < p, "global zuerst, Projekt gewinnt: {}", instr.text);
    assert_eq!(instr.sources.len(), 2);

    // Leitplanken sind die VEREINIGUNG — ein Projekt darf eine Sperre, die du
    // dir global gesetzt hast, nicht aufweichen.
    assert_eq!(instr.guardrails.deny, vec!["rm -rf", "git push"]);
    assert_eq!(instr.guardrails.allow, vec!["cargo"]);

    std::fs::remove_file(&global).ok();
    std::fs::remove_dir_all(&dir).ok();
}

/// Das Frontmatter trägt die Leitplanken — es darf nicht als Arbeitsanweisung
/// im Prompt landen. Sonst läse das Modell `deny: git push` als Prosa und
/// hielte es für einen Vorschlag.
#[test]
fn frontmatter_landet_nicht_im_prompt_body() {
    let (_home, _env) = isoliertes_home("fm");
    let dir = std::env::temp_dir().join(format!("agentkit_fm_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();
    std::fs::write(
        dir.join(agentkit::PROJECT_INSTRUCTIONS),
        "---\ndeny: git push\n---\n\nNur Deutsch.",
    )
    .unwrap();

    let instr = agentkit::load_project_instructions(ws).unwrap();
    assert!(!instr.text.contains("deny:"), "{}", instr.text);
    assert!(instr.text.contains("Nur Deutsch."));
    assert_eq!(instr.guardrails.deny, vec!["git push"]);

    // Eine Datei mit NUR Frontmatter ist gültig: sie trägt Regeln, nur keinen Text.
    std::fs::write(
        dir.join(agentkit::PROJECT_INSTRUCTIONS),
        "---\ndeny: git push\n---\n",
    )
    .unwrap();
    let nur_regeln = agentkit::load_project_instructions(ws).expect("Regeln zählen");
    assert!(nur_regeln.text.is_empty());
    assert_eq!(nur_regeln.guardrails.deny, vec!["git push"]);

    std::fs::remove_dir_all(&dir).ok();
}

/// `--no-project-instructions` schaltet BEIDES ab — Prompt-Anteil und
/// Leitplanken. Daran hängt die Vergleichbarkeit der Benchmark-Läufe.
#[test]
fn ohne_projekt_instruktionen_wird_nichts_geladen() {
    let (_home, _env) = isoliertes_home("noproj");
    let dir = std::env::temp_dir().join(format!("agentkit_noproj_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_str().unwrap();
    std::fs::write(
        dir.join(agentkit::PROJECT_INSTRUCTIONS),
        "---\ndeny: git push\n---\n\nPROJEKTREGEL",
    )
    .unwrap();

    let sys = system_prompt_fuer(ws, false);
    assert!(!sys.contains("PROJEKTREGEL"), "{sys}");
    assert!(!sys.contains("git push"), "{sys}");

    // Gegenprobe: mit dem Standardwert ist beides da.
    let mit = system_prompt_fuer(ws, true);
    assert!(mit.contains("PROJEKTREGEL"), "{mit}");
    assert!(mit.contains("git push"), "{mit}");

    std::fs::remove_dir_all(&dir).ok();
}

/// `deny` lehnt ab, OHNE zu fragen — auch wenn der Freigabe-Callback alles
/// erlaubt (`-y`). Genau das ist der Unterschied zwischen einer Leitplanke und
/// einer Bequemlichkeit: `-y` steckt im Callback, die Sperre davor.
#[test]
fn leitplanke_deny_lehnt_ab_auch_bei_freigabe_von_allem() {
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir().join(format!("agentkit_deny_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();

    let gefragt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let z = gefragt.clone();
    let coding = agentkit::CodingTools::with_approve(
        dir.to_str().unwrap(),
        true,
        Arc::new(move |_: &str| {
            z.fetch_add(1, Ordering::SeqCst);
            true // das `-y`-Äquivalent: erlaubt alles
        }),
        5,
    )
    .with_guardrails(agentkit::Guardrails {
        deny: vec!["git push".to_string()],
        allow: Vec::new(),
    });

    let out = coding.run_shell("git push --force origin main").unwrap();
    assert!(out.contains("Leitplanke"), "{out}");
    assert!(out.contains("git push"), "{out}");
    assert_eq!(
        gefragt.load(Ordering::SeqCst),
        0,
        "gesperrt heißt: gar nicht erst fragen"
    );

    // Verkettung hilft nicht: ein Modell, das die Regel umgeht, tut das meist
    // versehentlich hinter einem `&&`.
    let out = coding.run_shell("echo hallo && git push").unwrap();
    assert!(out.contains("Leitplanke"), "{out}");

    // Wortgrenze: `git push` sperrt nicht `git pushd` und nicht `gitk`.
    assert!(!coding
        .run_shell("echo gitk")
        .unwrap()
        .contains("Leitplanke"));

    std::fs::remove_dir_all(&dir).ok();
}

/// `allow` spart die Rückfrage — der Callback wird gar nicht erst gerufen.
/// Und `deny` schlägt `allow`, sonst höbe ein weites `allow: git` ein
/// gezieltes `deny: git push` auf.
#[test]
fn leitplanke_allow_spart_die_rueckfrage_und_deny_schlaegt_sie() {
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir().join(format!("agentkit_allow_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();

    let gefragt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let z = gefragt.clone();
    let coding = agentkit::CodingTools::with_approve(
        dir.to_str().unwrap(),
        true,
        Arc::new(move |_: &str| {
            z.fetch_add(1, Ordering::SeqCst);
            false // würde ablehnen — darf hier gar nicht drankommen
        }),
        5,
    )
    .with_guardrails(agentkit::Guardrails {
        deny: vec!["git push".to_string()],
        allow: vec!["echo".to_string(), "git".to_string()],
    });

    let out = coding.run_shell("echo freigegeben").unwrap();
    assert!(out.contains("freigegeben"), "{out}");
    assert_eq!(gefragt.load(Ordering::SeqCst), 0, "allow fragt nicht");

    // `allow: git` deckt `git push` mit ab — die Sperre gewinnt trotzdem.
    let out = coding.run_shell("git push").unwrap();
    assert!(out.contains("Leitplanke"), "{out}");
    assert_eq!(gefragt.load(Ordering::SeqCst), 0);

    // Was weder erlaubt noch gesperrt ist, geht wie bisher an den Callback.
    let out = coding.run_shell("cargo build").unwrap();
    assert!(out.contains("ABGELEHNT vom Benutzer"), "{out}");
    assert_eq!(gefragt.load(Ordering::SeqCst), 1);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn turn_starts_findet_die_user_nachrichten() {
    let mut m = memory_mit_werkzeuglauf();
    assert_eq!(m.turn_starts(), vec![1]); // Index 0 ist der System-Prompt
    m.add_user("und mal 4?");
    assert_eq!(m.turn_starts(), vec![1, 5]);
    assert!(ShortTermMemory::new(None).turn_starts().is_empty());
}

/// `/rewind n` schneidet VOR Zug n ab: der Zug und alles danach fällt weg,
/// der System-Prompt und die früheren Züge bleiben.
#[test]
fn rewind_schneidet_vor_dem_zug_ab() {
    let mut m = memory_mit_werkzeuglauf(); // System + Zug 1 (mit Tool-Lauf)
    m.add_user("und mal 4?");
    m.add(agentkit::to_assistant_dict(Some("Das sind 20."), &[]));
    assert_eq!(m.messages.len(), 7);

    // Vor Zug 2 zurück: die letzten beiden Nachrichten fallen weg.
    assert_eq!(m.rewind_to_turn(2), Some(2));
    assert_eq!(m.messages.len(), 5);
    assert_eq!(m.turn_starts(), vec![1]);
    assert_eq!(m.messages[0]["role"], "system");

    // Vor Zug 1: nur der System-Prompt bleibt stehen.
    assert_eq!(m.rewind_to_turn(1), Some(4));
    assert_eq!(m.messages.len(), 1);
    assert_eq!(m.messages[0]["role"], "system");
}

#[test]
fn rewind_auf_unbekannten_zug_aendert_nichts() {
    let mut m = memory_mit_werkzeuglauf();
    let vorher = m.messages.len();
    assert_eq!(m.rewind_to_turn(9), None);
    assert_eq!(m.rewind_to_turn(0), None); // Züge sind 1-basiert
    assert_eq!(m.messages.len(), vorher);
}

/// Der gesicherte Ast von `/fork` muss sich wieder als Session laden lassen —
/// sonst wäre das Wegbranchen eine Einbahnstraße.
#[test]
fn fork_ast_ist_wieder_ladbar() {
    let ast = std::env::temp_dir().join(format!("agentkit_fork_{}.json", std::process::id()));
    let ast = ast.to_str().unwrap();

    let mut m = memory_mit_werkzeuglauf();
    m.add_user("und mal 4?");
    let voll = m.messages.len();
    m.save(ast).unwrap();
    m.rewind_to_turn(2).unwrap();
    assert!(m.messages.len() < voll);

    let geladen = ShortTermMemory::load(ast).unwrap();
    assert_eq!(geladen.messages.len(), voll);
    assert_eq!(geladen.turn_starts().len(), 2);
    std::fs::remove_file(ast).ok();
}

/// Ohne ctxman geht der Rewind über die Agenten-Ebene durch; mit aktivem
/// ctxman lehnt er ab, statt nur den Spiegel zu kürzen (siehe
/// `Agent::rewind_to_turn`). Hier der Normalfall — der ctxman-Fall braucht
/// das Feature und steht in den ctxman-Tests.
#[test]
fn agent_rewind_kuerzt_ohne_ctxman() {
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![])))
        .strategy(Strategy::Plain)
        .system("sys")
        .build();
    agent.memory.add_user("erste frage");
    agent
        .memory
        .add(agentkit::to_assistant_dict(Some("a"), &[]));
    agent.memory.add_user("zweite frage");

    assert_eq!(
        agent.rewind_to_turn(2),
        agentkit::RewindOutcome::Done(1),
        "Zug 2 besteht nur aus der User-Nachricht"
    );
    assert_eq!(agent.memory.turn_starts().len(), 1);
    assert_eq!(agent.rewind_to_turn(9), agentkit::RewindOutcome::NoSuchTurn);
    assert!(!agent.context_managed());
}

/// Die Zug-Nummern in `/export` und `/rewind` MÜSSEN dieselben sein: wer
/// „Zug 3" im Export liest, tippt `/rewind 3`. Beide leiten die Nummerierung
/// getrennt her (Zähler im Renderer, `turn_starts` im Speicher) — hier
/// festgenagelt, damit sie nicht auseinanderlaufen.
#[test]
fn export_und_rewind_zaehlen_zuege_gleich() {
    let mut m = memory_mit_werkzeuglauf();
    m.add_user("und mal 4?");
    m.add(agentkit::to_assistant_dict(Some("20."), &[]));
    m.add_user("und durch 2?");

    let md = m.to_markdown(true);
    let ueberschriften = md.matches("## Zug ").count();
    assert_eq!(ueberschriften, m.turn_starts().len());
    for n in 1..=m.turn_starts().len() {
        assert!(
            md.contains(&format!("## Zug {n} · Du")),
            "Zug {n} fehlt:\n{md}"
        );
    }
}

/// `/compact <hinweis>` muss den Hinweis wirklich in den Summarize-Prompt
/// tragen — sonst wäre das Argument reine Dekoration.
#[test]
fn compact_hinweis_landet_im_prompt() {
    use std::sync::Mutex;

    #[derive(Default)]
    struct PromptSpion {
        gesehen: Mutex<Vec<String>>,
    }
    impl agentkit::Llm for PromptSpion {
        fn complete(
            &self,
            messages: &[Value],
            _tools: Option<&[Value]>,
        ) -> Result<agentkit::Message, String> {
            self.gesehen
                .lock()
                .unwrap()
                .push(messages[0]["content"].as_str().unwrap_or("").to_string());
            Ok(agentkit::Message {
                content: Some("Zusammenfassung".to_string()),
                tool_calls: Vec::new(),
            })
        }
        fn stream(
            &self,
            _messages: &[Value],
            _tools: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            Err("nicht benutzt".to_string())
        }
    }

    let mut mem = ShortTermMemory::new(Some("sys"));
    for i in 0..8 {
        mem.add_user(&format!("frage {i}"));
    }
    let spion = PromptSpion::default();
    assert!(mem.compact_with_hint(&spion, 4, Some("behalte die API-Details")));
    let prompt = &spion.gesehen.lock().unwrap()[0];
    assert!(prompt.contains("behalte die API-Details"), "{prompt}");

    // Ohne Hinweis bleibt der Prompt der alte (kein leeres "Achte dabei").
    let mut mem2 = ShortTermMemory::new(Some("sys"));
    for i in 0..8 {
        mem2.add_user(&format!("frage {i}"));
    }
    let spion2 = PromptSpion::default();
    mem2.compact_with_hint(&spion2, 4, None);
    assert!(!spion2.gesehen.lock().unwrap()[0].contains("Achte dabei"));
}

/// `/compact` verdichtet auf Kommando, auch wenn das Budget noch nicht
/// erreicht ist — sonst hätte der Befehl keinen Sinn.
#[test]
fn agent_compact_now_verdichtet_ohne_budget_druck() {
    let llm = Arc::new(FakeLlm::new(vec![]));
    let mut agent = Agent::builder(llm)
        .strategy(Strategy::Plain)
        .system("sys")
        .token_budget(1_000_000) // weit weg vom Druck
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("frage {i}"));
    }
    let vorher = agent.memory.messages.len();
    assert!(agent.compact_now(None));
    assert!(agent.memory.messages.len() < vorher);
    // System-Prompt überlebt.
    assert_eq!(agent.memory.messages[0]["role"], "system");
}

#[test]
fn short_term_compaction_keeps_system_and_tail() {
    let mut mem = ShortTermMemory::new(Some("SYS"));
    for i in 0..10 {
        mem.add(json!({"role":"user","content":format!("nachricht {i}")}));
    }
    let llm = FakeLlm::new(vec![]);
    let compacted = mem.compact(&llm, 3);
    assert!(compacted);
    assert_eq!(mem.messages[0], json!({"role":"system","content":"SYS"}));
    assert_eq!(mem.messages[1]["role"], "system"); // Compaction-Notiz
    assert_eq!(mem.messages.last().unwrap()["content"], "nachricht 9");
    assert_eq!(mem.messages.len(), 1 + 1 + 3);
}

#[test]
fn long_term_memory_roundtrip() {
    let dir = std::env::temp_dir().join(format!("agentkit_ltm_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mem.jsonl");
    let p = path.to_str().unwrap();
    let ltm = LongTermMemory::new(p);
    ltm.remember("Rudi mag Kaffee am Morgen", vec![]);
    ltm.remember("Das Projekt heißt fsod", vec![]);
    assert!(ltm.recall("kaffee", 3).contains("Kaffee"));
    // Persistenz: neue Instanz liest die Datei.
    let again = LongTermMemory::new(p);
    assert_eq!(again.len(), 2);
    let mut reg = ToolRegistry::new();
    ltm.register_tools(&mut reg);
    assert!(reg.has("remember") && reg.has("recall"));
    std::fs::remove_dir_all(&dir).ok();
}

// ----------------------------------------------------------------- Events
#[test]
fn eventbus_fans_out_to_all_subscribers() {
    let bus = EventBus::new();
    let a = bus.subscribe();
    let b = bus.subscribe();
    bus.publish(AgentEvent::new("step", EventData::Step { step: 1 }));
    assert_eq!(a.recv().unwrap().data, EventData::Step { step: 1 });
    assert_eq!(b.recv().unwrap().data, EventData::Step { step: 1 });
}

// -------------------------------------------------------------------- MCP
#[test]
fn mcp_tools_to_schemas_works() {
    let tools = vec![
        json!({"name":"add","description":"adds","inputSchema":{"type":"object","properties":{}}}),
    ];
    let out = mcp_tools_to_schemas(&tools);
    assert_eq!(out[0]["function"]["name"], "add");
    assert_eq!(out[0]["type"], "function");
}

#[test]
fn load_mcp_config_parses_servers() {
    let dir = std::env::temp_dir().join(format!("agentkit_mcpcfg_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".mcp.json");
    std::fs::write(
        &path,
        r#"{"mcpServers": {
            "git": {"command": "uvx", "args": ["mcp-server-git", "--repo", "."],
                    "env": {"TOKEN": "x"}},
            "fs":  {"command": "node", "args": ["server.js"], "disabled": true}
        }}"#,
    )
    .unwrap();

    let specs = agentkit::load_mcp_config(path.to_str().unwrap()).unwrap();
    // Alphabetisch sortiert: fs, git.
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].name, "fs");
    assert!(specs[0].disabled);
    assert_eq!(specs[1].name, "git");
    assert_eq!(specs[1].command, "uvx");
    assert_eq!(specs[1].args, vec!["mcp-server-git", "--repo", "."]);
    assert_eq!(specs[1].env, vec![("TOKEN".to_string(), "x".to_string())]);

    // Discovery findet die .mcp.json im "Workspace".
    let found = agentkit::discover_mcp_config(dir.to_str().unwrap());
    assert!(found.is_some());

    // Leerer Hub: register_enabled ist ein No-Op (keine Tools), is_empty stimmt.
    let hub = agentkit::McpHub::empty();
    assert!(hub.is_empty());
    let mut reg = ToolRegistry::new();
    hub.register_enabled(&mut reg);
    assert!(reg.schemas().is_none());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn load_mcp_config_parses_tools_allowlist() {
    let dir = std::env::temp_dir().join(format!("agentkit_mcptools_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".mcp.json");
    std::fs::write(
        &path,
        r#"{"mcpServers": {
            "git": {"command": "uvx", "tools": ["a", "b"]},
            "fs":  {"command": "node"}
        }}"#,
    )
    .unwrap();

    let specs = agentkit::load_mcp_config(path.to_str().unwrap()).unwrap();
    // Alphabetisch sortiert: fs, git.
    let git = specs.iter().find(|s| s.name == "git").unwrap();
    assert_eq!(git.tools, vec!["a".to_string(), "b".to_string()]);
    let fs = specs.iter().find(|s| s.name == "fs").unwrap();
    assert!(fs.tools.is_empty());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn load_mcp_config_rejects_missing_command() {
    let dir = std::env::temp_dir().join(format!("agentkit_mcpbad_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".mcp.json");
    std::fs::write(&path, r#"{"mcpServers": {"x": {"args": []}}}"#).unwrap();
    let err = agentkit::load_mcp_config(path.to_str().unwrap()).unwrap_err();
    assert!(
        err.contains("command"),
        "Fehler nennt fehlendes command: {err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn load_mcp_config_rejects_invalid_server_name() {
    // Ein Leerzeichen im Servernamen würde einen Function-Namen erzeugen
    // (`mcp__<server>__<tool>`), den die OpenAI-API ablehnt — soll früh scheitern.
    let dir = std::env::temp_dir().join(format!("agentkit_mcpname_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".mcp.json");
    std::fs::write(
        &path,
        r#"{"mcpServers": {"mein server": {"command": "uvx"}}}"#,
    )
    .unwrap();
    let err = agentkit::load_mcp_config(path.to_str().unwrap()).unwrap_err();
    assert!(
        err.contains("mein server") || err.contains("Buchstaben"),
        "Fehler nennt ungültigen Namen oder erlaubte Zeichen: {err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ----------------------------------------------------------- Agent-Loop
fn agent_with_tool() -> Agent {
    let mut reg = ToolRegistry::new();
    reg.add(
        "add",
        "Addiert zwei Zahlen.",
        json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
        |args: Value| {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        },
    );
    let turns = vec![
        vec![Chunk::tool(
            0,
            "c1",
            "add",
            &json!({"a":2,"b":3}).to_string(),
        )],
        vec![Chunk::text("Das Ergebnis "), Chunk::text("ist 5.")],
    ];
    Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .build()
}

#[test]
fn agent_runs_tool_then_answers() {
    let mut agent = agent_with_tool();
    let mut events = Vec::new();
    agent.run_cb("Was ist 2+3?", None, |ev| events.push(ev));
    let types: Vec<&str> = events.iter().map(|e| e.etype).collect();
    assert!(types.contains(&TOOL_CALL) && types.contains(&TOOL_RESULT));
    let tr = events.iter().find(|e| e.etype == TOOL_RESULT).unwrap();
    assert_eq!(
        tr.data,
        EventData::ToolResult {
            name: "add".into(),
            result: "5".into()
        }
    );
    let final_ev = events.iter().find(|e| e.etype == FINAL).unwrap();
    assert_eq!(
        final_ev.data,
        EventData::Final("Das Ergebnis ist 5.".into())
    );
}

#[test]
fn agent_run_returns_final_string() {
    let mut agent = agent_with_tool();
    assert_eq!(agent.run("Was ist 2+3?"), "Das Ergebnis ist 5.");
}

#[test]
fn agent_strategy_injects_preamble() {
    let agent = Agent::builder(Arc::new(FakeLlm::new(vec![])))
        .strategy(Strategy::Plan)
        .system("Sei knapp.")
        .build();
    let sys = agent.memory.messages[0]["content"].as_str().unwrap();
    assert!(sys.contains("Plan-and-Execute") && sys.contains("Sei knapp."));
}

#[test]
fn agent_cancel_before_start() {
    let mut agent = agent_with_tool();
    let cancel = new_cancel();
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut events = Vec::new();
    agent.run_cb("egal", Some(&cancel), |ev| events.push(ev));
    assert_eq!(events[0].etype, "cancelled");
}

#[test]
fn agent_run_on_bus_emits_done() {
    let mut agent = agent_with_tool();
    let bus = EventBus::new();
    let q = bus.subscribe();
    agent.run_on_bus("Was ist 2+3?", &bus, 7, None, "");
    let mut seen = Vec::new();
    while let Ok(ev) = q.try_recv() {
        seen.push(ev);
    }
    assert_eq!(seen.last().unwrap().etype, DONE);
    assert!(seen.iter().all(|e| e.task_id == 7));
}

// ------------------------------------- Ereignisfolge eines Laufs (Charakterisierung)
//
// Die folgenden Tests schreiben die GANZE Ereignisfolge eines Laufs fest — Typ
// und tragende Daten in Reihenfolge. Frontends, Trace und Betrachter lesen genau
// diesen Strom; ein Umbau des Loops muss ihn unverändert lassen.

/// Kurzform eines Ereignisses für den Vergleich ganzer Folgen. Kontext-Datensätze
/// tragen nur Schritt und Zähler, ctxman-Ereignisse nur ihre Typen — ihr übriger
/// Inhalt hat eigene Tests.
fn kurzform(ev: &AgentEvent) -> String {
    let id = &ev.call_id;
    match &ev.data {
        EventData::Step { step } => format!("step {step}"),
        EventData::TextDelta(t) => format!("text_delta {t}"),
        EventData::ToolCall { name, args } => format!("tool_call [{id}] {name} {args}"),
        EventData::ToolResult { name, result } => format!("tool_result [{id}] {name} {result}"),
        EventData::Error { name, error } => {
            format!("error [{id}] {} {error}", name.as_deref().unwrap_or("-"))
        }
        EventData::Final(t) => format!("final {t}"),
        EventData::Cancelled { where_ } => format!("cancelled {where_}"),
        EventData::Structured { kind, payload } if kind == agentkit::CONTEXT_SNAPSHOT => format!(
            "context_snapshot step={} von={} gesamt={}",
            payload
                .get("step")
                .map_or("ende".to_string(), Value::to_string),
            payload["messages_from"],
            payload["messages_total"]
        ),
        EventData::Structured { kind, payload } if kind == agentkit::CTX_EVENTS => {
            let typen: Vec<&str> = payload["events"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["event_type"].as_str())
                .collect();
            format!("ctx_events step={} {}", payload["step"], typen.join(","))
        }
        EventData::Done => "done".to_string(),
        andere => format!("{} {andere:?}", ev.etype),
    }
}

/// Alle bisher publizierten Ereignisse in Kurzform. Prüft nebenbei den Umschlag:
/// jedes Ereignis des Laufs trägt `task_id` und `source` des Aufrufs.
fn kurzfolge(
    rx: &std::sync::mpsc::Receiver<AgentEvent>,
    task_id: i64,
    source: &str,
) -> Vec<String> {
    rx.try_iter()
        .map(|ev| {
            assert_eq!(ev.task_id, task_id, "{ev:?}");
            assert_eq!(ev.source, source, "{ev:?}");
            kurzform(&ev)
        })
        .collect()
}

#[test]
fn ereignisfolge_eines_laufs_mit_tool_zug() {
    let mut agent = agent_with_tool();
    let bus = EventBus::new();
    let rx = bus.subscribe();
    let antwort = agent.run_on_bus("Was ist 2+3?", &bus, 7, None, "lead");

    assert_eq!(antwort, "Das Ergebnis ist 5.");
    assert_eq!(
        kurzfolge(&rx, 7, "lead"),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            r#"tool_call [c1] add {"a":2,"b":3}"#,
            "tool_result [c1] add 5",
            "step 2",
            "context_snapshot step=2 von=1 gesamt=3",
            "text_delta Das Ergebnis ",
            "text_delta ist 5.",
            "final Das Ergebnis ist 5.",
            "context_snapshot step=ende von=3 gesamt=4",
            "done",
        ]
    );
}

/// Zwei Aufrufe in EINEM Zug, nebenläufig ausgeführt: erst alle `tool_call`,
/// dann alle `tool_result` — beide in der Reihenfolge, in der das Modell sie
/// vergab, nicht in der, in der die Threads fertig werden.
#[test]
fn ereignisfolge_mit_zwei_parallelen_aufrufen() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "doppelt",
        "Verdoppelt x.",
        json!({"type":"object","properties":{"x":{"type":"integer"}}}),
        |args: Value| Ok((args["x"].as_i64().unwrap_or(0) * 2).to_string()),
    );
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "p0", "doppelt", r#"{"x":1}"#),
            Chunk::tool(1, "p1", "doppelt", r#"{"x":2}"#),
        ],
        vec![Chunk::text("2 und 4")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(reg)
        .strategy(Strategy::Plain)
        .parallel_tools(true)
        .build();
    let bus = EventBus::new();
    let rx = bus.subscribe();
    let antwort = agent.run_on_bus("verdopple", &bus, -1, None, "");

    assert_eq!(antwort, "2 und 4");
    assert_eq!(
        kurzfolge(&rx, -1, ""),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            r#"tool_call [p0] doppelt {"x":1}"#,
            r#"tool_call [p1] doppelt {"x":2}"#,
            "tool_result [p0] doppelt 2",
            "tool_result [p1] doppelt 4",
            "step 2",
            "context_snapshot step=2 von=1 gesamt=4",
            "text_delta 2 und 4",
            "final 2 und 4",
            "context_snapshot step=ende von=4 gesamt=5",
            "done",
        ]
    );
}

/// Der Verbrauch, den der Provider am Stream-Ende meldet, wird je Modell-Call
/// genau einmal als `token_usage`-Event weitergereicht — und landet so im
/// Trace in der Form `{"token_usage": {...}}`, die agentkit-viz liest.
#[test]
fn token_usage_wird_je_call_gemeldet() {
    use agentkit::{Usage, TOKEN_USAGE};
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "c1", "add", r#"{"a":2,"b":3}"#),
            Chunk::usage(100, 10, 0),
        ],
        vec![Chunk::text("Das ist 5."), Chunk::usage(130, 5, 100)],
    ]));
    let mut reg = ToolRegistry::new();
    reg.add("add", "Addiert.", json!({"type":"object"}), |_| {
        Ok("5".into())
    });
    let mut agent = Agent::new(llm, reg);
    let mut usages = Vec::new();
    agent.run_cb("2+3?", None, |ev| {
        if let EventData::TokenUsage(u) = ev.data {
            assert_eq!(ev.etype, TOKEN_USAGE);
            usages.push(u);
        }
    });
    assert_eq!(
        usages,
        vec![
            Usage {
                input_tokens: 100,
                output_tokens: 10,
                cached_input_tokens: 0
            },
            Usage {
                input_tokens: 130,
                output_tokens: 5,
                cached_input_tokens: 100
            },
        ]
    );
    let mut summe = Usage::default();
    usages.iter().for_each(|u| summe.add(u));
    assert_eq!(summe.total(), 245);
    assert_eq!(
        serde_json::to_value(EventData::TokenUsage(usages[1])).unwrap(),
        json!({"token_usage": {"input_tokens": 130, "output_tokens": 5, "cached_input_tokens": 100}})
    );
}

// ---------------------------------------------------------------- Planning
#[test]
fn plan_update_and_render() {
    let plan = Plan::new();
    let out = plan.update(vec![
        Step {
            step: "Code schreiben".into(),
            status: "done".into(),
        },
        Step {
            step: "Tests".into(),
            status: "in_progress".into(),
        },
        Step {
            step: "Aufräumen".into(),
            status: "pending".into(),
        },
    ]);
    assert!(out.contains("[x] 1. Code schreiben"));
    assert!(out.contains("[~] 2. Tests"));
    assert!(out.contains("[ ] 3. Aufräumen"));
}

#[test]
fn plan_registers_tool_and_fires_callback() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let seen = Arc::new(AtomicUsize::new(0));
    let s2 = seen.clone();
    let plan = Plan::with_on_update(move |steps| s2.store(steps.len(), Ordering::SeqCst));
    let mut reg = ToolRegistry::new();
    plan.register_tool(&mut reg);
    assert!(reg.has("update_plan"));
    reg.call(
        "update_plan",
        json!({"steps":[{"step":"A","status":"pending"}]}),
    )
    .unwrap();
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

// ----------------------------------------------------------- Coding-Tools
#[test]
fn coding_tools_sandbox_and_io() {
    let dir = std::env::temp_dir().join(format!("agentkit_ct_{}", std::process::id()));
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut reg, None);
    assert!(reg
        .call(
            "write_file",
            json!({"path":"a.txt","content":"x".repeat(20)})
        )
        .unwrap()
        .contains("20 Zeichen"));
    assert_eq!(
        reg.call("read_file", json!({"path":"a.txt"})).unwrap(),
        "x".repeat(20)
    );
    assert!(reg
        .call("list_files", json!({"path":"."}))
        .unwrap()
        .contains("a.txt"));
    reg.call("write_file", json!({"path":"b.txt","content":"hallo welt"}))
        .unwrap();
    reg.call(
        "edit_file",
        json!({"path":"b.txt","old":"welt","new":"agent"}),
    )
    .unwrap();
    assert_eq!(
        reg.call("read_file", json!({"path":"b.txt"})).unwrap(),
        "hallo agent"
    );
    // Sandbox-Ausbruch -> Err (im Agent-Loop würde daraus ein ERROR-Ergebnis).
    assert!(reg
        .call("read_file", json!({"path":"../../etc/passwd"}))
        .is_err());
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein Symlink im Workspace, der nach außen zeigt, ist KEIN Schlupfloch: die
/// lexikalische Normalisierung folgt ihm nicht, deshalb prüft `safe()` zusätzlich
/// den real aufgelösten Pfad. Vorher ließen sich fremde Dateien darüber lesen und
/// überschreiben.
#[test]
#[cfg(unix)]
fn coding_tools_reject_symlink_out_of_sandbox() {
    let base = std::env::temp_dir().join(format!("agentkit_link_{}", std::process::id()));
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let geheim = base.join("geheim.txt");
    std::fs::write(&geheim, "GEHEIM").unwrap();
    std::os::unix::fs::symlink(&geheim, ws.join("link.txt")).unwrap();
    // Verzeichnis-Link: auch der Umweg über einen Ordner muss scheitern.
    std::os::unix::fs::symlink(&base, ws.join("raus")).unwrap();

    let mut reg = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false).register(&mut reg, None);

    assert!(reg.call("read_file", json!({"path":"link.txt"})).is_err());
    assert!(reg
        .call("write_file", json!({"path":"link.txt","content":"weg"}))
        .is_err());
    assert!(reg
        .call("read_file", json!({"path":"raus/geheim.txt"}))
        .is_err());
    // Neue Datei im Link-Ziel anlegen: scheitert am realen Elternverzeichnis.
    assert!(reg
        .call("write_file", json!({"path":"raus/neu.txt","content":"x"}))
        .is_err());
    assert_eq!(std::fs::read_to_string(&geheim).unwrap(), "GEHEIM");

    // glob/grep laufen nicht über den Link hinaus.
    let treffer = reg
        .call("glob_files", json!({"pattern":"**/*.txt"}))
        .unwrap();
    assert!(!treffer.contains("geheim"), "{treffer}");

    // Reguläre Dateien bleiben erreichbar.
    reg.call("write_file", json!({"path":"drin.txt","content":"ok"}))
        .unwrap();
    assert_eq!(
        reg.call("read_file", json!({"path":"drin.txt"})).unwrap(),
        "ok"
    );

    std::fs::remove_dir_all(&base).ok();
}

#[test]
#[cfg(not(windows))]
fn coding_tools_run_shell_no_approval() {
    let dir = std::env::temp_dir().join(format!("agentkit_sh_{}", std::process::id()));
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut reg, None);
    let out = reg
        .call("run_shell", json!({"command":"echo hallo"}))
        .unwrap();
    assert!(out.contains("hallo") && out.contains("exit=0"));
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------------------------ Skills
fn write_skill(root: &std::path::Path, folder: &str, name: &str, description: &str, body: &str) {
    let d = root.join(folder);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\n{body}\n"),
    )
    .unwrap();
}

#[test]
fn skills_index_only_frontmatter() {
    let dir = std::env::temp_dir().join(format!("agentkit_sk1_{}", std::process::id()));
    write_skill(&dir, "alpha", "alpha", "Macht A", "GEHEIMER LANGER BODY");
    write_skill(&dir, "beta", "beta", "Macht B", "Schritt 1.");
    let sk = Skills::new(dir.to_str().unwrap());
    let idx = sk.index();
    let names: std::collections::HashSet<_> = idx.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["alpha", "beta"].into_iter().collect());
    assert!(!sk.list_skills().contains("GEHEIMER LANGER BODY"));
    assert!(idx.iter().any(|s| s.description == "Macht A"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn skills_read_full_body_on_demand() {
    let dir = std::env::temp_dir().join(format!("agentkit_sk2_{}", std::process::id()));
    write_skill(&dir, "alpha", "alpha", "Macht A", "GEHEIMER LANGER BODY");
    let sk = Skills::new(dir.to_str().unwrap());
    assert!(sk.read_skill("alpha").contains("GEHEIMER LANGER BODY"));
    assert!(sk.read_skill("gibtsnicht").contains("kein Skill"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn skills_read_by_folder_name_when_frontmatter_differs() {
    let dir = std::env::temp_dir().join(format!("agentkit_sk3_{}", std::process::id()));
    write_skill(
        &dir,
        "ordner-x",
        "anzeige-name",
        "Beschreibung",
        "Schritt 1.",
    );
    let sk = Skills::new(dir.to_str().unwrap());
    assert!(sk.read_skill("anzeige-name").contains("anzeige-name"));
    assert!(sk.read_skill("ordner-x").contains("anzeige-name"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn agent_skills_param_registers_tools() {
    let agent = Agent::builder(Arc::new(FakeLlm::new(vec![])))
        .skills(Skills::new("./does-not-matter"))
        .strategy(Strategy::Plain)
        .build();
    assert!(agent.tools.has("list_skills") && agent.tools.has("read_skill"));
}

// ------------------------------------------------------- Parallel + Subagents
#[test]
fn parallel_tools_preserve_order_and_pairing() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "slow",
        "Verdoppelt x.",
        json!({"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}),
        |args: Value| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok((args["x"].as_i64().unwrap_or(0) * 2).to_string())
        },
    );
    let turn1 = vec![
        Chunk::tool(0, "t0", "slow", "{\"x\": 1}"),
        Chunk::tool(1, "t1", "slow", "{\"x\": 2}"),
        Chunk::tool(2, "t2", "slow", "{\"x\": 3}"),
    ];
    let turn2 = vec![Chunk::text("fertig")];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![turn1, turn2])))
        .tools(reg)
        .strategy(Strategy::Plain)
        .parallel_tools(true)
        .build();
    let mut results = Vec::new();
    // Aufruf und Ergebnis je Korrelations-ID mitschreiben — die Zuordnung darf
    // NICHT an der Reihenfolge hängen: drei gleichnamige Tools in einem Schritt
    // sind für einen Konsumenten sonst nicht auseinanderzuhalten.
    let mut aufrufe: Vec<(String, String)> = Vec::new();
    let mut ergebnisse: Vec<(String, String)> = Vec::new();
    agent.run_cb("rechne", None, |ev| {
        match &ev.data {
            EventData::ToolCall { args, .. } => {
                aufrufe.push((ev.call_id.clone(), args["x"].to_string()))
            }
            EventData::ToolResult { result, .. } => {
                results.push(result.clone());
                ergebnisse.push((ev.call_id.clone(), result.clone()));
            }
            _ => {}
        };
    });
    assert_eq!(results, vec!["2", "4", "6"]);
    let tool_ids: Vec<String> = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["tool_call_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(tool_ids, vec!["t0", "t1", "t2"]);

    // Dieselben IDs, die das Modell vergeben hat, stehen in den Ereignissen —
    // und zwar so, dass sich aus ihnen allein rekonstruieren lässt, welches
    // Ergebnis zu welchem Argument gehört.
    assert_eq!(
        aufrufe,
        vec![
            ("t0".into(), "1".into()),
            ("t1".into(), "2".into()),
            ("t2".into(), "3".into())
        ]
    );
    for (id, arg) in &aufrufe {
        let (_, ergebnis) = ergebnisse
            .iter()
            .find(|(eid, _)| eid == id)
            .unwrap_or_else(|| panic!("kein Ergebnis mit call_id {id}"));
        let erwartet = (arg.parse::<i64>().unwrap() * 2).to_string();
        assert_eq!(ergebnis, &erwartet, "call_id {id} paart falsch");
    }
}

/// Orchestrator-Registry mit dem `task`-Tool und der einen Rolle `delegate`
/// (System-Prompt "Recherche.", ohne Coding-Tools) — der Weg, über den die
/// Executable Sub-Agenten wirklich startet.
fn delegate_registry(sub_llm: Arc<FakeLlm>, run: &agentkit::RunHandle) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    agentkit::add_task_tool(
        &mut reg,
        agentkit::TaskToolConfig {
            run: run.clone(),
            llm: sub_llm,
            coding: CodingTools::new(".", false),
            roles: vec![agentkit::AgentRole {
                name: "delegate".into(),
                description: "Delegiert.".into(),
                system: "Recherche.".into(),
                tools: Some(vec![]),
                strategy: Strategy::Plain,
            }],
            mcp: Arc::new(agentkit::McpHub::empty()),
            dry_run: false,
            helper_ctx_budget: None,
        },
    );
    reg
}

/// Jeder Agent, der auf einem Bus läuft, legt am Ende seinen Kontext daneben —
/// der Haupt-Agent UND jeder Sub-Agent. Vorher schrieb nur die CLI diesen
/// Datensatz und nur für den Haupt-Agenten; der Kontext eines Sub-Agenten war
/// nirgends zu sehen, obwohl er mit dem Tool-Aufruf verschwindet, der ihn
/// erzeugt hat.
#[test]
fn jeder_agent_legt_seinen_kontext_auf_den_bus() {
    let bus = EventBus::new();
    let q = bus.subscribe();

    let sub_llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("Steckbrief Wien")]]));
    let run = agentkit::RunHandle::new();
    let orch_tools = delegate_registry(sub_llm, &run);
    let orch_llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "d0",
            "task",
            "{\"prompt\": \"Wien\", \"subagent_type\": \"delegate\"}",
        )],
        vec![Chunk::text("fertig")],
    ]));
    let mut orchestrator = Agent::builder(orch_llm)
        .tools(orch_tools)
        .strategy(Strategy::Plain)
        .run_handle(run)
        .build();
    orchestrator.run_on_bus("Vergleiche Wien.", &bus, -1, None, "");

    // Je Agent ALLE Datensätze in Reihenfolge: einer je Schritt plus der
    // abschließende, jeder mit dem Zuwachs seit dem vorigen.
    let mut kontexte: std::collections::HashMap<String, Vec<serde_json::Value>> =
        std::collections::HashMap::new();
    while let Ok(ev) = q.try_recv() {
        if let EventData::Structured { kind, payload } = &ev.data {
            if kind == agentkit::CONTEXT_SNAPSHOT {
                kontexte
                    .entry(ev.source.clone())
                    .or_default()
                    .push(payload.clone());
            }
        }
    }
    // Die Nachrichten so zusammensetzen, wie ein Leser des Trace es tut.
    let zusammen = |daten: &[serde_json::Value]| {
        let mut msgs: Vec<serde_json::Value> = Vec::new();
        for d in daten {
            msgs.truncate(d["messages_from"].as_u64().unwrap() as usize);
            msgs.extend(d["messages"].as_array().unwrap().iter().cloned());
        }
        serde_json::Value::Array(msgs).to_string()
    };

    let haupt = kontexte.get("").expect("Kontext des Haupt-Agenten fehlt");
    let sub = kontexte
        .get("delegate:Wien")
        .expect("Kontext des Sub-Agenten fehlt");

    // Der Datensatz trägt die Nachrichten selbst, nicht nur Zahlen — sonst
    // wüsste man wieder nur, WIE VIEL im Kontext steht, nicht WAS.
    let sub_texte = zusammen(sub);
    assert!(
        sub_texte.contains("Recherche.") && sub_texte.contains("Steckbrief Wien"),
        "der Sub-Agenten-Kontext trägt weder seinen System-Prompt noch seine Antwort: {sub_texte}"
    );
    assert!(zusammen(haupt).contains("Vergleiche Wien."));
    let letzter = haupt.last().unwrap();
    assert!(letzter["report"]["total"].as_u64().is_some());
    assert_eq!(haupt[0]["messages_from"], 0);
}

/// Je Schritt ein Kontext-Datensatz VOR dem Modell-Call, mit `step` — erst
/// damit sieht man, wie der Kontext WÄHREND eines Laufs wächst, statt nur
/// seinen Endstand. Der abschließende Datensatz trägt kein `step`.
#[test]
fn der_kontext_datensatz_kommt_je_schritt() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c1", "echo", "{\"text\": \"hallo\"}")],
        vec![Chunk::text("fertig")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add(
        "echo",
        "Gibt den Text zurück.",
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        |a: serde_json::Value| Ok(a["text"].as_str().unwrap_or("").to_string()),
    );
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    agent.run_on_bus("sag hallo", &bus, -1, None, "");

    let mut daten = Vec::new();
    while let Ok(ev) = q.try_recv() {
        if let EventData::Structured { kind, payload } = &ev.data {
            if kind == agentkit::CONTEXT_SNAPSHOT {
                daten.push(payload.clone());
            }
        }
    }
    let schritte: Vec<_> = daten.iter().map(|d| d["step"].as_u64()).collect();
    assert_eq!(schritte, vec![Some(1), Some(2), None]);
    // Schritt 2 sieht das Tool-Ergebnis aus Schritt 1 — als Zuwachs.
    assert_eq!(
        daten[1]["messages_from"], daten[0]["messages_total"],
        "Schritt 2 setzt nicht dort an, wo Schritt 1 endete"
    );
    assert!(daten[1]["messages"].to_string().contains("hallo"));
    // Die Tool-Schemas gehen nur beim ersten Mal (bzw. bei Änderung) mit.
    assert!(
        daten[0]["tools"]
            .to_string()
            .contains("Gibt den Text zurück."),
        "die Schemas fehlen im ersten Datensatz"
    );
    assert!(
        daten[1..].iter().all(|d| d.get("tools").is_none()),
        "unveränderte Schemas wurden erneut geschickt"
    );
}

/// Der Kontext-Datensatz trägt nur den ZUWACHS: die ganze Historie nach jedem
/// Zug erneut zu schicken wäre in einem langen Gespräch quadratisch. Wer liest,
/// hängt bei `messages_from` an.
#[test]
fn der_kontext_datensatz_traegt_nur_den_zuwachs() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("erste Antwort")],
        vec![Chunk::text("zweite Antwort")],
    ]));
    let mut agent = Agent::builder(llm).strategy(Strategy::Plain).build();

    agent.run_on_bus("erste Frage", &bus, -1, None, "");
    agent.run_on_bus("zweite Frage", &bus, -1, None, "");

    let mut daten = Vec::new();
    while let Ok(ev) = q.try_recv() {
        if let EventData::Structured { kind, payload } = &ev.data {
            if kind == agentkit::CONTEXT_SNAPSHOT {
                daten.push(payload.clone());
            }
        }
    }
    // Je Lauf ein Datensatz für den einen Schritt plus der abschließende.
    assert_eq!(daten.len(), 4);

    assert_eq!(daten[0]["messages_from"], 0);
    // Jeder Datensatz setzt dort an, wo der vorige endete …
    for paar in daten.windows(2) {
        assert_eq!(
            paar[1]["messages_from"], paar[0]["messages_total"],
            "ein Datensatz setzt nicht dort an, wo der vorige endete"
        );
    }
    // … und keiner nach dem ersten Lauf wiederholt dessen Zug.
    let zweiter_lauf: String = daten[2..]
        .iter()
        .map(|d| d["messages"].to_string())
        .collect();
    assert!(zweiter_lauf.contains("zweite Frage"));
    assert!(
        !zweiter_lauf.contains("erste Frage"),
        "der zweite Lauf schickt den ersten Zug noch einmal: {zweiter_lauf}"
    );
}

#[test]
fn subagent_forwards_events_to_shared_bus() {
    let bus = EventBus::new();
    let q = bus.subscribe();

    let sub_llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("Steckbrief Wien")]]));
    let run = agentkit::RunHandle::new();
    let orch_tools = delegate_registry(sub_llm, &run);

    let orch_llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "d0",
            "task",
            "{\"prompt\": \"Wien\", \"subagent_type\": \"delegate\"}",
        )],
        vec![Chunk::text("Tabelle fertig")],
    ]));
    let mut orchestrator = Agent::builder(orch_llm)
        .tools(orch_tools)
        .strategy(Strategy::Plain)
        .run_handle(run)
        .build();
    let final_answer = orchestrator.run_on_bus("Vergleiche Wien.", &bus, -1, None, "");

    let mut seen = Vec::new();
    while let Ok(ev) = q.try_recv() {
        seen.push(ev);
    }

    let sources: std::collections::HashSet<&str> = seen.iter().map(|e| e.source.as_str()).collect();
    assert!(sources.contains("delegate:Wien"));
    assert!(sources.contains(""));

    let sub_finals: Vec<&AgentEvent> = seen
        .iter()
        .filter(|e| e.source == "delegate:Wien" && e.etype == FINAL)
        .collect();
    assert!(!sub_finals.is_empty());
    assert_eq!(
        sub_finals[0].data,
        EventData::Final("Steckbrief Wien".into())
    );

    let tool_results: Vec<&AgentEvent> = seen
        .iter()
        .filter(|e| e.source.is_empty() && e.etype == TOOL_RESULT)
        .collect();
    assert_eq!(
        tool_results[0].data,
        EventData::ToolResult {
            name: "task".into(),
            result: "Steckbrief Wien".into()
        }
    );

    assert!(seen
        .iter()
        .any(|e| e.etype == DONE && e.source == "delegate:Wien"));
    let last = seen.last().unwrap();
    assert_eq!(last.etype, DONE);
    assert_eq!(last.source, "");
    assert_eq!(final_answer, "Tabelle fertig");
}

// ----------------------------------------------- Coding: glob_files & grep
/// `grep` mit einer DATEI als Pfad — der häufigste Fall überhaupt („durchsuche
/// diese Datei") und bis zum Fix ein garantierter Fehlschlag: `walk_files` rief
/// `read_dir` auf der Datei auf, bekam einen Fehler, lieferte eine leere Liste,
/// und grep meldete „(keine Treffer)".
///
/// Gemessen in einem SWE-bench-Lauf über 25 Aufgaben: 136 von 659 grep-Aufrufen
/// nannten eine Datei — Trefferquote 0 %, gegenüber 91 % bei Verzeichnissen. Der
/// Schaden war nicht die verlorene Suche, sondern die falsche Auskunft: das
/// Modell schloss „steht da nicht drin" und las danach die ganze Datei.
/// Wer seine Änderungen wegwirft, muss danach wieder prüfen. Beobachtet in
/// `django__django-11001`: fertiger Patch, dann `git checkout -- <datei>`, dann
/// die Schlussmeldung „I fixed … I verified the change" — eingereicht wurde ein
/// leerer Patch.
#[test]
fn ein_verworfener_arbeitsbaum_stellt_die_pruefpflicht_wieder_her() {
    let dir = std::env::temp_dir().join(format!("agentkit_verworfen_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("a.txt", "inhalt\n").unwrap();
    // Ein echtes Repo: nur dort kann `git checkout --` überhaupt gelingen, und
    // nur ein GELUNGENES Zurücksetzen wird vermerkt. (git ist vorhanden, wo
    // dieses Repo ausgecheckt wurde — kein Netzzugriff, keine neue Abhängigkeit.)
    ct.run_shell("git init -q . ; git add -A ; git -c user.email=t@t -c user.name=t commit -qm x")
        .unwrap();
    ct.write_file("a.txt", "geaendert\n").unwrap();

    // Ein harmloser Befehl trägt den Hinweis nicht …
    let ok = ct.run_shell("echo hallo").unwrap();
    assert!(!agentkit::coding::shell_hat_verworfen(&ok), "war: {ok}");

    // … ein zurücksetzender schon, und zwar als Teil des Ergebnisses.
    let weg = ct.run_shell("git checkout -- a.txt").unwrap();
    assert!(
        agentkit::coding::shell_hat_verworfen(&weg),
        "Zurücksetzen wurde nicht vermerkt: {weg}"
    );
    assert!(
        weg.contains("VERWORFEN"),
        "der Hinweis fehlt im Ergebnis: {weg}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Agent, der nach einer Änderung zurücksetzt und dann abschließen will,
/// bekommt den Verify-Einwurf — obwohl vorher schon ein grüner Check lief.
#[test]
fn zuruecksetzen_nach_gruenem_check_loest_den_einwurf_aus() {
    let dir = std::env::temp_dir().join(format!("agentkit_verworfen_loop_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file(
        "a.txt", "alt
",
    )
    .unwrap();
    ct.run_shell("git init -q . ; git add -A ; git -c user.email=t@t -c user.name=t commit -qm x")
        .unwrap();
    let mut tools = ToolRegistry::new();
    ct.register(&mut tools, None);

    // 1) Datei ändern → Prüfpflicht. 2) grüner Check → eingelöst.
    // 3) zurücksetzen → Pflicht wieder da. 4) abschließen wollen → Einwurf.
    // 5) erneut prüfen → eingelöst. 6) abschließen → geht durch.
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "c1",
            "write_file",
            r#"{"path":"a.txt","content":"neu"}"#,
        )],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            // Muss ein erkennbarer Testrunner sein: seit `shell_ist_pruefung`
            // loest nicht mehr jedes `exit=0` die Pruefpflicht ein. `echo`
            // haelt den Test offline und schnell, der Runner-Name macht ihn
            // erkennbar — geprueft wird hier das Zuruecksetzen, nicht der Runner.
            r#"{"command":"echo pytest -q ok"}"#,
        )],
        vec![Chunk::tool(
            0,
            "c3",
            "run_shell",
            r#"{"command":"git checkout -- a.txt"}"#,
        )],
        vec![Chunk::text("Fertig, alles verifiziert.")],
        vec![Chunk::tool(
            0,
            "c4",
            "run_shell",
            r#"{"command":"echo pytest -q erneut"}"#,
        )],
        vec![Chunk::text("Doch nicht — ich prüfe erneut.")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    let antwort = agent.run("mach was");

    let nudges = agent
        .memory
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("Halt: Du hast Dateien geändert"))
        })
        .count();
    assert_eq!(
        nudges, 1,
        "nach dem Zurücksetzen kam kein Einwurf; Verlauf: {:?}",
        agent.memory.messages
    );
    assert_eq!(antwort, "Doch nicht — ich prüfe erneut.");

    std::fs::remove_dir_all(&dir).ok();
}

/// `read_file` mit Zeilenfenster: eine ganze Datei kostete im SWE-bench-Lauf
/// ctxfix-25 im Median 2.006 Tokens — oft für fünf Zeilen, die `grep` schon
/// gefunden hatte. Die Zeilennummern gehören zur Ausgabe, sonst weiß der Leser
/// nicht, wo im File er steht.
#[test]
fn read_file_liest_auf_wunsch_nur_ein_zeilenfenster() {
    let dir = std::env::temp_dir().join(format!("agentkit_readrange_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("a.py", "eins\nzwei\ndrei\nvier\nfuenf\n")
        .unwrap();

    let teil = ct.read_file_range("a.py", Some(2), Some(3)).unwrap();
    assert!(
        teil.contains("     2\tzwei") && teil.contains("     3\tdrei"),
        "war: {teil}"
    );
    assert!(
        !teil.contains("eins") && !teil.contains("vier"),
        "war: {teil}"
    );
    assert!(teil.contains("(Zeilen 2–3 von 5)"), "war: {teil}");

    // Ohne 'bis' bis zum Ende.
    let rest = ct.read_file_range("a.py", Some(4), None).unwrap();
    assert!(rest.contains("vier") && rest.contains("fuenf") && !rest.contains("drei"));

    // Ohne beides die ganze Datei, unverändert — an einer noch UNGELESENEN,
    // sonst hinge (zu Recht) der Wiederholungs-Hinweis daran.
    ct.write_file("b.py", "eins\nzwei\ndrei\nvier\nfuenf\n")
        .unwrap();
    let ganz = ct.read_file_range("b.py", None, None).unwrap();
    assert_eq!(ganz, "eins\nzwei\ndrei\nvier\nfuenf\n");

    // Ein Fenster jenseits des Dateiendes ist eine Auskunft, kein Fehler.
    let weg = ct.read_file_range("a.py", Some(99), None).unwrap();
    assert!(weg.contains("nur 5 Zeilen"), "war: {weg}");

    std::fs::remove_dir_all(&dir).ok();
}

/// Das Werkzeug-Gedächtnis: liest derselbe Agent dieselbe Datei erneut, ohne
/// dass sie sich geändert hat, sagt das Ergebnis es ihm. 280 der 551
/// Lesevorgänge in ctxfix-25 waren solche Wiederholungen.
///
/// Der Inhalt kommt trotzdem mit — er könnte inzwischen aus dem Kontext geräumt
/// sein, und ein verschwiegener Inhalt wäre dann eine Sackgasse.
#[test]
fn read_file_vermerkt_eine_unveraenderte_wiederholung() {
    let dir = std::env::temp_dir().join(format!("agentkit_readmem_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("a.py", "inhalt\n").unwrap();

    let erst = ct.read_file_range("a.py", None, None).unwrap();
    assert!(
        !erst.contains("HINWEIS"),
        "beim ERSTEN Lesen kein Hinweis: {erst}"
    );

    let zweit = ct.read_file_range("a.py", None, None).unwrap();
    assert!(zweit.contains("bereits gelesen"), "war: {zweit}");
    assert!(zweit.contains("inhalt"), "der Inhalt fehlt: {zweit}");

    // Nach einer Änderung ist es keine Wiederholung mehr.
    ct.write_file("a.py", "anderer inhalt\n").unwrap();
    let dritt = ct.read_file_range("a.py", None, None).unwrap();
    assert!(!dritt.contains("bereits gelesen"), "war: {dritt}");

    // Ein Klon der Tools (Sub-Agent) teilt das Gedächtnis.
    let sub = ct.clone();
    let vierte = sub.read_file_range("a.py", None, None).unwrap();
    assert!(
        vierte.contains("bereits gelesen"),
        "Sub-Agent ohne Gedächtnis: {vierte}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Der System-Prompt verlangt den Nachweis VOR der Änderung — die Regel, an der
/// die Agenten in ctxfix-25 scheiterten (22 von 25 ohne einen einzigen Check,
/// der erst rot und dann grün war). Sie hob die Reproduktionsrate von 36 % auf
/// 76 %; dieser Test hält die Reihenfolge fest, in der sie wirkt.
#[test]
fn der_system_prompt_verlangt_den_nachweis_vor_der_aenderung() {
    for delegierend in [false, true] {
        let p = agentkit::coding_system(delegierend);
        assert!(
            p.contains("MUSS jetzt fehlschlagen"),
            "Prompt ohne Rot-Vorgabe: {p}"
        );
        // Die Reihenfolge IST die Aussage: verstehen, nachweisen, dann ändern.
        let verstehen = p.find("1. VERSTEHEN").expect("Schritt 1 fehlt");
        let nachweis = p.find("2. NACHWEISEN").expect("Schritt 2 fehlt");
        let aendern = p.find("3. ÄNDERN").expect("Schritt 3 fehlt");
        let absichern = p.find("4. ABSICHERN").expect("Schritt 4 fehlt");
        assert!(verstehen < nachweis && nachweis < aendern && aendern < absichern);

        // Die Bausteine dürfen nicht aneinanderkleben: der Prompt wird aus
        // Konstanten zusammengesetzt, und ein fehlender Trenner zwischen zweien
        // fällt hier auf, nicht erst dem Modell.
        for satz in p.lines() {
            assert!(
                !satz.contains(".So arbeitest") && !satz.contains(".Plane deine"),
                "zwei Abschnitte ohne Trennung: {satz}"
            );
        }
    }
}

/// Der Orchestrator soll den Reviewer VOR dem Abschluss einsetzen und ihm die
/// Aufgabe mitgeben — ohne den Wortlaut kann er nicht dagegen prüfen.
#[test]
fn der_delegations_hinweis_schickt_die_aufgabe_zum_reviewer() {
    let s = agentkit::SUBAGENT_SYSTEM;
    assert!(s.contains("Bevor du abschließt IMMER -> reviewer"), "{s}");
    assert!(s.contains("WORTLAUT der Aufgabe"), "{s}");
    assert!(s.contains("git_diff"), "{s}");
}

/// Fremde Tests bleiben unangetastet — aber KURZ gesagt. Die erste Fassung
/// erklärte das Verbot über vier Sätze; danach änderten 15 statt 9 von 25
/// Aufgaben Testdateien (prompt-25 → review-25). Ein Verbot, das sein Thema
/// breit ausmalt, lenkt die Aufmerksamkeit dorthin. Der Test hält deshalb beides
/// fest: dass die Regel dasteht, und dass sie knapp bleibt.
#[test]
fn der_prompt_haelt_fremde_tests_knapp_heraus() {
    for delegierend in [false, true] {
        let p = agentkit::coding_system(delegierend);
        assert!(p.contains("änderst sie aber nicht"), "{p}");
        assert!(p.contains("eigene Datei"), "{p}");
        let treffer = p.matches("Test").count();
        assert!(
            treffer <= 3,
            "Der Prompt redet {treffer}-mal über Tests — zu viel: {p}"
        );
    }
}

#[test]
fn grep_durchsucht_auch_eine_einzelne_datei() {
    let dir = std::env::temp_dir().join(format!("agentkit_grep_datei_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("pkg/mod.py", "import os\nclass DurationField:\n    pass\n")
        .unwrap();
    ct.write_file("pkg/andere.py", "class DurationField:\n")
        .unwrap();

    // Der Fall, um den es geht: Pfad = Datei.
    let hits = ct
        .grep("class DurationField", "pkg/mod.py", "**/*", 200)
        .unwrap();
    assert!(
        hits.contains("pkg/mod.py:2: class DurationField:"),
        "grep fand nichts in der genannten Datei: {hits}"
    );
    // … und wirklich NUR in ihr, nicht im Nachbarn.
    assert!(!hits.contains("andere.py"), "war: {hits}");

    // Regex-Syntax funktioniert auch auf Dateiebene (Alternation, Wortgrenze) —
    // die Modelle schreiben genau solche Muster.
    let hits = ct
        .grep(r"class DurationField\b|^import", "pkg/mod.py", "**/*", 200)
        .unwrap();
    assert!(
        hits.contains("import os") && hits.contains("class DurationField"),
        "war: {hits}"
    );

    // Das Verzeichnis darüber findet weiterhin beide Dateien.
    let hits = ct.grep("DurationField", "pkg", "**/*", 200).unwrap();
    assert!(
        hits.contains("mod.py") && hits.contains("andere.py"),
        "war: {hits}"
    );

    // Ein Glob, der nicht passt, schließt die Datei weiterhin aus.
    let hits = ct
        .grep("DurationField", "pkg/mod.py", "**/*.rs", 200)
        .unwrap();
    assert!(hits.contains("keine Treffer"), "war: {hits}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn coding_glob_and_grep() {
    let dir = std::env::temp_dir().join(format!("agentkit_glob_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("a.py", "import os\nprint(1)\n").unwrap();
    ct.write_file("src/b.py", "x = 1\n").unwrap();
    ct.write_file("src/c.txt", "hallo\n").unwrap();
    ct.write_file(".git/config", "geheim import\n").unwrap(); // Ignore-Ordner

    // **/*.py findet rekursiv, überspringt .git und c.txt.
    let py = ct.glob_files("**/*.py", ".", 200).unwrap();
    assert!(py.contains("a.py") && py.contains("src/b.py"), "war: {py}");
    assert!(!py.contains("c.txt") && !py.contains("config"));

    // *.py nur auf oberster Ebene.
    let top = ct.glob_files("*.py", ".", 200).unwrap();
    assert!(
        top.contains("a.py") && !top.contains("src/b.py"),
        "war: {top}"
    );

    // grep liefert pfad:zeile: text und respektiert den Ignore-Ordner.
    let hits = ct.grep("import", ".", "**/*", 200).unwrap();
    assert!(hits.contains("a.py:1: import os"), "war: {hits}");
    assert!(!hits.contains("config")); // .git wird übersprungen

    // Ungültiges Regex -> klare Fehlermeldung (kein Panic).
    assert!(ct
        .grep("(", ".", "**/*", 200)
        .unwrap()
        .contains("ungültiges Regex"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn coding_register_only_readonly() {
    let dir = std::env::temp_dir().join(format!("agentkit_ro_{}", std::process::id()));
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false)
        .register(&mut reg, Some(agentkit::READ_ONLY_TOOLS));
    for t in ["list_files", "glob_files", "grep", "read_file"] {
        assert!(reg.has(t), "read-only-Tool fehlt: {t}");
    }
    for t in ["write_file", "edit_file", "run_shell"] {
        assert!(!reg.has(t), "schreibendes Tool sollte fehlen: {t}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Rollen / task-Tool
#[test]
fn body_after_frontmatter_splits_correctly() {
    let t = "---\nname: x\ndescription: d\n---\nDer Body.\nZeile 2.";
    assert_eq!(
        agentkit::body_after_frontmatter(t).trim(),
        "Der Body.\nZeile 2."
    );
    assert_eq!(agentkit::body_after_frontmatter("kein fm"), "kein fm");
}

#[test]
fn load_roles_from_dir_parses_markdown() {
    let dir = std::env::temp_dir().join(format!("agentkit_roles_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("security.md"),
        "---\nname: security\ndescription: Sec review\ntools: read_only\nstrategy: plain\n---\nDu bist Security-Reviewer.",
    )
    .unwrap();
    let roles = agentkit::load_roles_from_dir(dir.to_str().unwrap());
    assert_eq!(roles.len(), 1);
    let r = &roles[0];
    assert_eq!(r.name, "security");
    assert_eq!(r.description, "Sec review");
    assert!(r.system.contains("Security-Reviewer"));
    // `tools: read_only` -> die READ_ONLY_TOOLS-Teilmenge (robust gegen deren Umfang).
    assert_eq!(
        r.tools.as_ref().unwrap().len(),
        agentkit::READ_ONLY_TOOLS.len()
    );
    assert!(r.tools.as_ref().unwrap().contains(&"read_file".to_string()));
    assert_eq!(r.strategy, Strategy::Plain);
    std::fs::remove_dir_all(&dir).ok();
}

// Die Team-Rollen des Coding-Swarm-Beispiels (examples/coding_swarm) müssen als
// Custom-Rollen laden und die Builtins korrekt überschreiben — das hält die
// eingecheckten .md-Dateien und den Rollen-Parser zusammen ehrlich. (CWD im
// Test = Crate-Wurzel, wie beim read_pdf-Fixture-Test.)
#[test]
fn coding_swarm_example_roles_load() {
    let roles = agentkit::load_roles_from_dir("examples/coding_swarm/roles");
    let names: Vec<&str> = roles.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["architect", "developer", "reviewer", "tester"]);

    let get = |n: &str| roles.iter().find(|r| r.name == n).unwrap();
    // architect/reviewer sind read-only, developer hat vollen Zugriff (tools fehlt).
    assert_eq!(
        get("architect").tools.as_ref().unwrap().len(),
        agentkit::READ_ONLY_TOOLS.len()
    );
    assert_eq!(
        get("reviewer").tools.as_ref().unwrap().len(),
        agentkit::READ_ONLY_TOOLS.len()
    );
    assert!(get("developer").tools.is_none());
    // tester darf ausführen und den Diff sehen, aber nicht schreiben.
    let tester = get("tester").tools.as_ref().unwrap();
    assert!(tester.contains(&"run_shell".to_string()));
    assert!(tester.contains(&"git_diff".to_string()));
    assert!(
        !tester.contains(&"write_file".to_string()) && !tester.contains(&"edit_file".to_string())
    );
    assert_eq!(get("architect").strategy, Strategy::Plan);

    // Gemergt über die Builtins: tester/reviewer ÜBERSCHREIBEN, architect/developer
    // kommen dazu — es bleibt bei genau einer Rolle pro Name.
    let merged = agentkit::merge_roles(agentkit::builtin_roles(), roles);
    assert_eq!(merged.iter().filter(|r| r.name == "tester").count(), 1);
    assert!(merged
        .iter()
        .find(|r| r.name == "tester")
        .unwrap()
        .system
        .contains("Tester eines Software-Teams"));
    assert!(merged.iter().any(|r| r.name == "architect"));
    assert!(merged.iter().any(|r| r.name == "explorer"));
}

#[test]
fn task_tool_registers_and_runs_subagent() {
    let dir = std::env::temp_dir().join(format!("agentkit_task_{}", std::process::id()));
    let run = agentkit::RunHandle::new();
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("SUBERGEBNIS")]]));
    let mut reg = ToolRegistry::new();
    agentkit::add_task_tool(
        &mut reg,
        agentkit::TaskToolConfig {
            run,
            llm,
            coding: agentkit::coding::CodingTools::new(dir.to_str().unwrap(), false),
            roles: agentkit::builtin_roles(),
            mcp: std::sync::Arc::new(agentkit::McpHub::empty()),
            dry_run: false,
            helper_ctx_budget: None,
        },
    );
    assert!(reg.has("task"));

    // Schema: subagent_type-Enum enthält die Rollen, 'general' steht zuletzt.
    let schemas = reg.schemas().unwrap();
    let task = schemas
        .iter()
        .find(|s| s["function"]["name"] == "task")
        .unwrap();
    let en = task["function"]["parameters"]["properties"]["subagent_type"]["enum"]
        .as_array()
        .unwrap();
    let kinds: Vec<&str> = en.iter().map(|v| v.as_str().unwrap()).collect();
    assert!(
        kinds.contains(&"explorer") && kinds.contains(&"reviewer") && kinds.contains(&"tester")
    );
    assert_eq!(kinds.last(), Some(&"general"));

    // Ohne Bus -> Sub-Agent läuft und liefert seine finale Antwort zurück.
    let out = reg
        .call(
            "task",
            json!({"prompt":"erkunde", "subagent_type":"explorer"}),
        )
        .unwrap();
    assert_eq!(out, "SUBERGEBNIS");

    // Fehlender prompt -> klarer Fehlertext.
    assert!(reg.call("task", json!({})).unwrap().contains("'prompt'"));
    std::fs::remove_dir_all(&dir).ok();
}

/// `--dry-run` muss über die Delegationsgrenze halten: früher bekam der Sub-Agent
/// eine ungefilterte Registry und schrieb, was der Orchestrator selbst nicht durfte.
#[test]
fn task_tool_propagates_dry_run_to_subagent() {
    let dir = std::env::temp_dir().join(format!("agentkit_task_dry_{}", std::process::id()));
    // Sub-Agent: erst write_file, dann finale Antwort.
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "w1",
            "write_file",
            r#"{"path":"neu.txt","content":"x"}"#,
        )],
        vec![Chunk::text("fertig")],
    ]));
    let mut reg = ToolRegistry::new();
    agentkit::add_task_tool(
        &mut reg,
        agentkit::TaskToolConfig {
            run: agentkit::RunHandle::new(),
            llm,
            coding: agentkit::coding::CodingTools::new(dir.to_str().unwrap(), false),
            roles: agentkit::builtin_roles(),
            mcp: std::sync::Arc::new(agentkit::McpHub::empty()),
            dry_run: true,
            helper_ctx_budget: None,
        },
    );
    reg.call(
        "task",
        json!({"prompt":"schreib was","subagent_type":"general"}),
    )
    .unwrap();
    assert!(
        !dir.join("neu.txt").exists(),
        "Sub-Agent hat unter --dry-run geschrieben"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// PDF-Textextraktion (`read_pdf`-Tool) — nur mit Feature `pdf`. Nutzt die für den
// Accounts-Payable-Demo committete Beispielrechnung als Fixture (kein Netz, keine Tokens).
#[cfg(feature = "pdf")]
#[test]
fn read_pdf_extracts_invoice_text() {
    use agentkit::coding::CodingTools;
    // CWD im Test = Crate-Wurzel; Sandbox auf den Demo-Ordner setzen.
    let tools = CodingTools::new("examples/accounts_payable/inbox", false);
    let text = tools.read_pdf("rechnung_sauber.pdf").expect("read_pdf");
    // Umlaute/€ korrekt dekodiert (WinAnsi) und Kernfelder vorhanden.
    assert!(text.contains("München"), "Umlaut fehlt: {text}");
    assert!(text.contains("2025-0042"), "Rechnungsnummer fehlt: {text}");
    assert!(text.contains("1.892,10"), "Bruttobetrag fehlt: {text}");
    assert!(text.contains('€'), "Euro-Zeichen fehlt: {text}");
}

/// `doc_ingest` legt ein Dokument als Verzeichnis ab, in dem die vorhandenen
/// Datei-Tools arbeiten: Gliederung in `index.md`, je Abschnitt eine Datei mit
/// dem Wortlaut. Ein zweiter Lauf auf dasselbe Ziel überschreibt nichts.
#[test]
fn doc_ingest_zerlegt_markdown_in_lesbare_abschnitte() {
    let dir = std::env::temp_dir().join(format!("agentkit_docingest_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("Vertrag A.md"),
        "# 1 Laufzeit\n\nDer Vertrag läuft 24 Monate.\n\n# 2 Kündigung\n\nDie Frist beträgt 3 Monate.\n",
    )
    .unwrap();
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut reg, None);

    let out = reg
        .call("doc_ingest", json!({"path": "Vertrag A.md"}))
        .unwrap();
    assert!(out.contains("in 2 Abschnitt(en)"), "{out}");
    assert!(out.contains(".agentkit/docs/vertrag-a/index.md"), "{out}");

    let index = reg
        .call(
            "read_file",
            json!({"path": ".agentkit/docs/vertrag-a/index.md"}),
        )
        .unwrap();
    assert!(
        index.contains("[2 Kündigung](002-2-kuendigung.md)"),
        "{index}"
    );
    let abschnitt = reg
        .call(
            "read_file",
            json!({"path": ".agentkit/docs/vertrag-a/002-2-kuendigung.md"}),
        )
        .unwrap();
    assert!(
        abschnitt.contains("Die Frist beträgt 3 Monate."),
        "{abschnitt}"
    );
    assert!(abschnitt.contains("lines: \"5-7\""), "{abschnitt}");

    let nochmal = reg
        .call("doc_ingest", json!({"path": "Vertrag A.md"}))
        .unwrap();
    assert!(
        nochmal.contains("bereits zerlegt und unverändert"),
        "{nochmal}"
    );
    // Außerhalb der Sandbox wird nichts abgelegt.
    assert!(reg
        .call(
            "doc_ingest",
            json!({"path": "Vertrag A.md", "out": "../draussen"})
        )
        .is_err());
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein frisches Verzeichnis mit einer Markdown-Quelle für die
/// Wiederholbarkeits-Tests von `doc_ingest`.
fn doc_ingest_sandbox(name: &str, quelle: &str) -> (std::path::PathBuf, CodingTools) {
    let dir = std::env::temp_dir().join(format!("agentkit_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("vertrag.md"), quelle).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    (dir, tools)
}

/// Dieselbe Quelle ein zweites Mal: kein Fehler, und es wird nichts neu
/// geschrieben — auch nicht unter einer anderen Schreibweise des Pfads
/// (`./`, absolut). Die Bundle-Dateien sind dafür schreibgeschützt: jeder
/// Schreibversuch schlüge fehl, auch wo die mtime zu grob ist, um ihn zu sehen.
#[test]
fn doc_ingest_ist_bei_unveraenderter_quelle_ein_no_op() {
    let (dir, tools) = doc_ingest_sandbox("docingest_same", "# 1 A\n\nEins.\n\n# 2 B\n\nZwei.\n");
    tools.doc_ingest("vertrag.md", None).unwrap();
    let bundle = dir.join(".agentkit/docs/vertrag");
    let schutz = |nur_lesen: bool| {
        for e in std::fs::read_dir(&bundle).unwrap() {
            let p = e.unwrap().path();
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(nur_lesen);
            std::fs::set_permissions(&p, perm).unwrap();
        }
    };
    schutz(true);

    let absolut = dir.join("vertrag.md");
    for pfad in ["./vertrag.md", absolut.to_str().unwrap()] {
        let out = tools.doc_ingest(pfad, None).unwrap();
        assert!(
            out.contains("bereits zerlegt und unverändert"),
            "{pfad}: {out}"
        );
        assert!(out.contains("Fundstelle"), "{out}");
    }
    schutz(false);
    std::fs::remove_dir_all(&dir).ok();
}

/// Der absolute Pfad einer Quelle kann anders geschrieben sein als der
/// (kanonisierte) Workspace und trotzdem denselben Ort meinen — hier über
/// einen Symlink auf den Workspace, unter Windows genügt ein Kurzname im Pfad.
/// Es bleibt dieselbe Quelle: kein „fremdes Bundle", nichts neu geschrieben.
#[test]
#[cfg(unix)]
fn doc_ingest_erkennt_die_quelle_auch_ueber_einen_symlink_auf_den_workspace() {
    let (dir, _) = doc_ingest_sandbox("docingest_link", "# 1 A\n\nEins.\n\n# 2 B\n\nZwei.\n");
    let link = dir.with_extension("link");
    std::fs::remove_file(&link).ok();
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let tools = CodingTools::new(link.to_str().unwrap(), false);
    tools.doc_ingest("vertrag.md", None).unwrap();

    let absolut = link.join("vertrag.md");
    let out = tools.doc_ingest(absolut.to_str().unwrap(), None).unwrap();
    assert!(out.contains("bereits zerlegt und unverändert"), "{out}");

    std::fs::remove_file(&link).ok();
    std::fs::remove_dir_all(&dir).ok();
}

/// Ersetzt der Nutzer die Quelle unter gleichem Namen, entsteht das Bundle neu:
/// keine liegengebliebenen alten Abschnitte, fremde Dateien daneben bleiben,
/// und das Ergebnis sagt, dass früher Gelesenes nicht mehr gilt.
#[test]
fn doc_ingest_ersetzt_das_bundle_einer_geaenderten_quelle() {
    let (dir, tools) = doc_ingest_sandbox(
        "docingest_neu",
        "# 1 Laufzeit\n\n24 Monate.\n\n# 2 Kündigung\n\n3 Monate.\n\n# 3 Haftung\n\nKeine.\n",
    );
    tools.doc_ingest("vertrag.md", None).unwrap();
    let bundle = dir.join(".agentkit/docs/vertrag");
    std::fs::write(bundle.join("notizen.txt"), "meins").unwrap();
    std::fs::write(
        dir.join("vertrag.md"),
        "# 1 Laufzeit\n\n36 Monate.\n\n# 2 Kündigung\n\n6 Monate.\n",
    )
    .unwrap();

    let out = tools.doc_ingest("vertrag.md", None).unwrap();
    assert!(out.contains("hat sich geändert"), "{out}");
    assert!(out.contains("gilt nicht mehr"), "{out}");
    let mut namen: Vec<String> = std::fs::read_dir(&bundle)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    namen.sort();
    assert_eq!(
        namen,
        [
            "001-1-laufzeit.md",
            "002-2-kuendigung.md",
            "index.md",
            "notizen.txt"
        ]
    );
    let abschnitt = std::fs::read_to_string(bundle.join("002-2-kuendigung.md")).unwrap();
    assert!(abschnitt.contains("6 Monate."), "{abschnitt}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein präpariertes Bundle mit einem Abschnitts-Symlink nach draußen: beim
/// Neuschreiben wird der Link entfernt, nicht durch ihn hindurch geschrieben.
/// Sonst überschriebe `doc_ingest` ohne Freigabe Dateien außerhalb des
/// Workspace (`001-intro.md -> ~/.bashrc`).
#[cfg(unix)]
#[test]
fn doc_ingest_schreibt_nicht_durch_symlinks_im_bundle() {
    let (dir, tools) = doc_ingest_sandbox("docingest_bundle_link", "# Intro\n\nNeu.\n");
    let draussen = dir.join("draussen.txt");
    std::fs::write(&draussen, "unverändert").unwrap();
    let bundle = dir.join(".agentkit/docs/vertrag");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("index.md"),
        "---\nokf_version: '0.2'\n---\n\n# vertrag.md\n\nalt\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&draussen, bundle.join("001-intro.md")).unwrap();

    let out = tools.doc_ingest("vertrag.md", None).unwrap();
    assert!(out.contains("hat sich geändert"), "{out}");
    assert_eq!(std::fs::read_to_string(&draussen).unwrap(), "unverändert");
    let abschnitt = bundle.join("001-intro.md");
    assert!(!std::fs::symlink_metadata(&abschnitt).unwrap().is_symlink());
    assert!(std::fs::read_to_string(&abschnitt)
        .unwrap()
        .contains("Neu."));
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein nicht leeres Verzeichnis, das kein Bundle dieser Quelle ist, bleibt ein
/// Fehler — und es wird nichts darin gelöscht, auch keine Datei, die wie ein
/// Abschnitt heißt.
#[test]
fn doc_ingest_laesst_ein_fremdes_verzeichnis_unangetastet() {
    let (dir, tools) = doc_ingest_sandbox("docingest_fremd", "# 1 A\n\nEins.\n");
    let ziel = dir.join("ziel");
    std::fs::create_dir_all(&ziel).unwrap();
    std::fs::write(ziel.join("001-wichtig.md"), "nicht von doc_ingest").unwrap();
    std::fs::write(ziel.join("index.md"), "# andere.md\n").unwrap();

    let out = tools.doc_ingest("vertrag.md", Some("ziel")).unwrap();
    assert!(out.starts_with("ERROR:"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ziel.join("001-wichtig.md")).unwrap(),
        "nicht von doc_ingest"
    );
    assert_eq!(
        std::fs::read_to_string(ziel.join("index.md")).unwrap(),
        "# andere.md\n"
    );
    assert_eq!(std::fs::read_dir(&ziel).unwrap().count(), 2);

    // Auch das Bundle einer ANDEREN Quelle ist fremd.
    std::fs::write(dir.join("anders.md"), "# X\n\nY.\n").unwrap();
    tools.doc_ingest("anders.md", Some("b")).unwrap();
    let out = tools.doc_ingest("vertrag.md", Some("b")).unwrap();
    assert!(out.starts_with("ERROR:"), "{out}");
    assert!(dir.join("b/001-x.md").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein PDF wird an seinen Überschriften geteilt, nicht an den Seiten: § 2
/// beginnt auf Seite 1 und endet auf Seite 2, und das ist EIN Abschnitt. Die
/// Kopf- und Fußzeile jeder Seite ist größer gesetzt als der Text und trotzdem
/// keine Überschrift.
#[cfg(feature = "pdf")]
#[test]
fn doc_ingest_teilt_ein_pdf_an_ueberschriften() {
    let dir = std::env::temp_dir().join(format!("agentkit_docingest_pdf_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        "examples/dokumente/beispiel/vertrag_a.pdf",
        dir.join("vertrag_a.pdf"),
    )
    .unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);

    let out = tools.doc_ingest("vertrag_a.pdf", Some("docs/a")).unwrap();
    assert!(out.contains("in 5 Abschnitt(en)"), "{out}");
    let index = std::fs::read_to_string(dir.join("docs/a/index.md")).unwrap();
    assert!(
        index.contains(
            "[§ 2 Laufzeit und Kündigung](003-2-laufzeit-und-kuendigung.md) - Seiten 1-2"
        ),
        "{index}"
    );
    assert!(
        !index.contains("[Seite "),
        "Fußzeile als Abschnitt: {index}"
    );
    let abschnitt =
        std::fs::read_to_string(dir.join("docs/a/003-2-laufzeit-und-kuendigung.md")).unwrap();
    assert!(abschnitt.contains("pages: \"1-2\""), "{abschnitt}");
    assert!(
        abschnitt.contains("Die Kündigungsfrist beträgt 3 Monate zum Quartalsende."),
        "{abschnitt}"
    );
    assert!(!abschnitt.contains("§ 3"), "{abschnitt}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein PDF ohne erkennbare Gliederung (eine Rechnung) bleibt bei einem
/// Abschnitt je Seite.
#[cfg(feature = "pdf")]
#[test]
fn doc_ingest_faellt_ohne_gliederung_auf_seiten_zurueck() {
    let dir = std::env::temp_dir().join(format!("agentkit_docingest_rg_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        "examples/accounts_payable/inbox/rechnung_sauber.pdf",
        dir.join("rechnung.pdf"),
    )
    .unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);

    tools.doc_ingest("rechnung.pdf", Some("docs/r")).unwrap();
    let index = std::fs::read_to_string(dir.join("docs/r/index.md")).unwrap();
    assert!(index.contains("* [Seite 1: "), "{index}");
    std::fs::remove_dir_all(&dir).ok();
}

// Human-in-the-Loop OHNE Sonderwerkzeug: Der Agent stellt eine Rückfrage, indem er seinen Zug
// beendet; die Antwort des Menschen kommt als nächste Nachricht, und er macht mit vollem
// Gesprächsverlauf weiter. (Ersetzt das frühere `ask_user`-Werkzeug — die agentische Schleife
// kann das nativ, weil die Kurzzeit-Memory über die Züge erhalten bleibt.)
#[test]
fn interactive_followup_question_continues_with_history() {
    use agentkit::{build_coding_agent, ApproveFn, CodingAgentConfig, McpHub};
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("agentkit_followup_{}", std::process::id()));
    // Zug 1: Rückfrage (kein Tool-Call -> der Zug endet). Zug 2: finale Antwort.
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("Welche Kostenstelle für Lieferant X?")],
        vec![Chunk::text("Erledigt: gebucht auf KST-4200.")],
    ]));
    let cfg = CodingAgentConfig {
        workspace: dir.to_str().unwrap(),
        strategy: Strategy::Plain,
        max_steps: 5,
        skills: None,
        agents: None,
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: false,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 120,
        dry_run: false,
        extra_tools: None,
        helper_ctx_budget: None,
        // Dieser Test sagt nichts über Projekt-Instruktionen aus. Ohne das
        // hinge er daran, ob die Entwicklerin eine globale `AGENTS.md` hat.
        project_instructions: false,
    };
    let approve: ApproveFn = Arc::new(|_| true);
    let (mut agent, _p, _s, _r, _b, _c) =
        build_coding_agent(llm, &cfg, approve, Arc::new(McpHub::empty()));

    // Kein Sonderwerkzeug mehr für Rückfragen.
    assert!(!agent.tools.has("ask_user"));

    // Zug 1: Der Agent fragt zurück und beendet den Zug.
    let question = agent.run("Verbuche die Rechnung von Lieferant X.");
    assert!(
        question.contains("Kostenstelle"),
        "erwartete Rückfrage, bekam: {question}"
    );

    // Zug 2: Die Antwort des Menschen als nächste Nachricht — der Agent macht weiter.
    let done = agent.run("Kostenstelle KST-4200 (Marketing).");
    assert!(
        done.contains("KST-4200"),
        "erwartete Fortsetzung, bekam: {done}"
    );

    // Der Verlauf trägt beide Züge: die erste Aufgabe UND die spätere Antwort — Kontext bleibt.
    let convo = serde_json::to_string(&agent.memory.messages).unwrap();
    assert!(
        convo.contains("Lieferant X") && convo.contains("KST-4200"),
        "Gesprächsverlauf unvollständig: {convo}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Benutzer-Config (~/.agentkit)

/// Die frische Vorlage, die das Setup-Skript schreibt, darf keinen Anbieter
/// *aktivieren*: ihre Zugangsdaten sind Platzhalter (`<…>`) und müssen übersprungen
/// werden. Sonst bekäme der Anwender statt des Demo-Fallbacks ein 401 vom Endpunkt.
/// Unkritische Defaults (`api_version`, `model`) dürfen dagegen durchgereicht werden.
#[test]
fn config_template_activates_no_provider_until_filled_in() {
    let cfg: Value = serde_json::from_str(agentkit::CONFIG_TEMPLATE).unwrap();
    let pairs = agentkit::config_env_pairs(&cfg);
    for (k, v) in &pairs {
        assert!(
            !matches!(
                k.as_str(),
                "AZURE_OPENAI_API_KEY"
                    | "AZURE_OPENAI_ENDPOINT"
                    | "AZURE_OPENAI_DEPLOYMENT"
                    | "OPENAI_API_KEY"
                    | "OPENAI_BASE_URL"
            ),
            "Platzhalter aus der Vorlage wurde gesetzt: {k}={v}"
        );
    }
}

/// `models` in der Config: benannte Einträge aus Anbieter + Modell. Halbe
/// Einträge und Platzhalter fallen weg, statt später einen kaputten Aufruf
/// zu bauen.
#[test]
fn config_models_liest_benannte_eintraege() {
    let cfg = json!({
        "models": {
            "schnell": { "provider": "OpenAI", "model": " gpt-4o-mini " },
            "gross": { "provider": "anthropic", "model": "claude-opus-5" },
            "halb": { "provider": "azure" },
            "vorlage": { "provider": "azure", "model": "<DEIN-DEPLOYMENT>" }
        }
    });
    let models = agentkit::models_from(&cfg);
    let kurz: Vec<(&str, &str, &str)> = models
        .iter()
        .map(|m| (m.name.as_str(), m.provider.as_str(), m.model.as_str()))
        .collect();
    assert_eq!(
        kurz,
        [
            ("gross", "anthropic", "claude-opus-5"),
            ("schnell", "openai", "gpt-4o-mini"),
        ]
    );
    assert!(agentkit::models_from(&json!({})).is_empty());
    // Die Vorlage selbst nennt keine Modelle.
    let vorlage: Value = serde_json::from_str(agentkit::CONFIG_TEMPLATE).unwrap();
    assert!(agentkit::models_from(&vorlage).is_empty());
}

/// Der Kern von `/model`: wer die Hülle hält — Agent, Sub-Agent, Schwarm —
/// spricht nach dem Wechsel mit dem neuen Modell, ohne neu gebaut zu werden.
#[test]
fn switch_llm_wechselt_fuer_alle_halter() {
    let alt = Arc::new(FakeLlm::new(vec![vec![Chunk::text("alt")]]));
    let neu = Arc::new(FakeLlm::new(vec![vec![Chunk::text("neu")]]));
    let switch = Arc::new(agentkit::SwitchLlm::new(alt.clone(), "fake:alt"));
    let halter: Arc<dyn agentkit::Llm> = switch.clone();
    let mut agent = Agent::builder(halter).strategy(Strategy::Plain).build();

    assert_eq!(agent.run("eins"), "alt");
    switch.set(neu.clone(), "fake:neu");
    assert_eq!(switch.label(), "fake:neu");
    assert_eq!(agent.run("zwei"), "neu");
    assert_eq!((alt.calls(), neu.calls()), (1, 1));
}

/// `/model NAME` mit einem Namen, den die Config nicht kennt, lässt das
/// aktive Modell stehen und nennt die Auswahl; im Demo-Modus wird gar nicht
/// umgeschaltet (der Demo-Agent hat nur die Demo-Werkzeuge).
#[test]
fn switch_model_lehnt_unbekanntes_und_demo_ab() {
    let models = vec![agentkit::ModelEntry {
        name: "schnell".into(),
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
    }];
    let switch = agentkit::SwitchLlm::new(Arc::new(FakeLlm::new(vec![])), "fake:alt");
    let e = agentkit::demo::switch_model(&switch, &models, "gibtsnicht", None).unwrap_err();
    assert!(e.contains("gibtsnicht") && e.contains("schnell"), "{e}");
    assert_eq!(switch.label(), "fake:alt");

    let demo = agentkit::SwitchLlm::new(Arc::new(FakeLlm::new(vec![])), "demo (kein Netz)");
    let e = agentkit::demo::switch_model(&demo, &models, "schnell", None).unwrap_err();
    assert!(e.contains("Demo"), "{e}");
    assert_eq!(demo.label(), "demo (kein Netz)");
}

/// Lokaler OpenAI-kompatibler Server via Config: `openai.base_url` wird auf
/// `OPENAI_BASE_URL` abgebildet — ohne API-Key (leer bleibt ungesetzt), denn
/// Ollama & Co. verlangen keinen.
#[test]
fn config_maps_local_base_url_to_env() {
    let cfg = json!({
        "openai": { "api_key": "", "model": "llama3.1", "base_url": "http://localhost:11434/v1" }
    });
    let pairs = agentkit::config_env_pairs(&cfg);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("OPENAI_BASE_URL"), Some("http://localhost:11434/v1"));
    assert_eq!(get("OPENAI_MODEL"), Some("llama3.1"));
    assert_eq!(get("OPENAI_API_KEY"), None);
}

/// Ausgefüllte Config -> `AZURE_OPENAI_*`; `provider` -> `AGENTKIT_PROVIDER`; der freie
/// `env`-Block wird durchgereicht. Leere Felder (hier `openai.api_key`) bleiben ungesetzt.
#[test]
fn config_maps_azure_values_to_env() {
    let cfg = json!({
        "provider": "azure",
        "azure": {
            "endpoint": "https://demo.openai.azure.com",
            "api_key": "geheim",
            "deployment": "gpt-4o",
            "api_version": "2024-10-21"
        },
        "openai": { "api_key": "", "model": "gpt-4o-mini" },
        "env": { "HTTPS_PROXY": "http://proxy:8080" }
    });
    let pairs = agentkit::config_env_pairs(&cfg);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(
        get("AZURE_OPENAI_ENDPOINT"),
        Some("https://demo.openai.azure.com")
    );
    assert_eq!(get("AZURE_OPENAI_API_KEY"), Some("geheim"));
    assert_eq!(get("AZURE_OPENAI_DEPLOYMENT"), Some("gpt-4o"));
    assert_eq!(get("AZURE_OPENAI_API_VERSION"), Some("2024-10-21"));
    assert_eq!(get("AGENTKIT_PROVIDER"), Some("azure"));
    assert_eq!(get("HTTPS_PROXY"), Some("http://proxy:8080"));
    // Leeres Feld -> gar nicht erst gesetzt (sonst bräche der Azure-Pfad).
    assert_eq!(get("OPENAI_API_KEY"), None);
    // `model` steht aber drin — der OpenAI-Pfad braucht nur den Key zusätzlich.
    assert_eq!(get("OPENAI_MODEL"), Some("gpt-4o-mini"));
}

/// `allow`-Liste (dauerhafte Freigabe für `run_shell`, s. `agentkit_app::Permissions`)
/// wird kommagetrennt auf `AGENTKIT_ALLOW` abgebildet — dieselbe Vorbereitung, in die
/// `agentkit_app` sie später mit `allow_aus_liste` wieder zerlegt.
#[test]
fn config_maps_allow_liste_zu_env() {
    let cfg = json!({ "allow": ["docker", "git"] });
    let pairs = agentkit::config_env_pairs(&cfg);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("AGENTKIT_ALLOW"), Some("docker,git"));
}

/// `"web_fetch": true` switches the tool on through `AGENTKIT_WEB_FETCH`; any
/// other value sets nothing, so the tool stays off.
#[test]
fn config_web_fetch_true_maps_to_env() {
    let get = |cfg: Value| {
        agentkit::config_env_pairs(&cfg)
            .into_iter()
            .find(|(n, _)| n == "AGENTKIT_WEB_FETCH")
            .map(|(_, v)| v)
    };
    assert_eq!(get(json!({ "web_fetch": true })), Some("1".to_string()));
    assert_eq!(get(json!({ "web_fetch": false })), None);
    assert_eq!(get(json!({ "web_fetch": "true" })), None);
    assert_eq!(get(json!({})), None);
}

/// Eine leere `allow`-Liste erzeugt kein Paar — sonst würde `AGENTKIT_ALLOW=` gesetzt
/// und eine leere Umgebungsvariable ließe sich nicht mehr von "nicht gesetzt" unterscheiden.
#[test]
fn config_leere_allow_liste_erzeugt_kein_paar() {
    let cfg = json!({ "allow": [] });
    let pairs = agentkit::config_env_pairs(&cfg);
    assert!(pairs.iter().all(|(k, _)| k != "AGENTKIT_ALLOW"));
}

/// Platzhalter/Leerstrings in der `allow`-Liste werden übersprungen wie überall sonst
/// in der Config — konsistent mit `is_placeholder`.
#[test]
fn config_allow_liste_ueberspringt_platzhalter() {
    let cfg = json!({ "allow": ["", "  ", "<PROGRAMM>", "git"] });
    let pairs = agentkit::config_env_pairs(&cfg);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("AGENTKIT_ALLOW"), Some("git"));
}

/// `allow_aus_liste` zerlegt den kommagetrennten `AGENTKIT_ALLOW`-Wert, trimmt und
/// verwirft Leereinträge — die Gegenrichtung zu `config_env_pairs`.
#[test]
fn allow_aus_liste_trennt_trimmt_und_verwirft_leeres() {
    let set = agentkit::allow_aus_liste(" docker ,git ,, ls  ");
    assert_eq!(
        set,
        ["docker", "git", "ls"]
            .into_iter()
            .map(String::from)
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert!(agentkit::allow_aus_liste("").is_empty());
    assert!(agentkit::allow_aus_liste("   ,  ,").is_empty());
}

/// Ein mehrwortiger Eintrag darf keine Regel erzeugen, die beim Prüfen nie träfe —
/// geprüft wird beim Befehl ebenfalls nur das erste Wort.
#[test]
fn allow_aus_liste_nimmt_nur_das_erste_wort() {
    let set = agentkit::allow_aus_liste("git status, cargo test --all");
    assert_eq!(
        set,
        ["git", "cargo"]
            .into_iter()
            .map(String::from)
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert_eq!(agentkit::shell_programm("  ls -la  "), "ls");
    assert_eq!(agentkit::shell_programm(""), "");
}

/// `add_allow_entry` legt die Config an, wenn sie fehlt, trägt das Programm ein und
/// verdoppelt einen bereits vorhandenen Eintrag nicht.
#[test]
fn add_allow_entry_legt_config_an_und_ist_idempotent() {
    let (dir, _guard) = isoliertes_home("allow_entry");
    let (pfad, neu) = agentkit::add_allow_entry("docker").unwrap();
    assert!(neu, "erster Eintrag muss neu sein");
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&pfad).unwrap()).unwrap();
    assert_eq!(cfg["allow"], json!(["docker"]));

    let (_, neu) = agentkit::add_allow_entry("docker").unwrap();
    assert!(!neu, "derselbe Eintrag ist kein zweites Mal neu");
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&pfad).unwrap()).unwrap();
    assert_eq!(cfg["allow"], json!(["docker"]), "kein Duplikat");
    std::fs::remove_dir_all(&dir).ok();
}

/// Eine `config.json`, deren Wurzel kein JSON-Objekt ist (von Hand kaputt editiert),
/// darf den Prozess nicht mit einem `Value`-Index-Panic mitreißen — `add_allow_entry`
/// muss das als `Err` melden.
#[test]
fn add_allow_entry_meldet_fehler_statt_zu_paniken_bei_falscher_wurzel() {
    let (dir, _guard) = isoliertes_home("allow_entry_kaputt");
    std::fs::write(dir.join("config.json"), "\"nur ein string\"").unwrap();
    let err = agentkit::add_allow_entry("docker").unwrap_err();
    assert!(err.contains("config.json"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------- Robustheit: Stream-Retry mit Backoff

/// Schlägt die ersten `fails` Stream-Aufrufe fehl (transienter Fehler), danach
/// delegiert es an ein FakeLlm — testet den Retry-Pfad des Harness.
struct FlakyLlm {
    fails: std::sync::atomic::AtomicUsize,
    inner: FakeLlm,
}

impl agentkit::Llm for FlakyLlm {
    fn complete(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<agentkit::Message, String> {
        self.inner.complete(messages, tools)
    }

    fn stream(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        use std::sync::atomic::Ordering;
        if self.fails.load(Ordering::SeqCst) > 0 {
            self.fails.fetch_sub(1, Ordering::SeqCst);
            return Err("HTTP 429 (Rate-Limit): zu viele Anfragen".to_string());
        }
        self.inner.stream(messages, tools)
    }
}

/// Ein LLM, das immer denselben Fehler liefert und seine Aufrufe zählt.
struct RateLimitedLlm {
    error: String,
    calls: std::sync::atomic::AtomicUsize,
}

impl agentkit::Llm for RateLimitedLlm {
    fn complete(&self, _m: &[Value], _t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        Err(self.error.clone())
    }

    fn stream(
        &self,
        _m: &[Value],
        _t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(self.error.clone())
    }
}

/// Ein LLM, das die ersten `fails` Versuche mit `error` abweist.
struct RetryAfterLlm {
    fails: std::sync::atomic::AtomicUsize,
    error: String,
    inner: FakeLlm,
}

impl agentkit::Llm for RetryAfterLlm {
    fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        self.inner.complete(m, t)
    }

    fn stream(
        &self,
        m: &[Value],
        t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        use std::sync::atomic::Ordering;
        if self.fails.load(Ordering::SeqCst) > 0 {
            self.fails.fetch_sub(1, Ordering::SeqCst);
            return Err(self.error.clone());
        }
        self.inner.stream(m, t)
    }
}

/// Das genannte Fenster bestimmt die Wartezeit, nicht der (viel kürzere)
/// exponentielle Backoff — sonst landet der zweite Versuch im selben Limit.
/// Absichtlich nur 300 ms: die Sperre ist prozessweit, ein längeres Fenster
/// hier würde die übrigen Tests ausbremsen.
#[test]
fn retry_after_bestimmt_die_wartezeit() {
    let llm = Arc::new(RetryAfterLlm {
        fails: std::sync::atomic::AtomicUsize::new(1),
        error: "HTTP 429 (Rate-Limit), Retry-After: 0.3s: rate_limit_exceeded".to_string(),
        inner: FakeLlm::new(vec![vec![Chunk::text("Antwort nach dem Warten.")]]),
    });
    let mut agent = Agent::builder(llm)
        .tools(ToolRegistry::new())
        .retry_backoff_ms(1) // eigener Backoff wäre 1 ms — das Fenster gewinnt
        .build();

    let start = std::time::Instant::now();
    assert_eq!(agent.run("hi"), "Antwort nach dem Warten.");
    assert!(
        start.elapsed() >= std::time::Duration::from_millis(250),
        "hat das Retry-After nicht abgewartet: {:?}",
        start.elapsed()
    );
}

/// Nennt der Provider ein Fenster jenseits der Obergrenze, sind weitere Versuche
/// garantiert vergeblich — der Loop bricht nach EINEM Versuch ab, statt zwei
/// weitere Anfragen gegen dasselbe Rate-Limit zu schicken. Der Test belegt
/// zugleich, dass `Retry-After` überhaupt im Retry-Pfad ankommt und nicht bloß
/// in der Fehlermeldung steht.
#[test]
fn retry_after_jenseits_der_obergrenze_bricht_sofort_ab() {
    let llm = Arc::new(RateLimitedLlm {
        error: "HTTP 429 (Rate-Limit), Retry-After: 300s: rate_limit_exceeded".to_string(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut agent = Agent::builder(llm.clone())
        .tools(ToolRegistry::new())
        // Backoff aktiv — sonst greift der „gar nicht warten"-Kurzschluss.
        .retry_backoff_ms(500)
        .build();

    let start = std::time::Instant::now();
    assert_eq!(agent.run("hi"), "(keine Antwort)");
    assert_eq!(
        llm.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "es hätte nur EIN Versuch sein dürfen"
    );
    // Ohne die Auswertung wären es 3 Versuche mit 500 ms + 1000 ms Backoff.
    assert!(
        start.elapsed() < std::time::Duration::from_millis(400),
        "hat trotzdem gewartet: {:?}",
        start.elapsed()
    );
}

#[test]
fn stream_retry_recovers_after_transient_failures() {
    // 2 Fehlversuche, der 3. Versuch (innerhalb desselben Schritts) liefert.
    let llm = Arc::new(FlakyLlm {
        fails: std::sync::atomic::AtomicUsize::new(2),
        inner: FakeLlm::new(vec![vec![Chunk::text("Antwort trotz Rate-Limit.")]]),
    });
    let mut agent = Agent::builder(llm)
        .tools(ToolRegistry::new())
        .retry_backoff_ms(0) // Tests warten nicht
        .build();
    assert_eq!(agent.run("hi"), "Antwort trotz Rate-Limit.");
}

#[test]
fn stream_retry_gives_up_after_three_failures() {
    let llm = Arc::new(FlakyLlm {
        fails: std::sync::atomic::AtomicUsize::new(99),
        inner: FakeLlm::new(vec![]),
    });
    let mut agent = Agent::builder(llm)
        .tools(ToolRegistry::new())
        .retry_backoff_ms(0)
        .build();
    let mut saw_error = false;
    let out = agent.run_with_events("hi", None, |ev| {
        if let EventData::Error { error, .. } = &ev.data {
            saw_error = true;
            assert!(error.contains("429"), "war: {error}");
        }
    });
    assert_eq!(out, "(keine Antwort)");
    assert!(saw_error, "ERROR-Event mit HTTP-Status erwartet");
}

// ------------------------------------------------ verify_before_final (Selbstcheck)

fn verify_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.add(
        "write_file",
        "Schreibt eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        |_| Ok("geschrieben".to_string()),
    );
    reg.add(
        "run_shell",
        "Führt einen Befehl aus.",
        json!({"type":"object","properties":{"command":{"type":"string"}}}),
        |_| Ok("Tests grün".to_string()),
    );
    reg
}

#[test]
fn verify_nudge_blocks_unverified_finish() {
    // Zug 1: write_file. Zug 2: will fertig sein (kein Check) -> Nudge statt Ende.
    // Zug 3: run_shell (Check). Zug 4: finale Antwort geht durch.
    let turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", "{\"path\":\"a.txt\"}")],
        vec![Chunk::text("Fertig, alles erledigt.")],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            "{\"command\":\"pytest\"}",
        )],
        vec![Chunk::text("Fertig — Check ausgeführt.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Fertig — Check ausgeführt.");
    // Der Nudge steht genau einmal als User-Nachricht in der Historie.
    let nudges = agent
        .memory
        .messages
        .iter()
        .filter(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("Halt:"))
        })
        .count();
    assert_eq!(nudges, 1);
}

#[test]
fn verify_nudge_not_repeated_and_skipped_after_check() {
    // Nach write_file + run_shell im selben Lauf ist der Abschluss sofort erlaubt.
    let turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", "{\"path\":\"a.txt\"}")],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            "{\"command\":\"pytest\"}",
        )],
        vec![Chunk::text("Fertig nach Check.")],
    ];
    let llm = Arc::new(FakeLlm::new(turns));
    let mut agent = Agent::builder(llm.clone())
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Fertig nach Check.");
    assert_eq!(llm.calls(), 3, "kein Nudge-Extra-Turn erwartet");
}

#[test]
fn verify_disabled_keeps_old_behaviour() {
    // Default (aus): Abschluss direkt nach write_file ohne Check.
    let turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", "{\"path\":\"a.txt\"}")],
        vec![Chunk::text("Fertig ohne Check.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Fertig ohne Check.");
}

// -------------------------------------- Memory: Token-Zählung + Session-Persistenz

#[test]
fn memory_tokens_count_tool_call_arguments() {
    let mut mem = ShortTermMemory::new(None);
    mem.add(json!({"role": "assistant", "content": "",
        "tool_calls": [{"id": "c1", "type": "function",
            "function": {"name": "write_file", "arguments": "x".repeat(4000)}}]}));
    // Ohne tool_calls-Zählung wäre das 0 — der Blindfleck aus großen write_file-Argumenten.
    assert!(mem.tokens() > 900, "war: {}", mem.tokens());
}

#[test]
fn memory_save_load_roundtrip() {
    let path = std::env::temp_dir().join(format!("agentkit_sess_{}.json", std::process::id()));
    let path = path.to_str().unwrap().to_string();
    let mut mem = ShortTermMemory::new(Some("System-Prompt"));
    mem.add_user("Erste Frage");
    mem.add(json!({"role": "assistant", "content": "Erste Antwort"}));
    mem.save(&path).unwrap();

    let loaded = ShortTermMemory::load(&path).unwrap();
    assert_eq!(loaded.messages, mem.messages);

    // Fehlende Datei ist KEIN Fehler, sondern eine frische Session.
    let fresh = ShortTermMemory::load("/nirgendwo/gibt/es/das.json").unwrap();
    assert!(fresh.messages.is_empty());
    std::fs::remove_file(&path).ok();
}

// ------------------------------------------------------- git-Tools (read-only)

#[test]
fn git_tools_read_repo_and_reject_option_injection() {
    let dir = std::env::temp_dir().join(format!("agentkit_git_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("f.txt", "hallo\n").unwrap();

    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .expect("git ausführbar")
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    assert!(ct.git_status("").unwrap().contains("main"));
    assert!(ct.git_log("", 10, "").unwrap().contains("init"));
    assert!(ct.git_show("", "HEAD").unwrap().contains("hallo"));

    // Unkommittierte Änderung erscheint im Diff.
    ct.write_file("f.txt", "hallo\nneu\n").unwrap();
    let diff = ct.git_diff("", "", "", false).unwrap();
    assert!(diff.contains("+neu"), "war: {diff}");

    // Options-Injection über Ref/Pfad wird als weicher Fehler abgelehnt.
    assert!(ct
        .git_diff("", "--output=/tmp/x", "", false)
        .unwrap()
        .starts_with("ERROR:"));
    assert!(ct.git_show("", "--help").unwrap().starts_with("ERROR:"));

    // Read-only-Rollen bekommen die git-Tools über READ_ONLY_TOOLS.
    let mut reg = ToolRegistry::new();
    ct.register(&mut reg, Some(agentkit::READ_ONLY_TOOLS));
    for t in ["git_status", "git_diff", "git_log", "git_show"] {
        assert!(reg.has(t), "git-Tool fehlt in READ_ONLY_TOOLS: {t}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn git_tools_outside_repo_are_soft_errors() {
    let dir = std::env::temp_dir().join(format!("agentkit_nogit_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    // Kein Repo -> ERROR-Ergebnis (Modell korrigiert sich), kein harter Fehler.
    assert!(ct.git_status("").unwrap().starts_with("ERROR:"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn git_tools_work_in_subdirectory_repo() {
    // Repo liegt in einem Unterordner des Workspace (wie /app/repo in Containern):
    // der 'dir'-Parameter macht die git-Tools dort nutzbar; Sandbox bleibt bindend.
    let dir = std::env::temp_dir().join(format!("agentkit_gitsub_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("repo/f.txt", "hallo\n").unwrap();
    let repo = dir.join("repo");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git ausführbar")
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    // Ohne dir: Workspace-Root ist kein Repo -> weicher Fehler. Mit dir: klappt.
    assert!(ct.git_status("").unwrap().starts_with("ERROR:"));
    assert!(ct.git_status("repo").unwrap().contains("main"));
    assert!(ct.git_log("repo", 10, "").unwrap().contains("init"));
    // Sandbox-Ausbruch über dir bleibt ein weicher Fehler.
    assert!(ct.git_status("../..").unwrap().starts_with("ERROR:"));
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------- glob_files/grep and .gitignore

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A repository with nested rules, a negation, an ignored folder, a tracked
/// file that an ignore pattern matches and an untracked file that none
/// matches. Every file contains `NEEDLE`.
fn gitignore_repo(name: &str) -> (std::path::PathBuf, ToolRegistry) {
    let dir = std::env::temp_dir().join(format!("agentkit_gi_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let files = [
        (".gitignore", "*.log\n!keep.log\nbuild/\n# NEEDLE\n"),
        ("src/.gitignore", "*.tmp\n# NEEDLE\n"),
        ("src/main.rs", "NEEDLE\n"),
        ("src/cache.tmp", "NEEDLE\n"),
        ("app.log", "NEEDLE\n"),
        ("keep.log", "NEEDLE\n"),
        ("tracked.log", "NEEDLE\n"),
        ("build/out.txt", "NEEDLE\n"),
        ("new.txt", "NEEDLE\n"),
    ];
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    git_in(&dir, &["init", "-q"]);
    git_in(
        &dir,
        &["add", ".gitignore", "src/.gitignore", "src/main.rs"],
    );
    // Tracked means in the index; no commit, so no signing or commit hooks
    // from the developer's global configuration take part.
    git_in(&dir, &["add", "-f", "tracked.log"]);
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut reg, None);
    (dir, reg)
}

/// The file paths in a `glob_files` or `grep` result, sorted.
fn result_paths(result: &str) -> Vec<String> {
    let mut paths: Vec<String> = result
        .lines()
        .map(|line| line.split(':').next().unwrap().to_string())
        .collect();
    paths.sort();
    paths
}

/// Git decides: nested `.gitignore` files and negation apply, tracked files
/// stay visible although a pattern matches them, untracked files that no
/// pattern matches are found. Both tools see the same files.
#[test]
fn glob_and_grep_skip_files_git_ignores() {
    let (dir, reg) = gitignore_repo("skip");
    let expected = vec![
        ".gitignore",
        "keep.log",
        "new.txt",
        "src/.gitignore",
        "src/main.rs",
        "tracked.log",
    ];
    let glob = reg.call("glob_files", json!({"pattern": "**/*"})).unwrap();
    assert_eq!(result_paths(&glob), expected, "{glob}");
    let grep = reg.call("grep", json!({"pattern": "NEEDLE"})).unwrap();
    assert_eq!(result_paths(&grep), expected, "{grep}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn include_ignored_brings_back_the_files_git_ignores() {
    let (dir, reg) = gitignore_repo("include");
    let args = |tool: &str| match tool {
        "glob_files" => json!({"pattern": "**/*", "include_ignored": true}),
        _ => json!({"pattern": "NEEDLE", "include_ignored": true}),
    };
    for tool in ["glob_files", "grep"] {
        let result = reg.call(tool, args(tool)).unwrap();
        let paths = result_paths(&result);
        for ignored in ["app.log", "build/out.txt", "src/cache.tmp"] {
            assert!(paths.contains(&ignored.to_string()), "{tool}: {result}");
        }
        assert_eq!(paths.len(), 9, "{tool}: {result}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A search below the repository root applies the same rules; a root that is
/// ignored itself was named on purpose and is searched unfiltered.
#[test]
fn gitignore_applies_below_the_root_and_not_to_an_ignored_root() {
    let (dir, reg) = gitignore_repo("subdir");
    let src = reg
        .call("grep", json!({"pattern": "NEEDLE", "path": "src"}))
        .unwrap();
    assert_eq!(
        result_paths(&src),
        vec!["src/.gitignore", "src/main.rs"],
        "{src}"
    );
    let build = reg
        .call("glob_files", json!({"pattern": "**/*", "path": "build"}))
        .unwrap();
    assert_eq!(result_paths(&build), vec!["build/out.txt"], "{build}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A file force-added below an ignored root does not make the root count as
/// not ignored: the root is still searched unfiltered.
#[test]
fn a_tracked_file_below_an_ignored_root_keeps_it_unfiltered() {
    let (dir, reg) = gitignore_repo("ignored_root_tracked");
    std::fs::write(dir.join("build/keep.txt"), "NEEDLE\n").unwrap();
    git_in(&dir, &["add", "-f", "build/keep.txt"]);
    let build = reg
        .call("glob_files", json!({"pattern": "**/*", "path": "build"}))
        .unwrap();
    assert_eq!(
        result_paths(&build),
        vec!["build/keep.txt", "build/out.txt"],
        "{build}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A tracked file replaced by a folder in the work tree is listed by Git as a
/// file; the ignore rules still apply inside the folder.
#[test]
fn a_tracked_file_replaced_by_a_folder_stays_filtered() {
    let (dir, reg) = gitignore_repo("typechange");
    std::fs::write(dir.join("config"), "NEEDLE\n").unwrap();
    git_in(&dir, &["add", "config"]);
    std::fs::remove_file(dir.join("config")).unwrap();
    std::fs::create_dir(dir.join("config")).unwrap();
    std::fs::write(dir.join("config/secret.log"), "NEEDLE\n").unwrap();
    std::fs::write(dir.join("config/ok.txt"), "NEEDLE\n").unwrap();
    let grep = reg
        .call("grep", json!({"pattern": "NEEDLE", "glob": "config/**/*"}))
        .unwrap();
    assert_eq!(result_paths(&grep), vec!["config/ok.txt"], "{grep}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Git lists a nested repository as one entry; its files stay searchable.
#[test]
fn files_of_a_nested_repository_stay_visible() {
    let (dir, reg) = gitignore_repo("nested");
    let nested = dir.join("vendor/lib");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("lib.rs"), "NEEDLE\n").unwrap();
    git_in(&nested, &["init", "-q"]);
    let grep = reg
        .call("grep", json!({"pattern": "NEEDLE", "glob": "vendor/**/*"}))
        .unwrap();
    assert_eq!(result_paths(&grep), vec!["vendor/lib/lib.rs"], "{grep}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Outside a Git work tree nothing changes: a `.gitignore` there is not read.
#[test]
fn without_a_repository_gitignore_is_not_applied() {
    let dir = std::env::temp_dir().join(format!("agentkit_gi_norepo_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let inside_a_repo = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .is_ok_and(|out| out.status.success());
    if inside_a_repo {
        // The temp directory belongs to a repository on this machine; the
        // case under test cannot be set up here.
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(dir.join("app.log"), "NEEDLE\n").unwrap();
    let mut reg = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut reg, None);
    let grep = reg.call("grep", json!({"pattern": "NEEDLE"})).unwrap();
    assert_eq!(result_paths(&grep), vec!["app.log"], "{grep}");
    std::fs::remove_dir_all(&dir).ok();
}

/// The Git filter runs without approval, so the repository configuration must
/// not start a program through it (same hardening as the `git_*` tools).
#[cfg(unix)]
#[test]
fn gitignore_filter_starts_no_program_from_the_repo_config() {
    let (dir, reg) = gitignore_repo("fsmonitor");
    let marker = dir.join("STARTED");
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join(".git/config"))
        .unwrap();
    use std::io::Write;
    let touch = format!("touch '{}'", marker.display());
    writeln!(config, "[core]\n\tfsmonitor = \"{touch}; false\"").unwrap();
    writeln!(config, "\tpager = \"{touch}; cat\"").unwrap();
    drop(config);
    let grep = reg.call("grep", json!({"pattern": "NEEDLE"})).unwrap();
    assert!(grep.contains("src/main.rs"), "{grep}");
    // The filter ran: without it the ignored `app.log` would be listed too.
    assert!(!grep.contains("app.log"), "{grep}");
    assert!(!marker.exists(), "git started a program from .git/config");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------- Kontext-Report

/// `/context`-Datenbasis ohne ctxman: der Report gruppiert die
/// `ShortTermMemory`-Spiegelung nach Abschnitten, zählt die Tool-Schemas mit
/// und trägt das Builder-Budget.
#[test]
fn context_report_zaehlt_abschnitte_und_summe() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c1", "echo", "{\"text\":\"hi\"}")],
        vec![Chunk::text("Fertig.")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add(
        "echo",
        "Gibt den Text zurück.",
        json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
        |args: Value| Ok(args["text"].as_str().unwrap_or("").to_string()),
    );
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .system("Du bist ein Test-Agent.")
        .retry_backoff_ms(0)
        .build();
    agent.run("Sag hi per echo.");

    let report = agentkit::context_report(&agent);
    assert!(!report.managed);
    assert_eq!(report.budget, 8000); // Builder-Default
    let get = |label: &str| report.segments.iter().find(|s| s.label == label);
    let sys = get("System-Prompt").expect("System-Prompt fehlt");
    assert_eq!(sys.count, 1);
    assert!(sys.tokens > 0);
    let schemas = get("Tool-Schemas").expect("Tool-Schemas fehlen");
    assert_eq!(schemas.count, 1);
    assert!(schemas.tokens > 0);
    assert_eq!(get("User-Nachrichten").unwrap().count, 1);
    assert_eq!(get("Tool-Aufrufe").unwrap().count, 1);
    assert_eq!(get("Tool-Ergebnisse").unwrap().count, 1);
    assert_eq!(get("Assistant-Antworten").unwrap().count, 1);
    // Leere Abschnitte tauchen nicht auf, die Summe passt zur Abschnittsliste.
    assert!(get("Verlaufs-Zusammenfassung").is_none());
    assert_eq!(
        report.total,
        report.segments.iter().map(|s| s.tokens).sum::<usize>()
    );
}

// Der Erweiterungspunkt für Frontends (`CodingAgentConfig::extra_tools`): das
// injizierte Tool muss im fertigen Agenten UND in der MCP-freien Basis-Registry
// liegen — sonst verschwindet es beim Neuverdrahten (REPL `/mcp`, TUI F2).
// Zusätzlich muss der Callback den Lauf-Kontext des fertigen Agenten sehen
// (derselbe `RunHandle`), sonst erreicht ein Tool den aktiven Bus nie.
#[test]
fn extra_tools_landen_in_agent_und_mcp_base() {
    use agentkit::{build_coding_agent, ApproveFn, CodingAgentConfig, McpHub, RunHandle};
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!("agentkit_extra_{}", std::process::id()));
    // Der Callback merkt sich den übergebenen Lauf-Kontext zum Vergleich.
    let seen_run: Arc<Mutex<Option<RunHandle>>> = Arc::new(Mutex::new(None));
    let seen_roles = Arc::new(Mutex::new(Vec::<String>::new()));
    let extra = {
        let seen_run = seen_run.clone();
        let seen_roles = seen_roles.clone();
        Arc::new(
            move |reg: &mut agentkit::ToolRegistry, ctx: &agentkit::ExtraToolCtx| {
                *seen_run.lock().unwrap() = Some(ctx.run.clone());
                *seen_roles.lock().unwrap() = ctx.roles.iter().map(|r| r.name.clone()).collect();
                reg.add(
                    "mein_frontend_tool",
                    "Testwerkzeug des Frontends.",
                    serde_json::json!({"type": "object", "properties": {}}),
                    |_| Ok("ok".to_string()),
                );
            },
        )
    };

    let cfg = CodingAgentConfig {
        workspace: dir.to_str().unwrap(),
        strategy: Strategy::Plain,
        max_steps: 3,
        skills: None,
        agents: None,
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: true,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 120,
        dry_run: false,
        extra_tools: Some(extra),
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("fertig")]]));
    let approve: ApproveFn = Arc::new(|_| true);
    let (agent, _p, _s, _r, mcp_base, _c) =
        build_coding_agent(llm, &cfg, approve, Arc::new(McpHub::empty()));

    assert!(agent.tools.has("mein_frontend_tool"));
    assert!(
        mcp_base.has("mein_frontend_tool"),
        "Tool fehlt in der MCP-freien Basis — ein /mcp-Toggle würde es verlieren"
    );
    // Der Callback sieht die aktiven Rollen (für rollenbasierte Frontend-Tools).
    assert!(seen_roles.lock().unwrap().iter().any(|r| r == "explorer"));
    // Und denselben Lauf-Kontext wie der fertige Agent: derselbe Bus zur Laufzeit.
    let ctx_run = seen_run.lock().unwrap().clone().expect("kein RunHandle");
    assert!(ctx_run.bus().is_none() && agent.run_handle().bus().is_none());
    let bus = agentkit::EventBus::new();
    let rx = bus.subscribe();
    let mut agent = agent;
    agent.run_on_bus("los", &bus, 7, None, "");
    // Während des Laufs war der Bus gesetzt; danach bleibt er stehen — der
    // Callback-Handle zeigt dieselbe Zelle, also auch dasselbe Ergebnis.
    assert!(ctx_run.bus().is_some());
    // `try_iter`, nicht `iter`: der Bus lebt im RunHandle weiter, ein blockierendes
    // `iter()` würde nie enden.
    assert!(rx.try_iter().count() > 0);

    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------- ctxman (nur mit Feature `ctxman`)

#[cfg(feature = "ctxman")]
mod ctxman_integration {
    use super::*;
    use agentkit::{ManagedContext, ManagedContextConfig};

    #[test]
    fn compaction_prompt_includes_tool_name_and_structured_instructions() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxtoolname_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let llm = Arc::new(FakeLlm::new(vec![]));
        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 100_000;
        cfg.compaction_llm = Some(llm.clone());
        let ctx = ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))).unwrap();

        ctx.add_user("Run the tests");
        ctx.add_assistant(
            None,
            &[json!({
                "id": "call_1",
                "type": "function",
                "function": {"name": "run_shell", "arguments": "{\"cmd\":\"cargo test\"}"}
            })],
        );
        ctx.add_tool_result("call_1", "run_shell", "12 passed");
        ctx.add_assistant(Some("Done"), &[]);
        assert!(ctx.compact_now());

        let requests = llm.seen_completes.lock().unwrap();
        let prompt = requests[0][0]["content"].as_str().unwrap();
        assert!(prompt.contains("[tool_call: run_shell]"), "{prompt}");
        assert!(prompt.contains("FEHLVERSUCHE:"), "{prompt}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ein Coding-Agent liest eine Datei und arbeitet mehrere Züge daran. Mit der
    /// TTL der Spec-Default-Policy (2 Züge) war der Inhalt dann längst weg — und
    /// der Agent las dieselbe Datei erneut.
    ///
    /// Gemessen im SWE-bench-Lauf ctxfix-25: 280 wiederholte `read_file`-Aufrufe,
    /// Median-Abstand 3 Züge, 56 % jenseits der alten TTL. agentkit setzt deshalb
    /// eine eigene Lebensdauer; dieser Test nagelt sie fest, damit sie nicht bei
    /// der nächsten Berührung der Policy still auf den Spec-Wert zurückfällt.
    #[test]
    fn tool_ergebnisse_ueberleben_mehr_als_zwei_zuege() {
        let dir = std::env::temp_dir().join(format!("agentkit_ttl_{}", std::process::id()));
        let ctx = ManagedContext::new(
            ManagedContextConfig::new(dir.clone()),
            Arc::new(FakeLlm::new(vec![])),
        )
        .expect("Kontext muss bauen");

        let ttl = ctx
            .policy_tool_result_ttl()
            .expect("tool_result braucht eine TTL");
        assert!(
            ttl >= 8,
            "tool_result lebt nur {ttl} Züge — ein gelesener Dateiinhalt ist weg,              bevor der Agent mit ihm fertig ist"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ende-zu-Ende: eine VERWAISTE Unit wird geheilt, und die gerenderten
    /// Nachrichten erfüllen danach die Ordnungszusicherung von OpenAI.
    ///
    /// Das ist der Fehler, der 10 von 64 Polyglot-Tasks getötet hat. Der
    /// Agent bricht mitten im Lauf ab (oder ein Ergebnis wird evicted), die
    /// Unit ist unvollständig, `messages()` hängt ein Platzhalter-Ergebnis an
    /// — mit der HÖCHSTEN seq. Die Antwort stand danach hinter allem anderen,
    /// und der Provider lehnte den ganzen Request ab:
    ///
    ///   HTTP 400: An assistant message with 'tool_calls' must be followed by
    ///             tool messages responding to each 'tool_call_id'
    #[test]
    fn geheilte_unit_erfuellt_die_openai_ordnung() {
        let dir = std::env::temp_dir().join(format!("agentkit_heal_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let llm = Arc::new(FakeLlm::new(vec![]));
        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm).unwrap();

        ctx.add_user("mach was");
        // Ein Aufruf OHNE Ergebnis — die verwaiste Unit.
        ctx.add_assistant(
            None,
            &[json!({
                "id": "call_1",
                "type": "function",
                "function": {"name": "run_shell", "arguments": "{}"}
            })],
        );
        // Danach geht der Verkehr weiter, das Ergebnis fehlt weiterhin.
        ctx.add_user("und weiter");

        let messages = ctx.messages().expect("Render muss gelingen");
        for (i, m) in messages.iter().enumerate() {
            let Some(calls) = m.get("tool_calls").and_then(|v| v.as_array()) else {
                continue;
            };
            let folgend: Vec<&str> = messages[i + 1..]
                .iter()
                .take_while(|n| n["role"] == "tool")
                .filter_map(|n| n["tool_call_id"].as_str())
                .collect();
            for c in calls {
                let id = c["id"].as_str().unwrap_or("");
                assert!(
                    folgend.contains(&id),
                    "auf die tool_calls-Nachricht {i} folgt keine Antwort für '{id}';                      Rollen danach: {:?}",
                    messages[i + 1..]
                        .iter()
                        .map(|n| n["role"].as_str().unwrap_or("?"))
                        .collect::<Vec<_>>()
                );
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Prüft die Lücke, auf die sich der `/rewind`-Hinweis stützt: startet man
    /// mit einer `--session`-Datei UND einem frischen `--ctx`-Verzeichnis,
    /// muss der geladene Verlauf auch im ctxman-Kontext landen — sonst begänne
    /// das Modell bei null, obwohl der Spiegel den Verlauf trägt.
    #[test]
    fn frischer_ctx_uebernimmt_geladenen_verlauf() {
        let dir = std::env::temp_dir().join(format!("agentkit_replay_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm.clone()).unwrap();

        // Ein "geladener" Verlauf, wie ihn load_session in memory legt.
        let mut geladen = ShortTermMemory::new(Some("Testsystem"));
        geladen.add_user("frueher gefragt");
        geladen.add(agentkit::to_assistant_dict(
            Some("frueher geantwortet"),
            &[],
        ));

        let mut agent = Agent::builder(llm.clone())
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        agent.adopt_history(geladen);
        agent.run("und jetzt?");

        // Der erste Modell-Call muss den geladenen Verlauf enthalten.
        let seen = llm.seen_messages.lock().unwrap();
        let erster = &seen[0];
        let texte: String = erster
            .iter()
            .map(|m| m["content"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            texte.contains("frueher gefragt") && texte.contains("frueher geantwortet"),
            "geladener Verlauf fehlt im ctxman-Kontext: {texte}"
        );
        drop(seen);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Mit verwaltetem Kontext legt der Agent zweierlei in den Strom, das der
    /// Betrachter für seine Speicherkarte braucht: die ctxman-Ereignisse jedes
    /// Schritts (`ctx_events`) und im Kontext-Datensatz jedes Segment einzeln
    /// samt Policy (`ctx`). Ohne beides wäre der GC nur in `events.jsonl` zu
    /// sehen — und bei Helfern ohne `state_dir` gar nicht.
    #[test]
    fn verwalteter_kontext_legt_segmente_und_gc_ereignisse_auf_den_bus() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        let bus = EventBus::new();
        let q = bus.subscribe();
        agent.run_on_bus("hallo", &bus, -1, None, "");

        let mut ctx_events = Vec::new();
        let mut snapshots = Vec::new();
        while let Ok(ev) = q.try_recv() {
            if let EventData::Structured { kind, payload } = ev.data {
                if kind == agentkit::CTX_EVENTS {
                    ctx_events.push(payload);
                } else if kind == agentkit::CONTEXT_SNAPSHOT {
                    snapshots.push(payload);
                }
            }
        }

        let typen: Vec<&str> = ctx_events
            .iter()
            .flat_map(|p| p["events"].as_array().unwrap())
            .filter_map(|e| e["event_type"].as_str())
            .collect();
        assert!(typen.contains(&"segment_appended"), "{typen:?}");
        assert!(typen.contains(&"render_served"), "{typen:?}");
        assert_eq!(ctx_events[0]["step"], 1);

        let segmente = snapshots[0]["ctx"]["segments"].as_array().unwrap();
        let arten: Vec<&str> = segmente.iter().filter_map(|s| s["kind"].as_str()).collect();
        assert!(
            arten.contains(&"system_prompt") && arten.contains(&"user_msg"),
            "{arten:?}"
        );
        assert_eq!(segmente[0]["state"], "live");
        assert!(snapshots[0]["ctx"]["watermarks"]["soft"].as_f64().is_some());
        assert_eq!(snapshots[0]["ctx"]["budget"], 50_000);
    }

    /// Der volle Weg: kleiner Budget-Rahmen, ein riesiges Tool-Ergebnis wird
    /// externalisiert (Summary + Ref-Hinweis im Kontext), das Modell kann es per
    /// `expand_context_ref` zurückholen, und der Snapshot macht die Session
    /// prozessübergreifend fortsetzbar.
    #[test]
    fn managed_context_externalizes_expands_and_resumes() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctx_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "big", "{}")],
            vec![Chunk::text("fertig")],
        ]));
        let mut tools = ToolRegistry::new();
        tools.add(
            "big",
            "Liefert ein riesiges Ergebnis.",
            json!({"type":"object","properties":{},"required":[]}),
            |_args: Value| Ok("x".repeat(15_000)),
        );

        // Budget bewusst winzig: das 15k-Zeichen-Ergebnis reißt die Emergency-Schwelle,
        // der Minor GC externalisiert es in den Blob Store. Tokenizer auf die
        // Zeichen-Heuristik gepinnt, damit die Schwellen-Rechnung unabhängig vom
        // Feature `tiktoken` gilt (o200k zählt "xxxx…" drastisch kleiner).
        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 2_000;
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        let ctx = ManagedContext::new(cfg, llm.clone()).unwrap();

        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        assert!(agent.tools.has("expand_context_ref"));
        assert_eq!(agent.run("los"), "fertig");

        // Zweiter Modell-Call sah ctxman-gerenderte Messages: System-Prompt, User,
        // und statt des Roh-Ergebnisses den Externalisierungs-Hinweis.
        let seen = llm.seen_messages.lock().unwrap();
        let second = &seen[1];
        assert!(second.iter().any(|m| m["role"] == "system"));
        let tool_msg = second
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("tool-Message fehlt");
        let hint = tool_msg["content"].as_str().unwrap();
        assert!(
            hint.contains("expand_context_ref"),
            "Externalisierungs-Hinweis fehlt: {hint}"
        );

        // Page Fault: segment_id aus dem Hinweis ziehen und den Inhalt zurückholen.
        let sid = hint
            .split("segment_id=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("segment_id im Hinweis");
        let expanded = agent
            .tools
            .call("expand_context_ref", json!({ "segment_id": sid }))
            .unwrap();
        assert_eq!(expanded.len(), 15_000, "voller Inhalt erwartet");

        // Resume: frische Instanz aus demselben Verzeichnis kennt die Historie.
        drop(agent);
        let mut cfg2 = ManagedContextConfig::new(dir.clone());
        cfg2.budget_tokens = 2_000;
        let ctx2 = ManagedContext::new(cfg2, Arc::new(FakeLlm::new(vec![]))).unwrap();
        let msgs = ctx2.messages().unwrap();
        let all = serde_json::to_string(&msgs).unwrap();
        assert!(all.contains("los") && all.contains("fertig"), "war: {all}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `plan_execute` + ManagedContext: der Phasen-Treiber ruft `run_on_bus`
    /// mehrfach auf EINEM Agenten — mit angehängtem ctxman verwaltet der genau
    /// diesen akkumulierenden Verlauf, ohne dass der Treiber davon weiß (so
    /// verspricht es die Moduldoku von `strategy.rs`). Der Test nagelt das
    /// Versprechen fest: spätere Phasen sehen die Ergebnisse der früheren in
    /// den ctxman-gerenderten Messages, und der Snapshot macht den ganzen
    /// Mehr-Phasen-Lauf prozessübergreifend fortsetzbar.
    #[test]
    fn managed_context_traegt_plan_execute_phasen_gemeinsam() {
        use agentkit::{run_with_strategy, PlanExecuteParams, RunStrategy};

        let dir = std::env::temp_dir().join(format!("agentkit_ctxpe_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        // Plan -> Schritt 1/1 -> Reflexion -> Abschluss (4 Turns).
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::text(r#"["Datei schreiben"]"#)],
            vec![Chunk::text("geschrieben")],
            vec![Chunk::text("ERLEDIGT")],
            vec![Chunk::text("fertig")],
        ]));
        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();

        let bus = EventBus::new();
        let final_ = run_with_strategy(
            &mut agent,
            "Schreib die Datei.",
            &bus,
            -1,
            None,
            &RunStrategy::PlanExecute(PlanExecuteParams::default()),
        );
        assert_eq!(final_, "fertig");
        assert_eq!(llm.calls(), 4);

        // Die Abschluss-Phase (letzter Call) sah die ctxman-gerenderten
        // Messages ALLER früheren Phasen — Plan und Schritt-Ergebnis stehen
        // im selben verwalteten Kontext.
        let seen = llm.seen_messages.lock().unwrap();
        let letzter = serde_json::to_string(seen.last().unwrap()).unwrap();
        assert!(
            letzter.contains("Datei schreiben") && letzter.contains("geschrieben"),
            "Phasen-Verlauf fehlt im ctxman-Kontext des Abschluss-Calls: {letzter}"
        );
        drop(seen);
        drop(agent);

        // Resume: eine frische Instanz aus demselben Verzeichnis kennt den
        // ganzen Mehr-Phasen-Verlauf (drive sichert nach JEDEM Phasen-Lauf).
        let ctx2 = ManagedContext::new(
            ManagedContextConfig::new(dir.clone()),
            Arc::new(FakeLlm::new(vec![])),
        )
        .unwrap();
        let all = serde_json::to_string(&ctx2.messages().unwrap()).unwrap();
        assert!(
            all.contains("geschrieben") && all.contains("fertig"),
            "Snapshot trägt die Phasen nicht: {all}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--ctx-policy`-Overlay: partielle Angaben werden über die Default-Policy
    /// gemergt (Objekte feldweise — `externalize` von `tool_result` bleibt), die
    /// Metadaten sind ehrlich (`compaction.model` = tatsächliches Modell), und
    /// Tippfehler bzw. inkonsistente Watermarks sind harte Fehler.
    #[test]
    fn ctx_policy_overlay_wird_gemergt_und_validiert() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxpol_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.compaction_model_label = Some("gpt-5.4-mini".to_string());
        cfg.policy_overlay = Some(json!({
            "watermarks": {"soft": 0.5},
            "kinds": {"tool_result": {"ttl_turns": 7}, "notiz": {"ttl_turns": 2}},
        }));
        let ctx = ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))).unwrap();
        ctx.save().unwrap();

        let snapshot: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("snapshot.json")).unwrap())
                .unwrap();
        let policy = &snapshot["session"]["policy"];
        assert_eq!(policy["watermarks"]["soft"], 0.5);
        assert_eq!(policy["watermarks"]["hard"], 0.8); // nicht überschrieben
        assert_eq!(policy["kinds"]["tool_result"]["ttl_turns"], 7);
        assert_eq!(policy["kinds"]["tool_result"]["externalize"], true); // Merge, kein Ersetzen
        assert_eq!(policy["kinds"]["notiz"]["ttl_turns"], 2); // offenes Vokabular
        assert_eq!(policy["compaction"]["model"], "gpt-5.4-mini"); // ehrliches Metadatum
        assert_ne!(policy["tokenizer"], "claude"); // die irreführende Spec-Vorlage ist weg

        // Tippfehler und inkonsistente Watermarks sind harte Fehler.
        let err = |overlay: Value| {
            let mut cfg = ManagedContextConfig::new(dir.join("neu"));
            cfg.policy_overlay = Some(overlay);
            match ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))) {
                Err(e) => e,
                Ok(_) => panic!("Fehler erwartet"),
            }
        };
        assert!(err(json!({"watermark": {}})).contains("unbekanntes Feld"));
        assert!(err(json!({"watermarks": {"soft": 0.9}})).contains("Watermarks"));
        #[cfg(not(feature = "tiktoken"))]
        assert!(err(json!({"tokenizer": "o200k"})).contains("tiktoken"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Kind-Mapping: große `read_skill`-/`task`-Ergebnisse werden in ein kleines
    /// gepaartes `tool_result` plus ein eigenständiges `skill_content`-/`task`-
    /// Segment zerlegt — Pairing bleibt intakt (kein Heal-Platzhalter), und der
    /// `/context`-Report weist die neuen Abschnitte aus.
    #[test]
    fn ctx_kind_mapping_fuer_skill_und_subagent_ergebnisse() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxkind_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![
            vec![
                Chunk::tool(0, "c1", "read_skill", "{\"name\":\"deploy\"}"),
                Chunk::tool(1, "c2", "task", "{\"prompt\":\"recherchiere\"}"),
            ],
            vec![Chunk::text("fertig")],
        ]));
        let mut tools = ToolRegistry::new();
        tools.add(
            "read_skill",
            "Lädt einen Skill.",
            json!({"type":"object","properties":{},"required":[]}),
            |_args: Value| Ok(format!("SKILL-ANLEITUNG {}", "x".repeat(600))),
        );
        tools.add(
            "task",
            "Sub-Agent.",
            json!({"type":"object","properties":{},"required":[]}),
            |_args: Value| Ok(format!("SUB-AGENT-ERGEBNIS {}", "y".repeat(600))),
        );

        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        assert_eq!(agent.run("los"), "fertig");

        // Zweiter Modell-Call: gepaarte tool-Zeiger + eigenständige Inhalts-Segmente,
        // KEIN Heal-Platzhalter ("abgebrochen") — das Pairing war nie offen.
        let seen = llm.seen_messages.lock().unwrap();
        let second = serde_json::to_string(&seen[1]).unwrap();
        assert!(second.contains("skill_content") && second.contains("SKILL-ANLEITUNG"));
        assert!(second.contains("[task —") && second.contains("SUB-AGENT-ERGEBNIS"));
        assert!(
            !second.contains("abgebrochen"),
            "Pairing war offen: {second}"
        );

        let report = agentkit::context_report(&agent);
        let get = |label: &str| report.segments.iter().find(|s| s.label == label);
        assert!(get("Skill-Inhalte").is_some(), "skill_content fehlt");
        assert!(get("Sub-Agent-Ergebnisse").is_some(), "task fehlt");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Resource text must remain a result of the original tool call, even
    /// above the threshold for splitting skills and sub-agent results.
    #[test]
    fn ctx_kind_mapping_for_mcp_resources() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(
                0,
                "c1",
                agentkit::mcp::RESOURCE_TOOL,
                "{\"uri\":\"file:///guide.md\"}",
            )],
            vec![Chunk::text("done")],
        ]));
        let mut tools = ToolRegistry::new();
        tools.add(
            agentkit::mcp::RESOURCE_TOOL,
            "Reads a resource.",
            json!({"type":"object","properties":{},"required":[]}),
            |_args: Value| Ok(format!("RESOURCE-TEXT {}", "r".repeat(600))),
        );
        let ctx = ManagedContext::ephemeral(100_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .system("test system")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        assert_eq!(agent.run("go"), "done");

        let seen = llm.seen_messages.lock().unwrap();
        let results: Vec<_> = seen[1]
            .iter()
            .filter(|m| m["tool_call_id"] == "c1")
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["role"], "tool");
        assert_eq!(
            results[0]["content"],
            format!("RESOURCE-TEXT {}", "r".repeat(600))
        );
        assert!(seen[1]
            .iter()
            .all(|m| m["role"] == "tool" || !m.to_string().contains("RESOURCE-TEXT")));
    }

    /// `/compact` verdichtet auch bei aktivem ctxman auf Kommando — und meldet
    /// bei einem zu kurzen Verlauf ehrlich „nichts getan". Letzteres ist die
    /// eigentliche Falle: `run_major_gc` liefert bei einem No-op-Plan ebenfalls
    /// `Ok`, ein `.is_ok()` als Erfolgssignal löge also.
    #[test]
    fn ctx_compact_now_meldet_nur_echte_verdichtung() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxman_now_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![]));
        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 1_000;
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        let ctx = ManagedContext::new(cfg, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .system("Testsystem")
            .managed_context(ctx)
            .build();

        // Frischer Kontext: nichts zu holen — darf KEINEN Erfolg melden.
        assert!(
            !agent.compact_now(None),
            "leerer Kontext meldete eine Verdichtung"
        );

        // Genug Material fürs Compaction-Fenster (≥ 2 Units), dann greift es.
        for i in 0..6 {
            agent.memory.add_user(&format!("Nachricht {i}"));
            if let Some(c) = &agent.context {
                c.add_user(&format!("Nachricht {i}: {}", "z".repeat(800)));
            }
        }
        assert!(agent.compact_now(None), "Verdichtung blieb aus");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ein Helfer-Kontext darf NICHTS auf die Platte schreiben: `drive()` ruft
    /// `save()` nach jedem Lauf, und ein Sub-Agent hat kein Zustandsverzeichnis.
    /// Ohne den No-op-Zweig landete pro Helfer-Turn eine `snapshot.json` im
    /// aktuellen Verzeichnis — und parallele Helfer überschrieben sie gegenseitig.
    #[test]
    fn ephemerer_kontext_schreibt_nichts_und_verdichtet_trotzdem() {
        use agentkit::ManagedContext;

        let vorher: Vec<_> = std::fs::read_dir(".")
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();

        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("verdichtet")]]));
        let ctx = ManagedContext::ephemeral(20_000, llm.clone()).expect("ephemeral");
        ctx.set_system("Testsystem").unwrap();
        for i in 0..6 {
            ctx.add_user(&format!("Nachricht {i}: {}", "z".repeat(800)));
        }
        // Der Speicher-Aufruf muss folgenlos durchgehen.
        ctx.save()
            .expect("save eines ephemeren Kontexts schlug fehl");

        let nachher: Vec<_> = std::fs::read_dir(".")
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        assert_eq!(
            vorher.len(),
            nachher.len(),
            "Helfer-Kontext hat Dateien angelegt"
        );

        // Und er tut trotzdem seine Arbeit: Rendern liefert die Static-Region.
        let msgs = ctx.messages().expect("messages");
        assert!(msgs.iter().any(|m| m["role"] == "system"), "{msgs:?}");
    }

    /// Separates Compaction-LLM: Major GC (Fact-Extraction + Summarization) läuft
    /// über das konfigurierte Zweit-LLM — nicht über das Agent-LLM.
    #[test]
    fn ctx_separates_compaction_llm_wird_genutzt() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxcomp_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let agent_llm = Arc::new(FakeLlm::new(vec![]));
        let compaction_llm = Arc::new(FakeLlm::new(vec![]));
        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 1_000; // winzig: Emergency-Schwelle wird sofort gerissen
                                   // Schwellen-Rechnung unabhängig vom Feature `tiktoken` halten.
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        cfg.compaction_llm = Some(compaction_llm.clone());
        cfg.compaction_model_label = Some("mini-compactor".to_string());
        let ctx = ManagedContext::new(cfg, agent_llm.clone()).unwrap();

        // user_msg ist per Policy nicht externalisierbar — der Minor GC kann nichts
        // retten, also muss der Major GC (Compaction) ran. Die Nachrichten sind so
        // dimensioniert, dass ≥ 2 Units ins Compaction-Fenster passen
        // (max_share 0,5 × Budget 1000 = 500 Tokens; ~200 Tokens je Nachricht).
        for i in 0..6 {
            ctx.add_user(&format!("Nachricht {i}: {}", "z".repeat(800)));
        }
        let _ = ctx.messages();

        assert!(
            compaction_llm.complete_calls() >= 1,
            "Compaction lief nicht über das Zweit-LLM"
        );
        assert_eq!(
            agent_llm.complete_calls(),
            0,
            "Agent-LLM wurde fälschlich für Compaction benutzt"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Der gemeinsame Anklink-Pfad von CLI und TUI: `attach_managed_context`
    /// registriert das Page-Fault-Tool im Agenten UND in der MCP-freien
    /// Basis-Registry, übernimmt den System-Prompt als Static-Region und
    /// schaltet den `/context`-Report auf die ctxman-Statistik um.
    #[test]
    fn attach_managed_context_verdrahtet_agent_und_basis_registry() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxattach_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![]));
        let mut agent = Agent::builder(llm.clone()).system("Testsystem").build();
        let mut mcp_base = ToolRegistry::new();

        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 5_000;
        agentkit::attach_managed_context(&mut agent, &mut mcp_base, cfg, llm).unwrap();

        assert!(agent.tools.has("expand_context_ref"));
        assert!(mcp_base.has("expand_context_ref"));
        let report = agentkit::context_report(&agent);
        assert!(report.managed);
        assert_eq!(report.budget, 5_000);
        assert!(report
            .segments
            .iter()
            .any(|s| s.label == "System-Prompt" && s.tokens > 0));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `/context`-Datenbasis mit ctxman: der Report kommt aus den Segmenten
    /// (inklusive Ausgelagert-Hinweis) und trägt das Policy-Budget.
    #[test]
    fn context_report_mit_ctxman_liefert_segment_statistik() {
        let dir = std::env::temp_dir().join(format!("agentkit_ctxrep_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "big", "{}")],
            vec![Chunk::text("fertig")],
        ]));
        let mut tools = ToolRegistry::new();
        tools.add(
            "big",
            "Liefert ein riesiges Ergebnis.",
            json!({"type":"object","properties":{},"required":[]}),
            |_args: Value| Ok("x".repeat(15_000)),
        );

        let mut cfg = ManagedContextConfig::new(dir.clone());
        cfg.budget_tokens = 2_000;
        // Schwellen-Rechnung unabhängig vom Feature `tiktoken` halten.
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        let ctx = ManagedContext::new(cfg, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .tools(tools)
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        agent.run("los");

        let report = agentkit::context_report(&agent);
        assert!(report.managed);
        assert_eq!(report.budget, 2_000); // Policy-Budget, nicht token_budget
        let get = |label: &str| report.segments.iter().find(|s| s.label == label);
        assert!(get("System-Prompt").is_some());
        assert!(get("Tool-Schemas").is_some());
        assert!(get("User-Nachrichten").is_some());
        // Das riesige Tool-Ergebnis wurde externalisiert — der Report weist es aus.
        let results = get("Tool-Ergebnisse").expect("Tool-Ergebnisse fehlen");
        assert!(
            results
                .note
                .as_deref()
                .unwrap_or("")
                .contains("ausgelagert"),
            "Ausgelagert-Hinweis fehlt: {:?}",
            results.note
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// L2 — die Audit-Spur. `ManagedContext::messages` leert den Event-Puffer nach
    /// JEDEM Zug (sonst wüchse er unbegrenzt). Ohne dauerhafte Senke wären die
    /// Ereignisse damit weg, und die Zusage der ctxman-Spec (§6/G6, „Warum wusste
    /// der Agent X in Zug 30 nicht mehr?") wäre im Port nicht einlösbar.
    ///
    /// Der Test hält fest, dass der Strom die Puffer-Leerung überlebt und neben
    /// dem Snapshot landet.
    #[test]
    fn ctx_events_landen_dauerhaft_im_jsonl_log() {
        let dir = std::env::temp_dir().join(format!("agentkit_events_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let llm = Arc::new(FakeLlm::new(vec![]));
        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm).unwrap();

        ctx.set_system("du bist ein Agent").unwrap();
        ctx.add_user("hallo");
        // messages() rendert UND leert den Puffer — genau der Verlustfall.
        let _ = ctx.messages().unwrap();

        let log = dir.join("events.jsonl");
        let inhalt = std::fs::read_to_string(&log)
            .unwrap_or_else(|e| panic!("kein Event-Log unter {}: {e}", log.display()));
        let typen: Vec<String> = inhalt
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).expect("jede Zeile ist gültiges JSON")
                    ["event_type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();

        // Der Epoch-Bump des System-Prompts, der Append und der Render müssen drinstehen.
        for erwartet in ["static_epoch_bumped", "segment_appended", "render_served"] {
            assert!(
                typen.iter().any(|t| t == erwartet),
                "{erwartet} fehlt im Event-Log: {typen:?}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Issue #53: kann die GC nichts mehr freigeben — hier, weil schon der
    /// System-Prompt das kleine Budget eines Helfers sprengt —, endete der Lauf
    /// mit „(keine Antwort)". Das Budget ist eine selbst gesetzte Grenze, kein
    /// Modellfenster: der Schritt fragt mit dem ungekürzten Verlauf weiter.
    #[test]
    fn ueber_dem_budget_arbeitet_der_agent_mit_dem_ungekuerzten_verlauf_weiter() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("fertig")]]));
        let ctx = ManagedContext::ephemeral(8_000, llm.clone()).unwrap();
        let riesig = "Regel. ".repeat(12_000);
        let mut agent = Agent::builder(llm.clone())
            .system(&riesig)
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        // Vorbedingung: der Render selbst scheitert am Budget.
        agent.context.as_ref().unwrap().add_user("Frage");
        assert!(matches!(
            agent.context.as_ref().unwrap().render(),
            Err(agentkit::RenderError::OverBudget(_))
        ));

        let bus = EventBus::new();
        let q = bus.subscribe();
        let antwort = agent.run_on_bus("Wie geht es weiter?", &bus, -1, None, "");
        assert_eq!(antwort, "fertig");

        let mut gemeldet = false;
        while let Ok(ev) = q.try_recv() {
            assert!(
                !matches!(ev.data, EventData::Error { .. }),
                "kein Fehler-Ereignis: {:?}",
                ev.data
            );
            if let EventData::Structured { kind, payload } = &ev.data {
                gemeldet |= kind == agentkit::CTX_EVENTS
                    && payload["events"][0]["event_type"] == "render_over_budget";
            }
        }
        assert!(gemeldet, "der Ausweichschritt steht im Ereignisstrom");
    }

    /// Issue #22: `/reset` leerte nur den Spiegel; das Modell sah weiter den
    /// ganzen Verlauf, und der Snapshot behielt ihn.
    #[test]
    fn reset_leert_auch_den_verwalteten_kontext_und_seinen_snapshot() {
        let dir = std::env::temp_dir().join(format!("agentkit_reset_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::text("Der Code lautet 4711.")],
            vec![Chunk::text("Davon weiß ich nichts.")],
        ]));
        let ctx = ManagedContext::new(ManagedContextConfig::new(dir.clone()), llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        agent.run("Merk dir den Code 4711.");

        agent.reset_conversation().unwrap();
        let rendered = agent.context.as_ref().unwrap().messages().unwrap();
        assert_eq!(
            rendered.len(),
            1,
            "nur noch der System-Prompt: {rendered:?}"
        );
        assert!(rendered[0]["content"]
            .as_str()
            .unwrap()
            .ends_with("Testsystem"));
        assert_eq!(agent.memory.messages.len(), 1);

        agent.run("Wie lautet der Code?");
        let gesehen = serde_json::to_string(&llm.seen_messages.lock().unwrap()[1]).unwrap();
        assert!(!gesehen.contains("4711"), "{gesehen}");

        // Auch ein Neustart aus dem Snapshot beginnt nach dem Reset.
        drop(agent);
        let wieder = ManagedContext::new(
            ManagedContextConfig::new(dir.clone()),
            Arc::new(FakeLlm::new(vec![])),
        )
        .unwrap();
        let aus_snapshot = serde_json::to_string(&wieder.messages().unwrap()).unwrap();
        assert!(!aus_snapshot.contains("4711"), "{aus_snapshot}");
        assert!(aus_snapshot.contains("Wie lautet der Code?"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `/rewind` und `/fork` wirken auch mit verwaltetem Kontext: der Schnitt
    /// kommt beim Modell an, nicht nur im Spiegel.
    #[test]
    fn rewind_kuerzt_auch_was_das_modell_sieht() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::text("eins")],
            vec![Chunk::text("zwei")],
            vec![Chunk::text("drei")],
        ]));
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .system("Testsystem")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        agent.run("erste Frage");
        agent.run("zweite Frage mit Irrweg");

        assert_eq!(agent.rewind_to_turn(2), agentkit::RewindOutcome::Done(2));
        let rendered =
            serde_json::to_string(&agent.context.as_ref().unwrap().messages().unwrap()).unwrap();
        assert!(
            rendered.contains("erste Frage") && rendered.contains("eins"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Irrweg") && !rendered.contains("zwei"),
            "{rendered}"
        );

        agent.run("zweite Frage, diesmal richtig");
        let gesehen = serde_json::to_string(&llm.seen_messages.lock().unwrap()[2]).unwrap();
        assert!(gesehen.contains("erste Frage") && gesehen.contains("diesmal richtig"));
        assert!(!gesehen.contains("Irrweg"), "{gesehen}");
        assert_eq!(agent.rewind_to_turn(9), agentkit::RewindOutcome::NoSuchTurn);
    }

    fn add_registry() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.add(
            "add",
            "Addiert zwei Zahlen.",
            json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}}}),
            |args: Value| {
                Ok((args["a"].as_i64().unwrap_or(0) + args["b"].as_i64().unwrap_or(0)).to_string())
            },
        );
        reg
    }

    /// Dieselbe Folge wie `ereignisfolge_eines_laufs_mit_tool_zug`, mit
    /// verwaltetem Kontext: je Schritt kommen die ctxman-Ereignisse VOR dem
    /// Kontext-Datensatz dazu.
    #[test]
    fn ereignisfolge_mit_verwaltetem_kontext() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "add", r#"{"a":2,"b":3}"#)],
            vec![Chunk::text("Das Ergebnis "), Chunk::text("ist 5.")],
        ]));
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .tools(add_registry())
            .strategy(Strategy::Plain)
            .managed_context(ctx)
            .build();
        let bus = EventBus::new();
        let rx = bus.subscribe();
        let antwort = agent.run_on_bus("Was ist 2+3?", &bus, 7, None, "lead");

        assert_eq!(antwort, "Das Ergebnis ist 5.");
        assert_eq!(
            kurzfolge(&rx, 7, "lead"),
            [
                "step 1",
                "ctx_events step=1 segment_appended,render_served",
                "context_snapshot step=1 von=0 gesamt=1",
                r#"tool_call [c1] add {"a":2,"b":3}"#,
                "tool_result [c1] add 5",
                "step 2",
                "ctx_events step=2 segment_appended,segment_appended,render_served",
                "context_snapshot step=2 von=1 gesamt=3",
                "text_delta Das Ergebnis ",
                "text_delta ist 5.",
                "final Das Ergebnis ist 5.",
                "context_snapshot step=ende von=3 gesamt=4",
                "done",
            ]
        );
    }

    /// Rolle je Nachricht plus die `tool_call_id`s, die sie trägt: `>id` für
    /// einen Aufruf einer Assistant-Nachricht, `<id` für die Antwort darauf.
    fn gerippe(messages: &[Value]) -> Vec<String> {
        messages
            .iter()
            .map(|m| {
                let mut s = m["role"].as_str().unwrap_or("?").to_string();
                if let Some(id) = m["tool_call_id"].as_str() {
                    s.push_str(&format!(" <{id}"));
                }
                for tc in m["tool_calls"].as_array().into_iter().flatten() {
                    s.push_str(&format!(" >{}", tc["id"].as_str().unwrap_or("")));
                }
                s
            })
            .collect()
    }

    /// Was das Modell über ctxman sieht und was der Spiegel `memory` hält, hat
    /// dieselbe Gestalt. Gibt das gemeinsame Gerippe zurück.
    fn assert_gleichlauf(agent: &Agent) -> Vec<String> {
        let verwaltet = agent
            .context
            .as_ref()
            .expect("Agent ohne verwalteten Kontext")
            .messages()
            .expect("Render muss gelingen");
        let spiegel = gerippe(&agent.memory.messages);
        assert_eq!(
            gerippe(&verwaltet),
            spiegel,
            "ctxman und memory laufen auseinander:\nctxman: {verwaltet:#?}\nmemory: {:#?}",
            agent.memory.messages
        );
        spiegel
    }

    #[test]
    fn gleichlauf_nach_tool_zug() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "add", r#"{"a":2,"b":3}"#)],
            vec![Chunk::text("5")],
        ]));
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .tools(add_registry())
            .system("Testsystem")
            .strategy(Strategy::Plain)
            .managed_context(ctx)
            .build();
        assert_eq!(agent.run("rechne"), "5");
        assert_eq!(
            assert_gleichlauf(&agent),
            ["system", "user", "assistant >c1", "tool <c1", "assistant"]
        );
    }

    /// Der Prüfpflicht-Einwurf landet als User-Nachricht in BEIDEN Verläufen.
    #[test]
    fn gleichlauf_nach_pruefpflicht_einwurf() {
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "write_file", r#"{"path":"a.txt"}"#)],
            vec![Chunk::text("Fertig.")],
            vec![Chunk::tool(0, "c2", "run_shell", r#"{"command":"pytest"}"#)],
            vec![Chunk::text("Fertig nach Check.")],
        ]));
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .tools(verify_registry())
            .system("Testsystem")
            .strategy(Strategy::Plain)
            .verify_before_final(true)
            .managed_context(ctx)
            .build();
        assert_eq!(agent.run("ändere a.txt"), "Fertig nach Check.");
        assert_eq!(
            assert_gleichlauf(&agent),
            [
                "system",
                "user",
                "assistant >c1",
                "tool <c1",
                "assistant",
                "user",
                "assistant >c2",
                "tool <c2",
                "assistant"
            ]
        );
        let verwaltet = agent.context.as_ref().unwrap().messages().unwrap();
        assert_eq!(verwaltet[5]["content"], agentkit::agent::VERIFY_NUDGE);
        assert_eq!(verify_einwuerfe(&agent), 1);
    }

    /// Nach einem Abbruch mitten im Stream trägt auch der verwaltete Kontext
    /// das Platzhalter-Ergebnis — vom Loop selbst, nicht erst von der Heilung
    /// beim Rendern.
    #[test]
    fn gleichlauf_nach_abbruch_mit_offenen_aufrufen() {
        let cancel = new_cancel();
        let llm = Arc::new(AbbruchImStreamLlm {
            cancel: cancel.clone(),
            inner: FakeLlm::new(vec![vec![]]),
        });
        let ctx = ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm)
            .tools(add_registry())
            .system("Testsystem")
            .strategy(Strategy::Plain)
            .managed_context(ctx)
            .build();
        assert_eq!(
            agent.run_cb("erste", Some(&cancel), |_| {}),
            "(abgebrochen)"
        );
        // Vor dem ersten Render, der heilen würde.
        let segmente = agent.context.as_ref().unwrap().segment_details();
        assert!(
            segmente["segments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["kind"] == "tool_result" && s["tool_call_id"] == "c1"),
            "{segmente:#}"
        );
        assert_eq!(
            assert_gleichlauf(&agent),
            ["system", "user", "assistant >c1", "tool <c1"]
        );
        let verwaltet = agent.context.as_ref().unwrap().messages().unwrap();
        assert_eq!(
            verwaltet[3]["content"],
            "(abgebrochen — kein Ergebnis geliefert)"
        );
    }

    /// Abbruch beim Warten auf einen Hintergrund-Sub-Agenten: genauer
    /// Ereignistext, Rückgabe und Folge. Ergänzt `warten_auf_hintergrund_ist_abbrechbar`
    /// um einen Auslöser ohne Zeitannahme: Der Stop-Knopf fällt erst, wenn die
    /// Antwort „Ich warte." im verwalteten Kontext steht. Der Loop trägt sie dort
    /// erst NACH seiner Abbruchprüfung hinter dem Stream ein und hängt danach im
    /// Warten — der Sub-Agent antwortet nie von selbst.
    #[test]
    fn abbruch_beim_warten_auf_hintergrund_text_und_folge() {
        let (_nie, gate) = std::sync::mpsc::channel();
        let sub = gated_sub_llm("zu spät", gate);
        let orch_llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::text("Ich warte.")],
        ]));
        let dir =
            std::env::temp_dir().join(format!("agentkit_bg_ctx_warten_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = agentkit::RunHandle::new();
        let mut reg = ToolRegistry::new();
        agentkit::add_task_tool(
            &mut reg,
            agentkit::TaskToolConfig {
                run: run.clone(),
                llm: sub,
                coding: CodingTools::new(dir.to_str().unwrap(), false),
                roles: agentkit::builtin_roles(),
                mcp: Arc::new(agentkit::McpHub::empty()),
                dry_run: false,
                helper_ctx_budget: None,
            },
        );
        let ctx = ManagedContext::ephemeral(50_000, orch_llm.clone()).unwrap();
        let beobachter = ctx.clone();
        let mut agent = Agent::builder(orch_llm)
            .tools(reg)
            .strategy(Strategy::Plain)
            .max_steps(10)
            .run_handle(run)
            .managed_context(ctx)
            .build();

        let cancel = new_cancel();
        let stopp = cancel.clone();
        let wache = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let angekommen = || {
                beobachter.segment_details()["segments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["kind"] == "assistant_msg" && s["preview"] == "Ich warte.")
            };
            while !angekommen() {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(20),
                    "die Antwort kam nie im verwalteten Kontext an"
                );
                std::thread::yield_now();
            }
            stopp.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let bus = EventBus::new();
        let rx = bus.subscribe();
        let antwort = agent.run_on_bus("los", &bus, -1, Some(&cancel), "");
        wache.join().unwrap();

        assert_eq!(antwort, "(abgebrochen)");
        // Nur die Ereignisse des Orchestrators: wie weit der (blockierte)
        // Sub-Agent kam, ist Thread-Timing.
        let folge: Vec<String> = rx
            .try_iter()
            .filter(|e| e.source.is_empty())
            .map(|e| kurzform(&e))
            // Vom Ergebnis des `task`-Tools nur der erste Satz: der Rest ist
            // Text des Tools, nicht des Loops.
            .map(|s| match s.find(". ") {
                Some(i) if s.starts_with("tool_result") => s[..=i].to_string(),
                _ => s,
            })
            .collect();
        assert_eq!(
            folge,
            [
                "step 1",
                "ctx_events step=1 segment_appended,render_served",
                "context_snapshot step=1 von=0 gesamt=1",
                r#"tool_call [t1] task {"prompt":"erkunde","run_in_background":true,"subagent_type":"explorer"}"#,
                "tool_result [t1] task Sub-Agent bg-1 (explorer) läuft im Hintergrund.",
                "step 2",
                "ctx_events step=2 segment_appended,segment_appended,render_served",
                "context_snapshot step=2 von=1 gesamt=3",
                "text_delta Ich warte.",
                "cancelled beim Warten auf Hintergrund-Sub-Agenten",
                "context_snapshot step=ende von=3 gesamt=4",
                "done",
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Ein panickendes Tool darf einen Bus-Konsumenten nicht ewig blockieren.
///
/// Genau so warten CLI und TUI auf den Lauf: Worker-Thread + `EventBus`. Bleibt
/// der Bus im Aufrufer liegen, überlebt sein Subscriber-Sender den toten Worker
/// und `recv()` kehrt nie zurück — der Prozess hängt. Der Bus muss deshalb per
/// Move in den Worker; dann endet die Schleife mit `Disconnected`.
///
/// (Die "thread panicked"-Zeile in der Testausgabe ist erwartet.)
#[test]
fn panicking_tool_does_not_hang_bus_consumer() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::tool(
        0,
        "p1",
        "panic_tool",
        "{}",
    )]]));
    let mut reg = ToolRegistry::new();
    reg.add(
        "panic_tool",
        "Panickt absichtlich.",
        json!({"type": "object", "properties": {}}),
        |_args: Value| -> Result<String, String> { panic!("kaputt") },
    );
    let mut agent = Agent::builder(llm)
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();

    let bus = EventBus::new();
    let q = bus.subscribe();
    let worker = std::thread::spawn(move || {
        agent.run_on_bus("los", &bus, -1, None, "");
    });

    let mut saw_done = false;
    while let Ok(ev) = q.recv() {
        if ev.etype == DONE && ev.source.is_empty() {
            saw_done = true;
            break;
        }
    }
    assert!(!saw_done, "der Lauf hätte gar nicht fertig werden dürfen");
    assert!(worker.join().is_err(), "der Worker hätte panicken müssen");
}

/// Sub-Agenten bekommen dieselbe Luft wie der Haupt-Agent, nicht die
/// Builder-Defaults (8000 Token / 12 Schritte): mit denen kompaktierte ein
/// Explorer schon nach zwei großen Tool-Ergebnissen naiv, und ein `general` war
/// nach 12 Schritten am Ende.
#[test]
fn subagents_get_the_coding_budget_not_the_builder_default() {
    let dir = std::env::temp_dir().join(format!("agentkit_budget_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // 20 Turns mit je einem großen Tool-Ergebnis (list_files), dann die finale
    // Antwort. Mit den Builder-Defaults endet das bei "(max_steps erreicht)" und
    // hätte unterwegs die naive Compaction ausgelöst.
    let mut turns: Vec<Vec<Chunk>> = (0..20)
        .map(|i| vec![Chunk::tool(0, &format!("t{i}"), "list_files", "{}")])
        .collect();
    turns.push(vec![Chunk::text("fertig")]);
    let llm = Arc::new(FakeLlm::new(turns));

    let mut reg = ToolRegistry::new();
    agentkit::add_task_tool(
        &mut reg,
        agentkit::TaskToolConfig {
            run: agentkit::RunHandle::new(),
            llm: llm.clone(),
            coding: CodingTools::new(dir.to_str().unwrap(), false),
            roles: agentkit::builtin_roles(),
            mcp: std::sync::Arc::new(agentkit::McpHub::empty()),
            dry_run: false,
            helper_ctx_budget: None,
        },
    );
    let out = reg
        .call(
            "task",
            json!({"prompt":"erkunde","subagent_type":"explorer"}),
        )
        .unwrap();

    assert_eq!(out, "fertig", "Sub-Agent lief in max_steps");
    // Naive Compaction ruft `complete()` — bei ausreichendem Budget passiert das nicht.
    assert_eq!(llm.complete_calls(), 0, "Sub-Agent hat kompaktiert");
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein mitten im Stream abgerissener Modell-Strom ist kein Ergebnis. Vorher
/// verschluckte der SSE-Parser den Lesefehler, der Loop sah nur die bis dahin
/// gesammelten Tokens, hielt sie für die finale Antwort — und die CLI meldete
/// Exit 0 auf eine halbe Antwort.
#[test]
fn truncated_stream_is_an_error_not_a_final_answer() {
    struct TornLlm;
    impl agentkit::llm::Llm for TornLlm {
        fn complete(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::llm::Message, String> {
            unreachable!()
        }
        fn stream(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            Ok(Box::new(
                vec![
                    Ok(Chunk::text("Die halbe Ant")),
                    Err("Stream-Lesefehler: connection reset".to_string()),
                ]
                .into_iter(),
            ))
        }
    }

    let mut agent = Agent::builder(Arc::new(TornLlm))
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .build();
    let mut errors = Vec::new();
    let out = agent.run_cb("los", None, |ev| {
        if let EventData::Error { name: None, error } = &ev.data {
            errors.push(error.clone());
        }
    });

    assert_eq!(out, "(keine Antwort)", "Teilantwort galt als Ergebnis");
    assert!(
        errors.iter().any(|e| e.contains("connection reset")),
        "kein ERROR-Event: {errors:?}"
    );
    // Und die CLI macht daraus einen API-Fehler statt Erfolg.
    assert_eq!(
        agentkit::cli::classify_outcome(&out, false),
        Some(agentkit::cli::ExitCode::ApiError)
    );
}

/// `grep` liest nicht mehr jede Datei komplett ein: Binärdateien und alles
/// jenseits der Größengrenze werden übersprungen — sonst zieht ein Workspace mit
/// Build-Artefakten hunderte MB durch den Speicher und spült Zeichensalat in die
/// Historie.
#[test]
fn grep_skips_binary_and_oversized_files() {
    let dir = std::env::temp_dir().join(format!("agentkit_grep_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("klein.txt"), "TREFFER hier\n").unwrap();
    // NUL im Kopf -> binär.
    std::fs::write(dir.join("binaer.bin"), b"\x00\x01TREFFER\n").unwrap();
    // Über 2 MiB -> zu groß.
    let mut riesig = vec![b'x'; 3 * 1024 * 1024];
    riesig.extend_from_slice(b"\nTREFFER\n");
    std::fs::write(dir.join("riesig.log"), riesig).unwrap();

    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    let out = tools.grep("TREFFER", ".", "**/*", 100).unwrap();
    assert!(out.contains("klein.txt"), "{out}");
    assert!(!out.contains("binaer.bin"), "{out}");
    assert!(!out.contains("riesig.log"), "{out}");

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Glob-Matcher darf bei mehreren `**` nicht kombinatorisch werden. Die
/// rekursive Variante probierte je Stern jede Restlänge durch — ein vom Modell
/// erfundenes `**/**/**/…` reichte, um glob_files festzufahren.
#[test]
fn glob_matcher_stays_fast_with_many_stars() {
    let dir = std::env::temp_dir().join(format!("agentkit_globperf_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    // Ein tiefer Baum mit einer Datei je Ebene.
    let mut pfad = String::new();
    for i in 0..12 {
        pfad.push_str(&format!("d{i}/"));
        ct.write_file(&format!("{pfad}f{i}.rs"), "x\n").unwrap();
    }

    let start = std::time::Instant::now();
    let out = ct.glob_files("**/**/**/**/**/**/*.rs", ".", 200).unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "Matcher zu langsam: {:?}",
        start.elapsed()
    );
    assert!(out.contains("f0.rs") && out.contains("f11.rs"), "{out}");

    std::fs::remove_dir_all(&dir).ok();
}

/// Die Match-Semantik selbst: `**` über null oder mehr Segmente, `*`/`?` innerhalb
/// eines Segments. Regressionsschutz für den Umbau auf das iterative Verfahren.
#[test]
fn glob_matcher_semantics() {
    let dir = std::env::temp_dir().join(format!("agentkit_globsem_{}", std::process::id()));
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    ct.write_file("oben.txt", "y\n").unwrap();
    ct.write_file("a/b/tief.rs", "z\n").unwrap();

    let treffer = |muster: &str| ct.glob_files(muster, ".", 200).unwrap();
    // `**` matcht auch NULL Segmente …
    assert!(treffer("**/*.txt").contains("oben.txt"));
    assert!(treffer("**").contains("oben.txt"));
    // … und beliebig viele.
    assert!(treffer("**/*.rs").contains("a/b/tief.rs"));
    // `*` bleibt innerhalb eines Segments.
    assert!(!treffer("*.rs").contains("tief.rs"));
    assert!(treffer("*.txt").contains("oben.txt"));
    assert!(treffer("o*e*.txt").contains("oben.txt"));
    // `?` ist genau ein Zeichen.
    assert!(treffer("obe?.txt").contains("oben.txt"));
    assert_eq!(treffer("obe?.txt2"), "(keine Treffer)");
    assert_eq!(treffer("obe??.txt"), "(keine Treffer)");

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Stop-Knopf beendet einen LAUFENDEN Shell-Befehl sofort (kill des
/// Kindprozesses), statt ihn bis zum Timeout weiterlaufen zu lassen — und der
/// Lauf endet mit dem Abbruch-Sentinel, nicht mit dem Tool-Ergebnis.
#[test]
#[cfg(unix)]
fn cancel_beendet_laufenden_shell_befehl_sofort() {
    let dir = std::env::temp_dir().join(format!("agentkit_cancel_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let run = agentkit::RunHandle::new();
    let tools = agentkit::CodingTools::with_approve(
        dir.to_str().unwrap(),
        false,
        Arc::new(|_: &str| true),
        120, // großzügiger Timeout — der Abbruch muss VOR ihm greifen
    )
    .with_run_handle(run.clone());
    let mut reg = ToolRegistry::new();
    tools.register(&mut reg, None);

    let turns = vec![
        vec![Chunk::tool(
            0,
            "c1",
            "run_shell",
            &json!({"command": "sleep 30"}).to_string(),
        )],
        vec![Chunk::text("sollte nie erreicht werden")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .run_handle(run)
        .build();

    let cancel = new_cancel();
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        c.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let start = std::time::Instant::now();
    let bus = EventBus::new();
    let final_ = agent.run_on_bus("lauf", &bus, 0, Some(&cancel), "");
    assert_eq!(final_, "(abgebrochen)");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "Abbruch hat {}s gebraucht — der Kindprozess wurde nicht beendet",
        start.elapsed().as_secs()
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein Befehl, der in den Timeout läuft, wird abgeschossen — vorher lief er im
/// Hintergrund weiter und der Agent sammelte über eine Sitzung hängende Prozesse.
#[test]
#[cfg(unix)]
fn run_shell_kills_the_child_on_timeout() {
    let dir = std::env::temp_dir().join(format!("agentkit_kill_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("spaet.txt");
    let tools = agentkit::CodingTools::with_approve(
        dir.to_str().unwrap(),
        false,
        std::sync::Arc::new(|_: &str| true),
        1, // 1 s Timeout
    );

    // Schreibt den Marker erst nach 5 s — läuft der Prozess weiter, ist er da.
    let out = tools
        .run_shell("sleep 4; echo spaet > spaet.txt")
        .expect("run_shell");
    assert!(out.contains("Timeout"), "{out}");

    std::thread::sleep(std::time::Duration::from_secs(5));
    assert!(
        !marker.exists(),
        "der Kindprozess lief nach dem Timeout weiter"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// `Plan::update` darf den on_update-Callback nicht unter dem eigenen Lock
/// aufrufen: der Callback ist fremder Code (im Frontend eine Bus-Publikation), und
/// greift er auf den Plan zurück, hinge er an einem Lock seines eigenen Aufrufers.
#[test]
fn plan_update_callback_runs_without_holding_the_lock() {
    use std::sync::{Mutex, OnceLock};
    let gesehen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    // Henne-Ei: der Callback wird vor dem Plan gebaut, braucht ihn aber. Über die
    // OnceLock erreicht er GENAU den Plan, dessen update() ihn gerade aufruft —
    // ein render() daraus lief vorher in den Deadlock.
    let selbst: Arc<OnceLock<Plan>> = Arc::new(OnceLock::new());

    let handle = selbst.clone();
    let ziel = gesehen.clone();
    let plan = Plan::with_on_update(move |_steps| {
        if let Some(p) = handle.get() {
            ziel.lock().unwrap().push(p.render());
        }
    });
    selbst.set(plan.clone()).ok();

    plan.update(vec![Step {
        step: "erster Schritt".to_string(),
        status: "pending".to_string(),
    }]);
    assert_eq!(plan.len(), 1);
    assert_eq!(
        gesehen.lock().unwrap().as_slice(),
        ["[ ] 1. erster Schritt".to_string()]
    );
}

/// Der Delegations-Block darf NUR im Prompt stehen, wenn es das `task`-Tool auch
/// gibt: mit `--no-subagents` wäre er eine Anleitung für ein fehlendes Werkzeug.
/// Umgekehrt muss er die Orientierungsregel aus `CODING_SYSTEM` ausdrücklich
/// überschreiben — sonst lesen sich die beiden Absätze widersprüchlich und der
/// Agent liest weiter selbst halbe Repos in seinen Kontext.
#[test]
fn delegations_hinweis_haengt_am_task_tool() {
    use agentkit::{build_coding_agent, ApproveFn, CodingAgentConfig, McpHub};
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("agentkit_deleg_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let bauen = |subagents: bool| {
        let cfg = CodingAgentConfig {
            workspace: dir.to_str().unwrap(),
            strategy: Strategy::Plain,
            max_steps: 5,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &[],
            allow_read: &[],
            memory: None,
            subagents,
            system: None,
            tool_system: None,
            verify: false,
            shell_timeout: 120,
            dry_run: false,
            extra_tools: None,
            helper_ctx_budget: None,
            project_instructions: false,
        };
        let approve: ApproveFn = Arc::new(|_| true);
        let llm = Arc::new(FakeLlm::new(vec![]));
        let (agent, ..) = build_coding_agent(llm, &cfg, approve, Arc::new(McpHub::empty()));
        let system = agent.memory.messages[0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        (agent.tools.has("task"), system)
    };

    let (hat_task, mit) = bauen(true);
    assert!(hat_task, "task-Tool fehlt trotz subagents = true");
    assert!(mit.contains("explorer"), "{mit}");
    // Die Begründung (Kontext bleibt klein) und der Vorrang vor CODING_SYSTEM.
    assert!(mit.contains("NICHT in deinem"), "Begründung fehlt");
    // Und die Orientierungsregel selbst ist die delegierende Variante — sonst
    // stünde ganz vorn im Prompt weiter "lies erst mal selbst".
    assert!(mit.contains("NICHT selbst viele Dateien"), "{mit}");
    assert!(
        !mit.contains("Verschaffe dir zuerst mit list_files"),
        "{mit}"
    );

    let (hat_task, ohne) = bauen(false);
    assert!(!hat_task, "task-Tool trotz subagents = false");
    assert!(
        !ohne.contains("subagent_type"),
        "wirbt für fehlendes Tool:
{ohne}"
    );
    // Ohne Sub-Agenten bleibt die ursprüngliche Orientierungsregel stehen.
    assert!(
        ohne.contains("Verschaffe dir zuerst mit list_files"),
        "{ohne}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Der Einwurf ist die Rückfalllinie zum System-Prompt: er greift, sobald der
/// Orchestrator zu viele Dateien SELBST liest — unabhängig davon, wie gut ein
/// Modell mehrschichtige Instruktionen befolgt. Und er greift nur, wenn es das
/// `task`-Tool auch gibt (Sub-Agenten und Schwarm-Mitglieder haben es nie).
#[test]
fn delegations_einwurf_bei_zu_vielen_eigenen_read_file() {
    use agentkit::DELEGATE_NUDGE;

    fn registry(mit_task: bool) -> ToolRegistry {
        let leer = json!({"type": "object", "properties": {}});
        let mut reg = ToolRegistry::new();
        reg.add("read_file", "liest eine Datei", leer.clone(), |_| {
            Ok("Dateiinhalt".to_string())
        });
        if mit_task {
            reg.add("task", "delegiert", leer, |_| Ok("Bericht".to_string()));
        }
        reg
    }

    // Ein Zug mit vier read_file-Aufrufen, danach die finale Antwort.
    fn turns(n: usize) -> Vec<Vec<Chunk>> {
        vec![
            (0..n)
                .map(|i| Chunk::tool(i, &format!("r{i}"), "read_file", "{}"))
                .collect(),
            vec![Chunk::text("fertig")],
        ]
    }

    let eingeworfen = |mit_task: bool, gelesen: usize| {
        let llm = Arc::new(FakeLlm::new(turns(gelesen)));
        let mut agent = Agent::builder(llm)
            .tools(registry(mit_task))
            .strategy(Strategy::Plain)
            .retry_backoff_ms(0)
            .build();
        agent.run("Erklär mir dieses Crate.");
        agent
            .memory
            .messages
            .iter()
            .filter(|m| m["role"] == "user")
            .any(|m| m["content"].as_str() == Some(DELEGATE_NUDGE))
    };

    assert!(eingeworfen(true, 4), "Einwurf fehlt trotz vier read_file");
    assert!(!eingeworfen(true, 2), "Einwurf schon bei zwei Dateien");
    assert!(!eingeworfen(false, 4), "Einwurf ohne task-Tool");
}

// ------------------------------------------------------------------ Trace

/// Der Trace ist ein NDJSON-Sink auf dem vorhandenen Ereignisstrom: was
/// hineingeht, muss zeilenweise und wieder parsbar herauskommen — inklusive
/// `seq`, `at_ms`, `source` und `etype`.
#[test]
fn trace_schreibt_wieder_parsbare_ndjson_zeilen() {
    use agentkit::TraceWriter;

    let dir = std::env::temp_dir().join(format!("agentkit_trace_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = TraceWriter::create(&dir).unwrap();

    writer.write_event(&AgentEvent::new(
        TOOL_CALL,
        EventData::ToolCall {
            name: "read_file".to_string(),
            args: json!({"path": "a.txt"}),
        },
    ));
    writer.write_event(&AgentEvent::with_meta(
        TOOL_RESULT,
        EventData::ToolResult {
            name: "read_file".to_string(),
            result: "Inhalt".to_string(),
        },
        7,
        "delegate:Wien".to_string(),
    ));
    writer.write_event(&AgentEvent::new(DONE, EventData::Done));

    let text = std::fs::read_to_string(writer.path()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("jede Zeile ist gültiges JSON"))
        .collect();
    assert_eq!(lines.len(), 3);
    // Fortlaufende Sequenz, ab 1.
    assert_eq!(lines[0]["seq"], 1);
    assert_eq!(lines[2]["seq"], 3);
    assert!(lines[0]["at_ms"].as_u64().unwrap() > 0);
    assert_eq!(lines[0]["schema_version"], "1");
    assert_eq!(lines[0]["etype"], TOOL_CALL);
    assert_eq!(lines[0]["data"]["tool_call"]["name"], "read_file");
    assert_eq!(lines[0]["data"]["tool_call"]["args"]["path"], "a.txt");
    // `source`/`task_id` tragen die Zuordnung zum (Sub-)Agenten.
    assert_eq!(lines[1]["source"], "delegate:Wien");
    assert_eq!(lines[1]["task_id"], 7);
    assert_eq!(lines[2]["etype"], DONE);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Der Trace hängt am BUS, nicht an einem einzelnen Consumer — sonst hinge er
/// daran, dass gerade ein bestimmtes Frontend zuhört. Und `text_delta` (ein
/// Ereignis PRO TOKEN) bleibt draußen: derselbe Text steht als `final` drin.
#[test]
fn bus_mit_trace_schreibt_mit_und_laesst_token_deltas_aus() {
    use agentkit::TraceWriter;

    let dir = std::env::temp_dir().join(format!("agentkit_trace_bus_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = Arc::new(TraceWriter::create(&dir).unwrap());
    let bus = EventBus::with_trace(writer.clone());

    // Kein Subscriber — der Mitschnitt darf davon nicht abhängen.
    bus.publish(AgentEvent::new(
        TEXT_DELTA,
        EventData::TextDelta("Erg".into()),
    ));
    bus.publish(AgentEvent::new(
        TEXT_DELTA,
        EventData::TextDelta("ebnis".into()),
    ));
    bus.publish(AgentEvent::new(FINAL, EventData::Final("Ergebnis".into())));

    let text = std::fs::read_to_string(writer.path()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "nur das final-Ereignis: {text}");
    assert_eq!(lines[0]["etype"], FINAL);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein Trace darf nicht größer werden als das Repo, das er beobachtet: ein
/// riesiges Tool-Ergebnis wird gekürzt — MIT Vermerk, nie stillschweigend.
#[test]
fn trace_kuerzt_grosse_nutzlasten_mit_vermerk() {
    use agentkit::trace::MAX_TEXT_CHARS;
    use agentkit::TraceWriter;

    let dir = std::env::temp_dir().join(format!("agentkit_trace_kurz_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = TraceWriter::create(&dir).unwrap();

    let riesig = "x".repeat(MAX_TEXT_CHARS * 3);
    writer.write_event(&AgentEvent::new(
        TOOL_RESULT,
        EventData::ToolResult {
            name: "read_file".to_string(),
            result: riesig.clone(),
        },
    ));

    let text = std::fs::read_to_string(writer.path()).unwrap();
    let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let geschrieben = line["data"]["tool_result"]["result"].as_str().unwrap();
    assert!(geschrieben.chars().count() < riesig.chars().count());
    assert!(
        geschrieben.contains("Zeichen gekürzt"),
        "die Originalgröße muss vermerkt sein: {geschrieben}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Strukturierte Fremd-Nutzlast (`EventData::Structured`) überlebt den Weg
/// über den Bus und in den Trace verlustfrei — das ist die Naht, über die
/// agentkit-swarm & Co. ihre Ereignisse schicken, ohne dass der Kern sie kennt.
#[test]
fn trace_haelt_strukturierte_nutzlast_verlustfrei() {
    use agentkit::TraceWriter;

    let dir = std::env::temp_dir().join(format!("agentkit_trace_struct_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = TraceWriter::create(&dir).unwrap();

    let bus = EventBus::new();
    let q = bus.subscribe();
    bus.publish(AgentEvent::structured(
        "swarm_event",
        json!({"message_queued": {"from": "a", "to": "b", "kind": "request"}}),
        3,
        "a",
    ));
    let ev = q.recv().unwrap();
    writer.write_event(&ev);

    let text = std::fs::read_to_string(writer.path()).unwrap();
    let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(line["etype"], "structured");
    assert_eq!(line["data"]["structured"]["kind"], "swarm_event");
    assert_eq!(
        line["data"]["structured"]["payload"]["message_queued"]["kind"],
        "request"
    );
    assert_eq!(line["source"], "a");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein Trace enthält alles, was der Agent gelesen und geschrieben hat — er
/// gehört nie in ein Repository. Deshalb legt `create` eine `.gitignore` mit
/// `*` daneben (dieselbe Idee wie beim Work-Journal).
#[test]
fn trace_verzeichnis_bekommt_eine_gitignore() {
    use agentkit::TraceWriter;

    let dir = std::env::temp_dir().join(format!("agentkit_trace_gi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = TraceWriter::create(&dir).unwrap();

    assert_eq!(
        std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
        "*\n"
    );
    assert!(writer.path().starts_with(&dir));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ein FEHLGESCHLAGENER Check löst die Prüfpflicht nicht ein.
///
/// Beobachtet an `polyglot_python_react`: `pytest -q react_test.py` mit
/// `exit=1`, im nächsten Schritt die Abschlussmeldung — nach 28 von 100
/// Schritten. Der Agent hörte beim ersten roten Test auf, obwohl
/// `verify_before_final` aktiv war: bis dahin galt JEDER ausgeführte
/// Shell-Befehl als Verifikation, egal wie er ausging.
#[test]
fn ein_roter_check_erfuellt_die_pruefpflicht_nicht() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "write_file",
        "Schreibt eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        |_| Ok("geschrieben".to_string()),
    );
    // Erst rot, dann grün — im ECHTEN Format von `coding.rs`.
    let laeufe = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let l = laeufe.clone();
    reg.add(
        "run_shell",
        "Führt einen Befehl aus.",
        json!({"type":"object","properties":{"command":{"type":"string"}}}),
        move |_| {
            let n = l.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(if n == 0 {
                "exit=1\n--- STDOUT ---\n.....F\n--- STDERR ---\n".to_string()
            } else {
                "exit=0\n--- STDOUT ---\n......\n--- STDERR ---\n".to_string()
            })
        },
    );

    let turns = vec![
        vec![Chunk::tool(
            0,
            "c1",
            "write_file",
            "{\"path\":\"react.py\"}",
        )],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            "{\"command\":\"pytest\"}",
        )],
        // Hier hörte der Agent bisher auf — der rote Test galt als Verifikation.
        vec![Chunk::text("Implemented the reactive cells.")],
        vec![Chunk::tool(
            0,
            "c3",
            "run_shell",
            "{\"command\":\"pytest\"}",
        )],
        vec![Chunk::text("Fertig, Tests grün.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();

    assert_eq!(
        agent.run("repariere react.py"),
        "Fertig, Tests grün.",
        "der Lauf darf nicht mit rotem Check enden"
    );
    let nudges = agent
        .memory
        .messages
        .iter()
        .filter(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("Halt:"))
        })
        .count();
    assert_eq!(nudges, 1, "genau ein Einwurf nach dem roten Check");
}

// ---------------------------------------------------------------------------
// Geschützte Pfade (`--protect-paths`) — die Regel steckt im Werkzeug, nicht im
// Prompt. Anlass: SWE-bench-Lauf 2026-08-08, in dem der Agent trotz zweifachen
// Verbots im Auftrag in 4 von 40 Instanzen eine Testdatei änderte und damit den
// gesamten Patch unbrauchbar machte.

fn schutz_workspace(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_schutz_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    dir
}

#[test]
fn geschuetzte_pfade_lehnen_schreiben_ab() {
    let dir = schutz_workspace("write");
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string(), "test_*.py".to_string()]);

    // Verzeichnis-Muster … (Datei muss existieren, sonst ist es eine Neuanlage)
    std::fs::write(dir.join("tests/test_x.py"), "alt").unwrap();
    let r = tools.write_file("tests/test_x.py", "boese").unwrap();
    assert!(r.starts_with("ERROR:"), "abgelehnt, aber weich: {r}");
    assert!(r.contains("schreibgeschützt"), "nennt den Grund: {r}");
    assert_eq!(
        std::fs::read_to_string(dir.join("tests/test_x.py")).unwrap(),
        "alt",
        "Inhalt unveraendert"
    );

    // … und Dateiname-Muster ohne '/', auch tief im Baum.
    std::fs::create_dir_all(dir.join("pkg/sub")).unwrap();
    std::fs::write(dir.join("pkg/sub/test_y.py"), "alt").unwrap();
    assert!(tools
        .write_file("pkg/sub/test_y.py", "boese")
        .unwrap()
        .starts_with("ERROR:"));

    // Quellcode bleibt erlaubt.
    assert!(tools.write_file("pkg/quelle.py", "gut").is_ok());
    assert!(dir.join("pkg/quelle.py").exists());
}

#[test]
fn geschuetzte_pfade_lehnen_edit_ab() {
    let dir = schutz_workspace("edit");
    std::fs::write(dir.join("tests/test_a.py"), "alt\n").unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string()]);

    let r = tools.edit_file("tests/test_a.py", "alt", "neu").unwrap();
    assert!(r.starts_with("ERROR:"), "{r}");
    assert_eq!(
        std::fs::read_to_string(dir.join("tests/test_a.py")).unwrap(),
        "alt\n",
        "Inhalt unverändert"
    );
}

#[test]
fn ohne_muster_ist_nichts_geschuetzt() {
    let dir = schutz_workspace("leer");
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    assert!(tools.write_file("tests/test_x.py", "ok").is_ok());
}

#[test]
fn sub_agenten_erben_den_pfadschutz() {
    // Ein Klon der CodingTools ist genau das, was ein Sub-Agent bekommt
    // (roles.rs::build_registry klont dieselbe Instanz). Eine Sperre, die den
    // Klon nicht erreicht, wäre wirkungslos — der Orchestrator müsste nur
    // delegieren.
    let dir = schutz_workspace("klon");
    std::fs::write(dir.join("tests/test_x.py"), "alt").unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string()]);
    let klon = tools.clone();
    assert!(klon
        .write_file("tests/test_x.py", "boese")
        .unwrap()
        .starts_with("ERROR:"));
}

#[test]
fn nur_testrunner_gelten_als_pruefung() {
    use agentkit::coding::shell_ist_pruefung;
    // Das Muster, an dem es real scheiterte: die Testdatei direkt als Skript.
    assert!(!shell_ist_pruefung("python3 dot_dsl_test.py"));
    assert!(!shell_ist_pruefung("ls -la"));
    assert!(!shell_ist_pruefung("git diff"));
    // Echte Runner.
    assert!(shell_ist_pruefung("pytest -q test_x.py"));
    assert!(shell_ist_pruefung("python -m pytest"));
    assert!(shell_ist_pruefung("cargo test --lib"));
    assert!(shell_ist_pruefung("cd /testbed && ./tests/runtests.py foo"));
    assert!(shell_ist_pruefung("NPM_CONFIG_COLOR=false npm test"));
}

#[test]
fn pfadschutz_gilt_auch_fuer_die_shell() {
    // Gemessen in v2-work/astropy-7746: nach der Abweisung durch `write_file`
    // schrieb derselbe Agent die Testdatei per `python - <<PY … p.write_text()`.
    let dir = schutz_workspace("shell");
    std::fs::write(
        dir.join("tests/test_wcs.py"),
        "alt
",
    )
    .unwrap();
    std::fs::write(
        dir.join("tests/test_a.py"),
        "alt
",
    )
    .unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string(), "test_*.py".to_string()]);

    let heredoc = "python - <<'PY'\nfrom pathlib import Path\np = Path('tests/test_wcs.py')\n\
                   p.write_text(p.read_text() + 'neu')\nPY";
    let r = tools.run_shell(heredoc).unwrap();
    assert!(
        r.starts_with("ERROR:"),
        "Heredoc-Schreiben muss abgewiesen werden: {r}"
    );

    for schreibend in [
        "echo kaputt > tests/test_a.py",
        "cat neu.py >> tests/test_a.py",
        "sed -i 's/a/b/' tests/test_a.py",
        "cp beliebig.py tests/test_a.py",
    ] {
        let r = tools.run_shell(schreibend).unwrap();
        assert!(
            r.starts_with("ERROR:"),
            "nicht abgewiesen: {schreibend} -> {r}"
        );
    }
}

#[test]
fn pfadschutz_laesst_lesen_und_testen_zu() {
    // Die wichtigere Hälfte: Eine Sperre, die das AUSFÜHREN der Tests
    // verhindert, nimmt dem Agenten die Verifikation und richtet mehr Schaden
    // an, als sie verhindert.
    let dir = schutz_workspace("lesen");
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string(), "test_*.py".to_string()]);

    for erlaubt in [
        "echo pytest -q tests/test_a.py",
        "echo cat tests/test_a.py",
        "echo pytest tests/test_a.py > ergebnis.log",
    ] {
        let r = tools.run_shell(erlaubt).unwrap();
        assert!(
            !r.starts_with("ERROR:"),
            "faelschlich abgewiesen: {erlaubt} -> {r}"
        );
    }
}

#[test]
fn eigene_neue_testdatei_bleibt_erlaubt() {
    // Der Sinn der Sperre ist die KOLLISION mit dem offiziellen test_patch von
    // SWE-bench, und der fasst nur bestehende Dateien an. Gemessen in v3-basis:
    // 38 abgewiesene Schreibversuche über 25 Instanzen, überwiegend auf
    // selbst erfundene Namen — die Sperre nahm dem Agenten seinen
    // Reproduktions-Test, statt eine Kollision zu verhindern.
    let dir = schutz_workspace("neuanlage");
    let tools = CodingTools::new(dir.to_str().unwrap(), false)
        .with_protected_paths(vec!["tests/**".to_string(), "test_*.py".to_string()]);

    // Neu anlegen: erlaubt, per Werkzeug …
    assert!(tools
        .write_file("tests/test_meine_repro.py", "assert True")
        .is_ok());
    assert!(dir.join("tests/test_meine_repro.py").exists());

    // … und per Shell.
    let heredoc = "python - <<'PY'\nfrom pathlib import Path\n\
                   Path('tests/test_zweite_repro.py').write_text('x')\nPY";
    assert!(!tools.run_shell(heredoc).unwrap().starts_with("ERROR:"));

    // Eine BESTEHENDE Datei bleibt gesperrt — auch die eben angelegte.
    let r = tools
        .write_file("tests/test_meine_repro.py", "ueberschrieben")
        .unwrap();
    assert!(
        r.starts_with("ERROR:"),
        "bestehende Datei muss gesperrt bleiben: {r}"
    );
}

#[test]
fn abschluss_ohne_jede_aenderung_bekommt_einen_einwurf() {
    // Gemessen: neun Laeufe der Runden 2/3 endeten als `empty_patch` — leerer
    // Arbeitsbaum bei zuversichtlicher Erfolgsmeldung. Die bestehende
    // Pruefpflicht griff nicht, weil sie erst DURCH eine Aenderung entsteht.
    let dir = std::env::temp_dir().join(format!("agentkit_keine_aend_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let mut tools = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut tools, None);

    let llm = Arc::new(FakeLlm::new(vec![
        // Nur lesen, dann "fertig" behaupten …
        vec![Chunk::tool(0, "c1", "list_files", r#"{"path":"."}"#)],
        vec![Chunk::text("Ich habe die Konfiguration angepasst.")],
        // … nach dem Einwurf tatsaechlich schreiben und abschliessen.
        vec![Chunk::tool(
            0,
            "c2",
            "write_file",
            r#"{"path":"a.txt","content":"jetzt wirklich"}"#,
        )],
        vec![Chunk::text("Jetzt ist a.txt geschrieben.")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    agent.run("mach was");

    let einwuerfe = agent
        .memory
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("Halt: Du willst abschließen"))
        })
        .count();
    assert_eq!(
        einwuerfe, 1,
        "genau ein Einwurf; Verlauf: {:?}",
        agent.memory.messages
    );
    assert!(
        dir.join("a.txt").exists(),
        "der Agent hat danach geschrieben"
    );
}

#[test]
fn ein_lauf_mit_aenderung_bekommt_keinen_solchen_einwurf() {
    // Die Gegenprobe: Wer schreibt und prueft, soll nicht behelligt werden.
    let dir = std::env::temp_dir().join(format!("agentkit_mit_aend_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let mut tools = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), false).register(&mut tools, None);

    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "c1",
            "write_file",
            r#"{"path":"a.txt","content":"x"}"#,
        )],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            r#"{"command":"echo pytest -q ok"}"#,
        )],
        vec![Chunk::text("a.txt geschrieben und geprueft.")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    agent.run("mach was");

    assert!(
        !agent.memory.messages.iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|c| c.starts_with("Halt: Du willst abschließen"))),
        "kein Einwurf noetig; Verlauf: {:?}",
        agent.memory.messages
    );
}

// ---------------------------------------------------- Ausführungs-Strategien

use agentkit::events::PLAN;
use agentkit::{run_strategy_from_str, run_with_strategy, PlanExecuteParams, RunStrategy};

#[test]
fn run_strategy_from_str_kennt_alle_werte() {
    assert_eq!(
        run_strategy_from_str("react"),
        RunStrategy::Direct(Strategy::React)
    );
    assert_eq!(
        run_strategy_from_str("plan"),
        RunStrategy::Direct(Strategy::Plan)
    );
    assert_eq!(
        run_strategy_from_str("plain"),
        RunStrategy::Direct(Strategy::Plain)
    );
    assert_eq!(
        run_strategy_from_str("plan_execute"),
        RunStrategy::PlanExecute(PlanExecuteParams::default())
    );
    // Tippfehler im Profil darf den Lauf nicht abbrechen — Fallback wie
    // `strategy_from_str`.
    assert_eq!(
        run_strategy_from_str("quatsch"),
        RunStrategy::Direct(Strategy::React)
    );
}

/// Agent mit `add`-Tool und frei vorgegebenen Turns — die Strategie-Tests
/// brauchen andere Skripte als [`agent_with_tool`].
fn strategie_agent(turns: Vec<Vec<Chunk>>) -> (Agent, Arc<FakeLlm>) {
    let mut reg = ToolRegistry::new();
    reg.add(
        "add",
        "Addiert zwei Zahlen.",
        json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
        |args: Value| {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        },
    );
    let llm = Arc::new(FakeLlm::new(turns));
    let agent = Agent::builder(llm.clone())
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();
    (agent, llm)
}

fn alle_events(q: &std::sync::mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut seen = Vec::new();
    while let Ok(ev) = q.try_recv() {
        seen.push(ev);
    }
    seen
}

#[test]
fn plan_execute_voller_lauf() {
    // Plan (1) -> Schritt 1 mit Tool (2) -> Reflexion (1) -> Schritt 2 (1)
    // -> Reflexion (1) -> Abschluss (1) = 7 Turns.
    let turns = vec![
        vec![Chunk::text(r#"["Zahl ausrechnen", "Ergebnis melden"]"#)],
        vec![Chunk::tool(
            0,
            "c1",
            "add",
            &json!({"a":2,"b":3}).to_string(),
        )],
        vec![Chunk::text("Die Summe ist 5.")],
        vec![Chunk::text("ERLEDIGT")],
        vec![Chunk::text("Gemeldet: 5.")],
        vec![Chunk::text("ERLEDIGT")],
        vec![Chunk::text("Auftrag erledigt: 2+3=5.")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let final_ = run_with_strategy(
        &mut agent,
        "Rechne 2+3 und melde das Ergebnis.",
        &bus,
        7,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "Auftrag erledigt: 2+3=5.");
    assert_eq!(llm.calls(), 7);

    let seen = alle_events(&q);
    // Genau EIN abschließendes DONE mit leerer Source — die Phasen-DONEs
    // tragen alle eine Source und beenden die Frontend-Schleifen nicht.
    let root_dones: Vec<_> = seen
        .iter()
        .filter(|e| e.etype == DONE && e.source.is_empty())
        .collect();
    assert_eq!(root_dones.len(), 1);
    assert_eq!(seen.last().unwrap().etype, DONE);
    // Root-FINAL trägt die Abschluss-Antwort.
    let root_final = seen
        .iter()
        .find(|e| e.etype == FINAL && e.source.is_empty())
        .unwrap();
    assert_eq!(
        root_final.data,
        EventData::Final("Auftrag erledigt: 2+3=5.".into())
    );
    // Phasen laufen mit sprechender Source.
    for source in ["plan", "schritt 1/2", "schritt 2/2", "abschluss"] {
        assert!(
            seen.iter().any(|e| e.source == source),
            "Source {source:?} fehlt"
        );
    }
    // Plan-Fortschritt: pending -> in_progress/done je Schritt.
    let plaene: Vec<Vec<Step>> = seen
        .iter()
        .filter(|e| e.etype == PLAN && e.source.is_empty())
        .map(|e| match &e.data {
            EventData::Plan(steps) => steps.clone(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(plaene.len(), 5);
    assert_eq!(plaene[0][0].status, "pending");
    assert_eq!(plaene[1][0].status, "in_progress");
    assert_eq!(plaene[2][0].status, "done");
    assert_eq!(plaene[4].iter().filter(|s| s.status == "done").count(), 2);
    assert!(seen.iter().all(|e| e.task_id == 7));
}

#[test]
fn plan_execute_faellt_ohne_plan_auf_direktlauf_zurueck() {
    let turns = vec![
        vec![Chunk::text("Kein Plan, ich lege einfach los.")],
        vec![Chunk::text("direkt gelöst")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let final_ = run_with_strategy(
        &mut agent,
        "Mach was.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "direkt gelöst");
    assert_eq!(llm.calls(), 2);
    let seen = alle_events(&q);
    assert!(seen.iter().all(|e| e.etype != PLAN));
    assert_eq!(
        seen.iter()
            .filter(|e| e.etype == DONE && e.source.is_empty())
            .count(),
        1
    );
}

#[test]
fn plan_execute_reflexion_loest_nacharbeit_aus() {
    // Plan -> Schritt -> Reflexion (NACHARBEIT) -> Nacharbeit -> Abschluss.
    // Nach der einen erlaubten Nacharbeit wird NICHT erneut reflektiert
    // (max_rework_per_step begrenzt die Kosten).
    let turns = vec![
        vec![Chunk::text(r#"["Datei schreiben"]"#)],
        vec![Chunk::text("geschrieben")],
        vec![Chunk::text("NACHARBEIT: Der Test fehlt noch.")],
        vec![Chunk::text("Test ergänzt")],
        vec![Chunk::text("fertig")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let final_ = run_with_strategy(
        &mut agent,
        "Schreib die Datei.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "fertig");
    assert_eq!(llm.calls(), 5);
    let seen = alle_events(&q);
    for source in ["reflexion 1/1", "nacharbeit 1/1"] {
        assert!(
            seen.iter().any(|e| e.source == source),
            "Source {source:?} fehlt"
        );
    }
}

#[test]
fn plan_execute_reflexion_erledigt_arbeitet_nicht_nach() {
    let turns = vec![
        vec![Chunk::text(r#"["Datei schreiben"]"#)],
        vec![Chunk::text("geschrieben")],
        vec![Chunk::text("ERLEDIGT")],
        vec![Chunk::text("fertig")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let final_ = run_with_strategy(
        &mut agent,
        "Schreib die Datei.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "fertig");
    assert_eq!(llm.calls(), 4);
}

#[test]
fn plan_execute_reicht_abbruch_sentinel_durch() {
    let (mut agent, llm) = strategie_agent(vec![vec![Chunk::text("egal")]]);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let cancel = new_cancel();
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let final_ = run_with_strategy(
        &mut agent,
        "egal",
        &bus,
        -1,
        Some(&cancel),
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "(abgebrochen)");
    assert_eq!(llm.calls(), 0);
    let seen = alle_events(&q);
    // Kein Root-FINAL für ein Sentinel (wie im Direct-Pfad), aber das
    // abschließende Root-DONE kommt trotzdem.
    assert!(!seen.iter().any(|e| e.etype == FINAL && e.source.is_empty()));
    assert_eq!(
        seen.iter()
            .filter(|e| e.etype == DONE && e.source.is_empty())
            .count(),
        1
    );
}

#[test]
fn plan_execute_markiert_budget_schritt_als_failed_und_macht_weiter() {
    // step_max_steps = 1: der Schritt verbraucht seinen einzigen Loop-Schritt
    // mit dem Tool-Aufruf -> "(max_steps erreicht)" -> failed, Abschluss folgt.
    let turns = vec![
        vec![Chunk::text(r#"["Etwas rechnen"]"#)],
        vec![Chunk::tool(
            0,
            "c1",
            "add",
            &json!({"a":1,"b":1}).to_string(),
        )],
        vec![Chunk::text("Rechnung blieb offen.")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let params = PlanExecuteParams {
        step_max_steps: 1,
        reflect: false,
        // Ohne Umplanung: dieser Test prüft gezielt, dass ein gescheiterter
        // Schritt markiert wird und der Lauf trotzdem weitergeht.
        max_replans: 0,
        ..PlanExecuteParams::default()
    };
    let final_ = run_with_strategy(
        &mut agent,
        "Rechne.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(params),
    );
    assert_eq!(final_, "Rechnung blieb offen.");
    assert_eq!(llm.calls(), 3);
    let seen = alle_events(&q);
    let letzter_plan = seen
        .iter()
        .rev()
        .find(|e| e.etype == PLAN)
        .map(|e| match &e.data {
            EventData::Plan(steps) => steps.clone(),
            _ => unreachable!(),
        })
        .unwrap();
    assert_eq!(letzter_plan[0].status, "failed");
}

/// Der letzte PLAN-Stand mit leerer Source aus einem Event-Mitschnitt — die
/// Umplanungs-Tests prüfen alle denselben Endzustand der Schrittliste.
fn letzter_plan(seen: &[AgentEvent]) -> Vec<Step> {
    seen.iter()
        .rev()
        .find(|e| e.etype == PLAN && e.source.is_empty())
        .map(|e| match &e.data {
            EventData::Plan(steps) => steps.clone(),
            _ => unreachable!(),
        })
        .expect("kein PLAN-Event gesehen")
}

#[test]
fn plan_execute_reflexion_ersetzt_rest_des_plans() {
    // Plan (2 Schritte) -> Schritt 1 -> Reflexion sagt NEUER PLAN -> der
    // ersetzte Schritt läuft statt des ursprünglichen zweiten -> Abschluss.
    let turns = vec![
        vec![Chunk::text(r#"["Zahl ausrechnen", "Ergebnis melden"]"#)],
        vec![Chunk::text("Die Summe ist 5.")],
        vec![Chunk::text(
            r#"NEUER PLAN: ["Ergebnis in Datei schreiben"]"#,
        )],
        vec![Chunk::text("in ergebnis.txt geschrieben")],
        vec![Chunk::text("ERLEDIGT")],
        vec![Chunk::text("fertig: 5 steht in ergebnis.txt")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let final_ = run_with_strategy(
        &mut agent,
        "Rechne 2+3.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );
    assert_eq!(final_, "fertig: 5 steht in ergebnis.txt");
    assert_eq!(llm.calls(), 6);
    let seen = alle_events(&q);
    let plan = letzter_plan(&seen);
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].status, "done");
    assert_eq!(plan[1].step, "Ergebnis in Datei schreiben");
    assert_eq!(plan[1].status, "done");
    // Der verworfene Original-Schritt lief nie.
    assert!(plan.iter().all(|s| s.step != "Ergebnis melden"));
}

#[test]
fn plan_execute_umplanung_nach_gescheitertem_schritt() {
    // step_max_steps = 1: Schritt 1 verbrennt seinen einzigen Loop-Schritt mit
    // dem Tool-Aufruf -> failed -> Umplanungs-Prüfung ersetzt den Rest.
    let turns = vec![
        vec![Chunk::text(r#"["Etwas rechnen", "Ergebnis melden"]"#)],
        vec![Chunk::tool(
            0,
            "c1",
            "add",
            &json!({"a":1,"b":1}).to_string(),
        )],
        vec![Chunk::text(r#"["Anders rechnen"]"#)],
        vec![Chunk::text("anders gerechnet: 2")],
        vec![Chunk::text("Abschluss: 2, erster Anlauf scheiterte.")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let params = PlanExecuteParams {
        step_max_steps: 1,
        reflect: false,
        ..PlanExecuteParams::default()
    };
    let final_ = run_with_strategy(
        &mut agent,
        "Rechne.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(params),
    );
    assert_eq!(final_, "Abschluss: 2, erster Anlauf scheiterte.");
    assert_eq!(llm.calls(), 5);
    let seen = alle_events(&q);
    assert!(
        seen.iter().any(|e| e.source == "umplanung 1/2"),
        "Source \"umplanung 1/2\" fehlt"
    );
    let plan = letzter_plan(&seen);
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].status, "failed");
    assert_eq!(plan[1].step, "Anders rechnen");
    assert_eq!(plan[1].status, "done");
}

#[test]
fn plan_execute_umplanung_weiter_laesst_plan_stehen() {
    // Die Umplanungs-Prüfung antwortet WEITER — der Plan bleibt unverändert,
    // der ursprüngliche zweite Schritt läuft.
    let turns = vec![
        vec![Chunk::text(r#"["Etwas rechnen", "Ergebnis melden"]"#)],
        vec![Chunk::tool(
            0,
            "c1",
            "add",
            &json!({"a":1,"b":1}).to_string(),
        )],
        vec![Chunk::text("WEITER")],
        vec![Chunk::text("gemeldet")],
        vec![Chunk::text("Abschluss.")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let params = PlanExecuteParams {
        step_max_steps: 1,
        reflect: false,
        ..PlanExecuteParams::default()
    };
    let final_ = run_with_strategy(
        &mut agent,
        "Rechne.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(params),
    );
    assert_eq!(final_, "Abschluss.");
    assert_eq!(llm.calls(), 5);
    let plan = letzter_plan(&alle_events(&q));
    assert_eq!(plan.len(), 2);
    assert_eq!(plan[0].status, "failed");
    assert_eq!(plan[1].step, "Ergebnis melden");
    assert_eq!(plan[1].status, "done");
}

#[test]
fn plan_execute_max_replans_erschoepft_ignoriert_neuen_plan() {
    // max_replans = 0: die Reflexion darf NEUER PLAN sagen, der Treiber
    // ersetzt aber nichts mehr — das Urteil zählt wie ERLEDIGT.
    let turns = vec![
        vec![Chunk::text(r#"["Datei schreiben"]"#)],
        vec![Chunk::text("geschrieben")],
        vec![Chunk::text(r#"NEUER PLAN: ["Noch ein Schritt"]"#)],
        vec![Chunk::text("Abschluss.")],
    ];
    let (mut agent, llm) = strategie_agent(turns);
    let bus = EventBus::new();
    let q = bus.subscribe();
    let params = PlanExecuteParams {
        max_replans: 0,
        ..PlanExecuteParams::default()
    };
    let final_ = run_with_strategy(
        &mut agent,
        "Schreib die Datei.",
        &bus,
        -1,
        None,
        &RunStrategy::PlanExecute(params),
    );
    assert_eq!(final_, "Abschluss.");
    assert_eq!(llm.calls(), 4);
    let plan = letzter_plan(&alle_events(&q));
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].status, "done");
}

// ---------------------------------------------------------------------------
// Zusätzliche NUR-LESBARE Sandbox-Wurzeln (`--allow-read`,
// `CodingTools::with_read_roots`). Anlass: ein Skill soll aus einer fremden,
// nicht in den Workspace kopierten Sammlung lesen dürfen (z. B. einer
// referenzierten `../andere-sammlung/profile.md`), ohne dass der Agent dort
// auch schreiben darf — die Schreib-Sandbox bleibt strikt der Workspace.

/// Legt Workspace UND eine separate `read_root` unter demselben Basisordner an.
fn allow_read_workspace(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let base =
        std::env::temp_dir().join(format!("agentkit_allowread_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&base).ok();
    let ws = base.join("ws");
    let extern_dir = base.join("extern");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&extern_dir).unwrap();
    (ws, extern_dir)
}

#[test]
fn read_file_liest_absoluten_pfad_aus_read_root() {
    let (ws, extern_dir) = allow_read_workspace("lesen");
    std::fs::write(extern_dir.join("profile.md"), "PROFIL-INHALT").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);

    let abs = extern_dir.join("profile.md");
    assert_eq!(
        tools.read_file(abs.to_str().unwrap()).unwrap(),
        "PROFIL-INHALT"
    );

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Regression: ein absoluter Pfad außerhalb von Workspace UND read_roots bleibt
/// abgelehnt — `--allow-read` erweitert die Sandbox NICHT auf beliebige Pfade.
#[test]
fn read_file_lehnt_absoluten_pfad_ausserhalb_workspace_und_read_roots_ab() {
    let (ws, extern_dir) = allow_read_workspace("ausserhalb");
    let fremd =
        std::env::temp_dir().join(format!("agentkit_allowread_fremd_{}", std::process::id()));
    std::fs::remove_dir_all(&fremd).ok();
    std::fs::create_dir_all(&fremd).unwrap();
    std::fs::write(fremd.join("geheim.txt"), "GEHEIM").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);

    let abs = fremd.join("geheim.txt");
    let err = tools.read_file(abs.to_str().unwrap()).unwrap_err();
    assert!(err.contains("außerhalb der Sandbox"), "{err}");

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
    std::fs::remove_dir_all(&fremd).ok();
}

/// Ein LEERER `--allow-read`-Eintrag darf die Lese-Sandbox nicht aufheben.
/// Ein `Path` ohne Komponenten ist Präfix von JEDEM Pfad — ohne Filterung
/// läge damit jeder absolute Pfad „in einer Lese-Wurzel", und `read_file`
/// läse das ganze Dateisystem. Die Filterung sitzt in `with_read_roots`,
/// damit KEIN Aufrufer (CLI, Profil-Datei, künftige dritte Quelle) sie
/// umgehen kann.
#[test]
fn leerer_read_root_eintrag_oeffnet_die_sandbox_nicht() {
    let (ws, extern_dir) = allow_read_workspace("leer");
    let geheim = extern_dir.join("geheim.txt");
    std::fs::write(&geheim, "streng geheim").unwrap();

    let ct = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![String::new(), "   ".to_string()]);
    let err = ct
        .read_file(geheim.to_str().unwrap())
        .expect_err("leerer Eintrag darf keine Wurzel sein");
    assert!(err.contains("außerhalb der Sandbox"), "{err}");
}

/// Derselbe Mechanismus am Workspace: `agentkit -w` ohne Wert am Zeilenende
/// liefert einen leeren String. Bliebe der stehen, wäre das ganze
/// Dateisystem les- UND schreibbar. Ein leerer Workspace fällt deshalb auf
/// `"."` zurück.
#[test]
fn leerer_workspace_faellt_auf_das_arbeitsverzeichnis_zurueck() {
    let ct = CodingTools::new("", false);
    let ausserhalb = if cfg!(windows) {
        "C:/Windows/win.ini"
    } else {
        "/etc/passwd"
    };
    let err = ct
        .read_file(ausserhalb)
        .expect_err("leerer Workspace darf nicht das ganze Dateisystem öffnen");
    assert!(err.contains("außerhalb der Sandbox"), "{err}");
}

/// Die eigentliche Rechte-Grenze: eine read_root ist NUR lesbar.
#[test]
fn write_und_edit_lehnen_read_root_ab() {
    let (ws, extern_dir) = allow_read_workspace("schreiben");
    let ziel = extern_dir.join("datei.txt");
    std::fs::write(&ziel, "alt").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);
    let abs = ziel.to_str().unwrap();

    let err = tools.write_file(abs, "neu").unwrap_err();
    assert!(err.contains("nur-lesbaren Wurzel"), "{err}");
    assert!(err.contains("--allow-read"), "{err}");

    let err2 = tools.edit_file(abs, "alt", "neu").unwrap_err();
    assert!(err2.contains("nur-lesbaren Wurzel"), "{err2}");

    assert_eq!(
        std::fs::read_to_string(&ziel).unwrap(),
        "alt",
        "Inhalt unveraendert"
    );

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Mehrdeutigkeit: ein RELATIVER Pfad löst weiterhin ausschließlich gegen den
/// Workspace auf — auch wenn eine gleichnamige Datei in einer read_root liegt.
#[test]
fn relativer_pfad_bleibt_gegen_workspace_aufgeloest_trotz_gleichnamiger_read_root_datei() {
    let (ws, extern_dir) = allow_read_workspace("mehrdeutig");
    std::fs::write(ws.join("README.md"), "WORKSPACE-VERSION").unwrap();
    std::fs::write(extern_dir.join("README.md"), "READ-ROOT-VERSION").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);

    assert_eq!(tools.read_file("README.md").unwrap(), "WORKSPACE-VERSION");

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Regression: leere `read_roots` (kein `--allow-read`) verhalten sich exakt
/// wie vor dieser Änderung — normales Lesen/Schreiben im Workspace, absolute
/// Pfade draußen bleiben abgelehnt.
#[test]
fn ohne_read_roots_verhaelt_sich_alles_wie_bisher() {
    let dir = std::env::temp_dir().join(format!("agentkit_allowread_leer_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let fremd = std::env::temp_dir().join(format!(
        "agentkit_allowread_leer_fremd_{}",
        std::process::id()
    ));
    std::fs::remove_dir_all(&fremd).ok();
    std::fs::create_dir_all(&fremd).unwrap();
    std::fs::write(fremd.join("x.txt"), "x").unwrap();

    let tools = CodingTools::new(dir.to_str().unwrap(), false).with_read_roots(vec![]);

    tools.write_file("a.txt", "hallo").unwrap();
    assert_eq!(tools.read_file("a.txt").unwrap(), "hallo");
    assert!(tools
        .read_file(fremd.join("x.txt").to_str().unwrap())
        .is_err());

    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&fremd).ok();
}

/// Anzeige-Pfade: Treffer aus dem Workspace bleiben relativ, Treffer aus einer
/// read_root (außerhalb des Workspace) werden absolut ausgegeben — ein
/// relativer Pfad über den Workspace hinaus wäre hier nur Verwirrung.
#[test]
fn glob_und_grep_zeigen_read_root_treffer_absolut_workspace_treffer_relativ() {
    let (ws, extern_dir) = allow_read_workspace("anzeige");
    std::fs::write(ws.join("innen.py"), "def innen(): pass").unwrap();
    std::fs::write(extern_dir.join("aussen.py"), "def aussen(): pass").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);

    let innen = tools.glob_files("*.py", ".", 50).unwrap();
    assert!(innen.contains("innen.py"), "{innen}");
    assert!(!innen.contains(ws.to_str().unwrap()), "{innen}");

    let erwartet = extern_dir.join("aussen.py");
    let aussen = tools
        .glob_files("*.py", extern_dir.to_str().unwrap(), 50)
        .unwrap();
    assert!(aussen.contains(erwartet.to_str().unwrap()), "{aussen}");

    let grep_aussen = tools
        .grep("def aussen", extern_dir.to_str().unwrap(), "**/*", 50)
        .unwrap();
    assert!(
        grep_aussen.contains(erwartet.to_str().unwrap()),
        "{grep_aussen}"
    );

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Wie bei einer read_root-losen Sandbox: ein Symlink INNERHALB einer
/// read_root, der nach außen zeigt, ist kein Schlupfloch — `real_ancestor`
/// greift auch hier.
#[test]
#[cfg(unix)]
fn symlink_ausbruch_aus_read_root_wird_abgelehnt() {
    let base = std::env::temp_dir().join(format!("agentkit_allowread_link_{}", std::process::id()));
    std::fs::remove_dir_all(&base).ok();
    let ws = base.join("ws");
    let extern_dir = base.join("extern");
    let geheim_dir = base.join("geheim");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&extern_dir).unwrap();
    std::fs::create_dir_all(&geheim_dir).unwrap();
    std::fs::write(geheim_dir.join("secret.txt"), "GEHEIM").unwrap();
    std::os::unix::fs::symlink(geheim_dir.join("secret.txt"), extern_dir.join("link.txt")).unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false)
        .with_read_roots(vec![extern_dir.to_str().unwrap().to_string()]);

    let abs = extern_dir.join("link.txt");
    assert!(tools.read_file(abs.to_str().unwrap()).is_err());

    std::fs::remove_dir_all(&base).ok();
}

// ---------------------------------------------------------------------------
// Zusätzliche Arbeitsverzeichnisse (`--add-dir`, `/add-dir`,
// `CodingTools::add_dir`): Wurzeln neben dem Workspace, in denen gelesen UND
// geschrieben werden darf — auch erst zur Laufzeit freigegeben.

/// Ein Zusatzverzeichnis ist über den absoluten Pfad und über `../` erreichbar,
/// zum Lesen wie zum Schreiben; alles andere bleibt draußen.
#[test]
fn add_dir_erlaubt_lesen_und_schreiben_neben_dem_workspace() {
    let (ws, extern_dir) = allow_read_workspace("adddir_rw");
    std::fs::write(extern_dir.join("lib.rs"), "alt").unwrap();
    let fremd = ws.parent().unwrap().join("fremd");
    std::fs::create_dir_all(&fremd).unwrap();
    std::fs::write(fremd.join("x.txt"), "FREMD").unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false);
    let abs = extern_dir.join("lib.rs");
    assert!(
        tools.read_file(abs.to_str().unwrap()).is_err(),
        "vor add_dir gesperrt"
    );

    tools.add_dir(extern_dir.to_str().unwrap()).unwrap();
    assert_eq!(tools.read_file(abs.to_str().unwrap()).unwrap(), "alt");
    tools
        .edit_file(abs.to_str().unwrap(), "alt", "neu")
        .unwrap();
    assert_eq!(tools.read_file("../extern/lib.rs").unwrap(), "neu");
    tools.write_file("../extern/sub/neu.txt", "hallo").unwrap();
    assert_eq!(
        std::fs::read_to_string(extern_dir.join("sub/neu.txt")).unwrap(),
        "hallo"
    );
    // Suchen dort zeigt absolute Pfade (wie bei einer read_root).
    let treffer = tools
        .grep("neu", extern_dir.to_str().unwrap(), "**/*", 10)
        .unwrap();
    assert!(treffer.contains("lib.rs:1"), "{treffer}");

    assert!(tools.read_file("../fremd/x.txt").is_err());
    assert!(tools.write_file("../fremd/y.txt", "nein").is_err());

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Der Kern von `/add-dir`: Die Freigabe erreicht Tools, die längst
/// registriert sind, und jeden Klon (Sub-Agent, Schwarm-Mitglied).
#[test]
fn add_dir_zur_laufzeit_wirkt_auf_registrierte_tools_und_klone() {
    let (ws, extern_dir) = allow_read_workspace("adddir_laufzeit");
    std::fs::write(extern_dir.join("a.txt"), "INHALT").unwrap();
    let abs = extern_dir.join("a.txt");

    let tools = CodingTools::new(ws.to_str().unwrap(), false);
    let mut reg = ToolRegistry::new();
    tools.register(&mut reg, None);
    let klon = tools.clone();
    assert!(reg.call("read_file", json!({"path": abs})).is_err());

    tools.add_dir(extern_dir.to_str().unwrap()).unwrap();
    assert!(reg
        .call("read_file", json!({"path": abs}))
        .unwrap()
        .contains("INHALT"));
    assert_eq!(klon.read_file(abs.to_str().unwrap()).unwrap(), "INHALT");
    assert_eq!(klon.add_dirs().len(), 1);

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Nur existierende Verzeichnisse werden aufgenommen. Ein leerer Pfad wäre
/// Präfix von allem und höbe die Sandbox auf.
#[test]
fn add_dir_lehnt_leeres_fehlendes_und_dateien_ab() {
    let (ws, extern_dir) = allow_read_workspace("adddir_ungueltig");
    std::fs::write(extern_dir.join("datei.txt"), "x").unwrap();
    let tools = CodingTools::new(ws.to_str().unwrap(), false);

    assert!(tools.add_dir("").is_err());
    assert!(tools.add_dir("   ").is_err());
    assert!(tools
        .add_dir(extern_dir.join("gibtsnicht").to_str().unwrap())
        .is_err());
    assert!(tools
        .add_dir(extern_dir.join("datei.txt").to_str().unwrap())
        .is_err());
    assert!(tools.add_dirs().is_empty());
    assert!(tools.read_file("/etc/hostname").is_err());

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Was schon erreichbar ist, erzeugt keinen zweiten Eintrag; ein umschließendes
/// Verzeichnis ersetzt seine Unterverzeichnisse.
#[test]
fn add_dir_haelt_die_liste_frei_von_doppelten() {
    let (ws, extern_dir) = allow_read_workspace("adddir_doppelt");
    let sub = extern_dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(ws.join("innen")).unwrap();
    let tools = CodingTools::new(ws.to_str().unwrap(), false);

    tools.add_dir(ws.join("innen").to_str().unwrap()).unwrap();
    assert!(tools.add_dirs().is_empty(), "liegt schon im Workspace");

    tools.add_dir(sub.to_str().unwrap()).unwrap();
    tools.add_dir(sub.to_str().unwrap()).unwrap();
    assert_eq!(tools.add_dirs().len(), 1);
    tools.add_dir(extern_dir.to_str().unwrap()).unwrap();
    assert_eq!(
        tools.add_dirs(),
        vec![agentkit::coding::kanonisch(&extern_dir).unwrap()],
        "das umschließende Verzeichnis ersetzt sub"
    );

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Ein Symlink im Zusatzverzeichnis, der nach außen zeigt, ist kein
/// Schlupfloch — weder zum Lesen noch zum Schreiben.
#[test]
#[cfg(unix)]
fn symlink_ausbruch_aus_add_dir_wird_abgelehnt() {
    let (ws, extern_dir) = allow_read_workspace("adddir_link");
    let geheim_dir = ws.parent().unwrap().join("geheim");
    std::fs::create_dir_all(&geheim_dir).unwrap();
    std::fs::write(geheim_dir.join("secret.txt"), "GEHEIM").unwrap();
    std::os::unix::fs::symlink(geheim_dir.join("secret.txt"), extern_dir.join("link.txt")).unwrap();

    let tools = CodingTools::new(ws.to_str().unwrap(), false);
    tools.add_dir(extern_dir.to_str().unwrap()).unwrap();

    let abs = extern_dir.join("link.txt");
    assert!(tools.read_file(abs.to_str().unwrap()).is_err());
    assert!(tools.write_file(abs.to_str().unwrap(), "x").is_err());
    assert_eq!(
        std::fs::read_to_string(geheim_dir.join("secret.txt")).unwrap(),
        "GEHEIM"
    );

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Das Modell erfährt die Zusatzverzeichnisse vor dem Auftrag — hinter dem,
/// was das Frontend ohnehin voranstellt. Ohne Verzeichnisse ändert sich nichts.
#[test]
fn add_dir_turn_context_nennt_die_verzeichnisse_nach_dem_recall() {
    let (ws, extern_dir) = allow_read_workspace("adddir_turn");
    let tools = CodingTools::new(ws.to_str().unwrap(), false);
    let recall: agentkit::TurnContext = Arc::new(|_| Some("RECALL".to_string()));

    let ohne = agentkit::add_dir_turn_context(tools.clone(), None);
    let mit = agentkit::add_dir_turn_context(tools.clone(), Some(recall));
    assert_eq!(ohne("frage"), None);
    assert_eq!(mit("frage").as_deref(), Some("RECALL"));

    let dir = tools.add_dir(extern_dir.to_str().unwrap()).unwrap();
    let text = mit("frage").unwrap();
    assert!(text.starts_with("RECALL\n\n"), "{text}");
    assert!(text.contains(dir.to_str().unwrap()), "{text}");
    assert!(ohne("frage").unwrap().contains(dir.to_str().unwrap()));

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

// ---------------------------------------------------------------------------
// Benannte Workspaces (`agentkit::workspaces`): Ordner + Zusatzverzeichnisse
// unter einem Namen speichern und in einer neuen Sitzung wieder laden.

/// Speichern → Laden ergibt denselben Workspace; Liste und Löschen arbeiten
/// auf demselben Ablageordner.
#[test]
fn workspace_speichern_laden_auflisten_loeschen() {
    use agentkit::workspaces::*;
    let (ws, extern_dir) = allow_read_workspace("wsstore_rund");
    let cfg = ws.parent().unwrap().join("cfg");
    let gespeichert = SavedWorkspace {
        name: "mein-projekt".to_string(),
        root: ws.clone(),
        dirs: vec![extern_dir.clone()],
    };

    assert!(list_workspaces(&cfg).is_empty());
    save_workspace(&cfg, &gespeichert).unwrap();
    assert_eq!(load_workspace(&cfg, "mein-projekt").unwrap(), gespeichert);
    assert_eq!(list_workspaces(&cfg), vec![gespeichert]);

    let fehlt = load_workspace(&cfg, "anders").unwrap_err();
    assert!(
        fehlt.contains("mein-projekt"),
        "nennt die vorhandenen: {fehlt}"
    );

    delete_workspace(&cfg, "mein-projekt").unwrap();
    assert!(list_workspaces(&cfg).is_empty());
    assert!(delete_workspace(&cfg, "mein-projekt").is_err());

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Der Name wird zum Dateinamen — er darf nicht aus dem Ablageordner führen.
#[test]
fn workspace_name_darf_kein_pfad_sein() {
    use agentkit::workspaces::*;
    let (ws, _) = allow_read_workspace("wsstore_name");
    let cfg = ws.parent().unwrap().join("cfg");
    for name in ["", "../x", "a/b", "a\\b", ".versteckt", "mit leer"] {
        let w = SavedWorkspace {
            name: name.to_string(),
            root: ws.clone(),
            dirs: Vec::new(),
        };
        assert!(save_workspace(&cfg, &w).is_err(), "{name:?}");
        assert!(load_workspace(&cfg, name).is_err(), "{name:?}");
    }
    assert!(!cfg.exists(), "nichts geschrieben");

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

/// Der Ablauf einer Sitzung: `/workspace save NAME` speichert den Stand und
/// benennt die Sitzung; ein späteres `/add-dir` führt den Eintrag nach.
#[test]
fn workspace_save_benennt_die_sitzung_und_add_dir_fuehrt_nach() {
    use agentkit::workspaces::*;
    let (ws, extern_dir) = allow_read_workspace("wsstore_cmd");
    let zweites = ws.parent().unwrap().join("zweites");
    std::fs::create_dir_all(&zweites).unwrap();
    let cfg = ws.parent().unwrap().join("cfg");
    let tools = CodingTools::new(ws.to_str().unwrap(), false);
    let mut name = None;

    // Unbenannt: /add-dir gilt nur für die Sitzung, save ohne Namen geht nicht.
    add_dir_command(&[extern_dir.to_str().unwrap()], &tools, None, Some(&cfg)).unwrap();
    assert!(list_workspaces(&cfg).is_empty());
    assert!(workspace_command(&["save"], &tools, &mut name, Some(&cfg)).is_err());

    workspace_command(&["save", "duo"], &tools, &mut name, Some(&cfg)).unwrap();
    assert_eq!(name.as_deref(), Some("duo"));
    let geladen = load_workspace(&cfg, "duo").unwrap();
    assert_eq!(geladen.root, agentkit::coding::kanonisch(&ws).unwrap());
    assert_eq!(
        geladen.dirs,
        vec![agentkit::coding::kanonisch(&extern_dir).unwrap()]
    );

    add_dir_command(
        &[zweites.to_str().unwrap()],
        &tools,
        name.as_deref(),
        Some(&cfg),
    )
    .unwrap();
    assert_eq!(load_workspace(&cfg, "duo").unwrap().dirs.len(), 2);

    // Anzeige und Liste nennen Namen und Verzeichnisse.
    let anzeige = workspace_command(&[], &tools, &mut name, Some(&cfg))
        .unwrap()
        .join("\n");
    assert!(
        anzeige.contains("duo") && anzeige.contains("zweites"),
        "{anzeige}"
    );
    let liste = workspace_command(&["list"], &tools, &mut name, Some(&cfg)).unwrap();
    assert_eq!(liste.len(), 1);
    assert!(workspace_command(&["quatsch"], &tools, &mut name, Some(&cfg)).is_err());

    std::fs::remove_dir_all(ws.parent().unwrap()).ok();
}

// ---------------------------------------------------------------------------
// Lange Läufe: Kompaktierung, Kürzung, Abrisse, abgeschnittene Antworten
// ---------------------------------------------------------------------------

/// Ein LLM, dessen `complete()` (die Kompaktierung) den Prompt mitschneidet
/// und eine feste Antwort gibt — oder fehlschlägt.
struct Verdichter {
    antwort: Result<String, String>,
    prompts: std::sync::Mutex<Vec<String>>,
}

impl Verdichter {
    fn neu(antwort: Result<&str, &str>) -> Self {
        Verdichter {
            antwort: antwort.map(String::from).map_err(String::from),
            prompts: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl agentkit::Llm for Verdichter {
    fn complete(
        &self,
        messages: &[Value],
        _tools: Option<&[Value]>,
    ) -> Result<agentkit::Message, String> {
        self.prompts
            .lock()
            .unwrap()
            .push(messages[0]["content"].as_str().unwrap_or("").to_string());
        self.antwort.clone().map(|c| agentkit::Message {
            content: Some(c),
            tool_calls: Vec::new(),
        })
    }
    fn stream(
        &self,
        _messages: &[Value],
        _tools: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        Err("nicht benutzt".to_string())
    }
}

/// Die zweite Kompaktierung muss auf der ersten aufbauen. Vorher fiel deren
/// Notiz (eine `system`-Nachricht) ersatzlos weg: sie stand weder im
/// behaltenen System-Prompt noch im Digest.
#[test]
fn zweite_kompaktierung_baut_auf_der_ersten_auf() {
    let mut mem = ShortTermMemory::new(Some("SYS"));
    for i in 0..8 {
        mem.add_user(&format!("frage {i}"));
    }
    let erste = Verdichter::neu(Ok("ERKENNTNIS-AUS-RUNDE-1"));
    assert!(mem.compact(&erste, 4));
    for i in 8..16 {
        mem.add_user(&format!("frage {i}"));
    }
    let zweite = Verdichter::neu(Ok("RUNDE-2"));
    assert!(mem.compact(&zweite, 4));

    let prompt = &zweite.prompts.lock().unwrap()[0];
    assert!(prompt.contains("ERKENNTNIS-AUS-RUNDE-1"), "{prompt}");
    // Der echte System-Prompt bleibt vorn, genau EINE Notiz folgt.
    assert_eq!(mem.messages[0]["content"], "SYS");
    let notizen = mem
        .messages
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .unwrap_or("")
                .starts_with("Bisheriger Verlauf")
        })
        .count();
    assert_eq!(notizen, 1, "{:?}", mem.messages);
    assert!(mem.messages[1]["content"]
        .as_str()
        .unwrap()
        .contains("RUNDE-2"));
}

/// Scheitert der Zusammenfassungs-Call, darf der Verlauf nicht angetastet
/// werden. Vorher wurde er durch eine LEERE Notiz ersetzt.
#[test]
fn kompaktierung_ohne_zusammenfassung_laesst_verlauf_unveraendert() {
    for antwort in [Err("HTTP 429 (Rate-Limit)"), Ok("   ")] {
        let mut mem = ShortTermMemory::new(Some("SYS"));
        for i in 0..8 {
            mem.add_user(&format!("frage {i}"));
        }
        let vorher = mem.messages.clone();
        assert!(!mem.compact(&Verdichter::neu(antwort), 4));
        assert_eq!(mem.messages, vorher);
    }
}

/// Der Digest enthält die Tool-Aufrufe. Vorher war ein Assistant-Zug, der nur
/// aus Tool-Aufrufen bestand, darin leer — die Zusammenfassung erfuhr nie,
/// welche Dateien geschrieben wurden.
#[test]
fn kompaktierungs_digest_enthaelt_tool_aufrufe() {
    let mut mem = ShortTermMemory::new(Some("SYS"));
    mem.add_user("baue das Feature");
    mem.add(json!({"role": "assistant", "content": "", "tool_calls": [{
        "id": "c1", "type": "function",
        "function": {"name": "write_file", "arguments": "{\"path\":\"src/wichtig.rs\"}"}}]}));
    mem.add(json!({"role": "tool", "tool_call_id": "c1", "content": "geschrieben"}));
    for i in 0..4 {
        mem.add_user(&format!("weiter {i}"));
    }
    let llm = Verdichter::neu(Ok("ok"));
    assert!(mem.compact(&llm, 4));
    let prompt = &llm.prompts.lock().unwrap()[0];
    assert!(prompt.contains("write_file"), "{prompt}");
    assert!(prompt.contains("src/wichtig.rs"), "{prompt}");
    assert!(
        prompt.contains("FEHLVERSUCHE"),
        "strukturierter Prompt fehlt"
    );
}

/// Der Auftrag des laufenden Laufs bleibt wörtlich erhalten, auch wenn er im
/// verdichteten Teil liegt — und das über mehrere Kompaktierungen hinweg.
#[test]
fn kompaktierung_behaelt_den_auftrag_woertlich() {
    let auftrag = "Implementiere X in src/x.rs, aber ändere NICHT die API";
    let mut mem = ShortTermMemory::new(Some("SYS"));
    mem.add_user(auftrag);
    for runde in 0..2 {
        for i in 0..8 {
            mem.add(json!({"role": "assistant", "content": format!("schritt {runde}-{i}")}));
        }
        let llm = Verdichter::neu(Ok("notiz"));
        assert!(mem.compact_keeping_task(&llm, 4, None, Some(auftrag)));
        assert_eq!(mem.messages[2], json!({"role": "user", "content": auftrag}));
    }
    // Ohne Auftrag bleibt es beim alten Verhalten.
    let mut ohne = ShortTermMemory::new(Some("SYS"));
    ohne.add_user(auftrag);
    for i in 0..8 {
        ohne.add(json!({"role": "assistant", "content": format!("s{i}")}));
    }
    assert!(ohne.compact(&Verdichter::neu(Ok("notiz")), 4));
    assert_eq!(ohne.messages.len(), 1 + 1 + 4);
}

#[test]
fn kuerze_mitte_behaelt_anfang_und_ende() {
    use agentkit::memory::kuerze_mitte;
    assert_eq!(kuerze_mitte("kurz", 10), "kurz");
    let text = format!("ANFANG{}ENDE", "x".repeat(1000));
    let k = kuerze_mitte(&text, 90);
    assert!(k.starts_with("ANFANG"), "{k}");
    assert!(k.ends_with("ENDE"), "{k}");
    assert!(k.contains("Zeichen ausgelassen"), "{k}");
    assert!(k.chars().count() < 200);
}

/// Bei langer Ausgabe muss STDERR (dort stehen die Fehler) erhalten bleiben,
/// ebenso das Ende von STDOUT. Vorher wurde bei 16000 Zeichen still
/// abgeschnitten — STDERR fiel komplett weg.
#[cfg(unix)]
#[test]
fn run_shell_behaelt_stderr_und_ende_bei_langer_ausgabe() {
    let dir = std::env::temp_dir().join(format!("agentkit_shell_lang_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    let out = tools
        .run_shell(
            "echo STDOUT-ANFANG; seq 1 20000; echo STDOUT-ENDE; \
             echo FEHLER-IN-ZEILE-42 >&2; exit 1",
        )
        .unwrap();
    assert!(out.starts_with("exit=1"), "{}", &out[..40]);
    assert!(out.contains("STDOUT-ANFANG"));
    assert!(out.contains("STDOUT-ENDE"), "Ende von STDOUT fehlt");
    assert!(out.contains("FEHLER-IN-ZEILE-42"), "STDERR fehlt");
    assert!(out.contains("Zeichen ausgelassen"), "Kürzung ohne Vermerk");
    // Passt in ein Tool-Ergebnis, ohne dass der Loop ein zweites Mal kürzt.
    assert!(out.chars().count() <= agentkit::memory::TRUNCATE_LIMIT);
    std::fs::remove_dir_all(&dir).ok();
}

/// Reißt der Stream mitten in der Übertragung ab, wird der Schritt wiederholt
/// statt der ganze Lauf beendet.
#[test]
fn abriss_mitten_im_stream_wird_wiederholt() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct EinmalAbriss(AtomicUsize);
    impl agentkit::llm::Llm for EinmalAbriss {
        fn complete(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::llm::Message, String> {
            unreachable!()
        }
        fn stream(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            let chunks = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![
                    Ok(Chunk::text("halb")),
                    Err("Stream-Lesefehler: connection reset".to_string()),
                ]
            } else {
                vec![Ok(Chunk::text("vollständig"))]
            };
            Ok(Box::new(chunks.into_iter()))
        }
    }
    let llm = Arc::new(EinmalAbriss(AtomicUsize::new(0)));
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .build();
    assert_eq!(agent.run("los"), "vollständig");
    assert_eq!(llm.0.load(Ordering::SeqCst), 2);
}

/// Ein Tool-Aufruf aus einer an der Ausgabegrenze abgeschnittenen Antwort
/// wird NICHT ausgeführt; das Modell erfährt den wahren Grund.
#[test]
fn abgeschnittener_tool_aufruf_wird_nicht_ausgefuehrt() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let aufrufe = Arc::new(AtomicUsize::new(0));
    let zaehler = aufrufe.clone();
    let mut tools = ToolRegistry::new();
    tools.add(
        "write_file",
        "schreibt",
        json!({"type": "object", "properties": {}}),
        move |_| {
            zaehler.fetch_add(1, Ordering::SeqCst);
            Ok("geschrieben".to_string())
        },
    );
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(
                0,
                "c1",
                "write_file",
                r#"{"path":"a.rs","content":"fn main() {"#,
            ),
            Chunk::truncated(),
        ],
        vec![Chunk::text("aufgeteilt")],
    ]));
    let mut agent = Agent::builder(llm.clone())
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("schreib"), "aufgeteilt");
    assert_eq!(aufrufe.load(Ordering::SeqCst), 0, "Tool lief trotzdem");
    let ergebnis = agent
        .memory
        .messages
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert!(
        ergebnis["content"]
            .as_str()
            .unwrap()
            .contains("abgeschnitten"),
        "{ergebnis}"
    );
}

/// Kaputtes JSON ohne Abschneiden: weiches Ergebnis mit dem echten Grund statt
/// eines Aufrufs mit `{}`.
#[test]
fn ungueltige_tool_argumente_werden_gemeldet() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c1", "add", r#"{"a": 1,"#)],
        vec![Chunk::text("ok")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add(
        "add",
        "addiert",
        json!({"type": "object", "properties": {}}),
        |_| panic!("darf nicht laufen"),
    );
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("rechne"), "ok");
    let ergebnis = agent
        .memory
        .messages
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert!(
        ergebnis["content"]
            .as_str()
            .unwrap()
            .contains("kein gültiges JSON"),
        "{ergebnis}"
    );
}

/// Eine abgeschnittene Antwort ohne Tool-Aufruf geht nicht als finale durch.
#[test]
fn abgeschnittene_textantwort_wird_nachgefordert() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("Die Antwort ist"), Chunk::truncated()],
        vec![Chunk::text("Die Antwort ist 42.")],
    ]));
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("frage"), "Die Antwort ist 42.");
    assert_eq!(llm.calls(), 2);
    assert!(agent
        .memory
        .messages
        .iter()
        .any(|m| m["content"] == agentkit::agent::ABGESCHNITTEN_NUDGE));
}

/// Dreimal derselbe Aufruf mit demselben Ergebnis -> genau ein Einwurf.
#[test]
fn wiederholte_identische_aufrufe_loesen_einen_einwurf_aus() {
    let turns: Vec<Vec<Chunk>> = (0..4)
        .map(|i| vec![Chunk::tool(0, &format!("c{i}"), "status", "{}")])
        .chain(std::iter::once(vec![Chunk::text("fertig")]))
        .collect();
    let llm = Arc::new(FakeLlm::new(turns));
    let mut tools = ToolRegistry::new();
    tools.add(
        "status",
        "Status",
        json!({"type": "object", "properties": {}}),
        |_| Ok("unverändert".to_string()),
    );
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("warte"), "fertig");
    let einwuerfe = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["content"] == agentkit::agent::WIEDERHOLUNG_NUDGE)
        .count();
    assert_eq!(einwuerfe, 1);
}

/// Die gemessene Prompt-Größe löst die Kompaktierung aus, auch wenn die
/// Zeichen/4-Schätzung noch unter dem Budget liegt.
#[test]
fn gemessene_tokens_loesen_kompaktierung_aus() {
    let mut turns: Vec<Vec<Chunk>> = (0..5)
        .map(|i| {
            vec![
                Chunk::tool(0, &format!("c{i}"), "noop", &format!("{{\"i\":{i}}}")),
                Chunk::usage(50_000, 10, 0),
            ]
        })
        .collect();
    turns.push(vec![Chunk::text("fertig")]);
    let llm = Arc::new(FakeLlm::new(turns));
    let mut tools = ToolRegistry::new();
    tools.add(
        "noop",
        "nichts",
        json!({"type": "object", "properties": {}}),
        |_| Ok("ok".to_string()),
    );
    let mut agent = Agent::builder(llm.clone())
        .tools(tools)
        .strategy(Strategy::Plain)
        .token_budget(10_000)
        .build();
    assert_eq!(agent.run("arbeite"), "fertig");
    assert!(
        llm.complete_calls() >= 1,
        "keine Kompaktierung trotz Messung"
    );
    // Der Auftrag überlebt wörtlich.
    assert!(agent
        .memory
        .messages
        .iter()
        .any(|m| m["content"] == "arbeite"));
}

/// `target/` (Cargo-Artefakte, oft zig GB) und `.codegraph/` (Index) sind Rauschen:
/// ein `grep **/*` darüber lief minutenlang. `.claude/worktrees/` (Repo-Kopien
/// paralleler Sessions) fliegt ebenfalls raus, der Rest von `.claude/` (Skills,
/// Agents) und ein beliebiger Ordner `worktrees` bleiben durchsuchbar.
#[test]
fn suche_ueberspringt_build_index_und_worktree_ordner() {
    let dir = std::env::temp_dir().join(format!("agentkit_ignore_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let ct = CodingTools::new(dir.to_str().unwrap(), false);
    for pfad in [
        "src/lib.rs",
        ".claude/skills/s/SKILL.md",
        "worktrees/code.rs",
        "target/debug/artefakt.txt",
        ".codegraph/index.txt",
        ".claude/worktrees/kopie/src/lib.rs",
    ] {
        ct.write_file(pfad, "NADEL\n").unwrap();
    }

    let treffer = ct.grep("NADEL", ".", "**/*", 100).unwrap();
    let dateien = ct.glob_files("**/*", ".", 100).unwrap();
    for ausgabe in [&treffer, &dateien] {
        for erwartet in [
            "src/lib.rs",
            ".claude/skills/s/SKILL.md",
            "worktrees/code.rs",
        ] {
            assert!(
                ausgabe.contains(erwartet),
                "{erwartet} fehlt in:\n{ausgabe}"
            );
        }
        for verboten in ["target/", ".codegraph/", ".claude/worktrees/"] {
            assert!(!ausgabe.contains(verboten), "{verboten} in:\n{ausgabe}");
        }
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// Ist der Stop-Knopf gesetzt, kehren `grep` und `glob_files` mit dem
/// Abbruch-Ergebnis zurück, statt den Baum weiter zu durchlaufen. Die Tools
/// kommen nur über den Lauf an den Cancel — deshalb läuft der Test in einem
/// Tool-Aufruf, der den Knopf drückt und dann sucht.
#[test]
fn grep_und_glob_brechen_bei_gesetztem_cancel_ab() {
    let dir = std::env::temp_dir().join(format!("agentkit_suche_cancel_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let run = agentkit::RunHandle::new();
    let ct = CodingTools::new(dir.to_str().unwrap(), false).with_run_handle(run.clone());
    ct.write_file("a.txt", "NADEL\n").unwrap();

    let cancel = new_cancel();
    let ergebnisse = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut reg = ToolRegistry::new();
    {
        let (ct, cancel, ergebnisse) = (ct.clone(), cancel.clone(), ergebnisse.clone());
        reg.add(
            "stopp_und_suche",
            "Test.",
            json!({"type": "object"}),
            move |_: Value| {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                let mut e = ergebnisse.lock().unwrap();
                e.push(ct.grep("NADEL", ".", "**/*", 100).unwrap());
                e.push(ct.glob_files("**/*", ".", 100).unwrap());
                Ok("ok".to_string())
            },
        );
    }
    let turns = vec![vec![Chunk::tool(0, "c1", "stopp_und_suche", "{}")]];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .run_handle(run)
        .build();
    let bus = EventBus::new();
    agent.run_on_bus("lauf", &bus, 0, Some(&cancel), "");

    let e = ergebnisse.lock().unwrap();
    assert_eq!(*e, vec!["ERROR: abgebrochen.", "ERROR: abgebrochen."]);
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Hintergrund-Sub-Agenten

/// FakeLlm mit einem Haken VOR jedem Stream (bekommt die Aufruf-Nummer, 0-basiert)
/// — damit lässt sich die Reihenfolge zwischen Orchestrator und
/// Hintergrund-Thread festnageln, statt auf Timing zu hoffen.
struct HookLlm {
    inner: FakeLlm,
    hook: Box<dyn Fn(usize) + Send + Sync>,
}

impl agentkit::llm::Llm for HookLlm {
    fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<agentkit::llm::Message, String> {
        self.inner.complete(m, t)
    }
    fn stream(
        &self,
        m: &[Value],
        t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        (self.hook)(self.inner.calls());
        self.inner.stream(m, t)
    }
}

/// Sub-Agent-LLM, das erst antwortet, wenn `gate` ein Signal bekommt (oder nach
/// 5 s — ein vergessenes Signal soll den Test scheitern lassen, nicht hängen).
fn gated_sub_llm(antwort: &str, gate: std::sync::mpsc::Receiver<()>) -> Arc<HookLlm> {
    let gate = std::sync::Mutex::new(gate);
    Arc::new(HookLlm {
        inner: FakeLlm::new(vec![vec![Chunk::text(antwort)]]),
        hook: Box::new(move |_| {
            let _ = gate
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5));
        }),
    })
}

/// Orchestrator mit `task`-Tool, dessen Sub-Agenten `sub_llm` benutzen.
fn orchestrator(
    name: &str,
    orch_llm: Arc<HookLlm>,
    sub_llm: Arc<HookLlm>,
    extra: impl FnOnce(&mut ToolRegistry),
) -> (Agent, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("agentkit_bg_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = agentkit::RunHandle::new();
    let mut reg = ToolRegistry::new();
    agentkit::add_task_tool(
        &mut reg,
        agentkit::TaskToolConfig {
            run: run.clone(),
            llm: sub_llm,
            coding: CodingTools::new(dir.to_str().unwrap(), false),
            roles: agentkit::builtin_roles(),
            mcp: Arc::new(agentkit::McpHub::empty()),
            dry_run: false,
            helper_ctx_budget: None,
        },
    );
    extra(&mut reg);
    let agent = Agent::builder(orch_llm)
        .tools(reg)
        .strategy(Strategy::Plain)
        .max_steps(10)
        .run_handle(run)
        .build();
    (agent, dir)
}

const BG_TASK: &str = r#"{"prompt":"erkunde","subagent_type":"explorer","run_in_background":true}"#;

/// Gibt der Verlauf, den das Modell in Aufruf `i` sah, eine User-Nachricht mit
/// `needle` her?
fn sah_user_nachricht(llm: &HookLlm, i: usize, needle: &str) -> bool {
    llm.inner.seen_messages.lock().unwrap()[i]
        .iter()
        .any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains(needle))
}

/// Der Kern des Mechanismus: Beendet das Modell seinen Zug, während ein
/// Hintergrund-Sub-Agent noch läuft, wartet der Lauf auf dessen Ergebnis, spielt es
/// als Nachricht ein und fragt das Modell erneut — statt die Zwischenmeldung als
/// finale Antwort auszugeben.
#[test]
fn hintergrund_ergebnis_kommt_nach_zugende_als_nachricht() {
    let (los, gate) = std::sync::mpsc::channel();
    let sub = gated_sub_llm("SUBERGEBNIS", gate);
    // Der Sub-Agent darf erst antworten, wenn der Orchestrator schon an seinem
    // zweiten Zug ist — sonst läge das Ergebnis vorher da und der Warte-Pfad
    // bliebe ungetestet.
    let los = std::sync::Mutex::new(los);
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::text("Ich warte auf den Explorer.")],
            vec![Chunk::text("Fertig, der Explorer meldet SUBERGEBNIS.")],
        ]),
        hook: Box::new(move |i| {
            if i == 1 {
                let _ = los.lock().unwrap().send(());
            }
        }),
    });
    let (mut agent, dir) = orchestrator("warten", orch.clone(), sub, |_| {});

    let out = agent.run("analysiere das Projekt");

    assert_eq!(out, "Fertig, der Explorer meldet SUBERGEBNIS.");
    assert_eq!(orch.inner.calls(), 3, "Zwischenmeldung als Ende gewertet");
    let start_meldung = orch.inner.seen_messages.lock().unwrap()[1].clone();
    assert!(start_meldung.iter().any(|m| m["role"] == "tool"
        && m["content"]
            .as_str()
            .unwrap()
            .contains("bg-1 (explorer) läuft im Hintergrund")));
    assert!(sah_user_nachricht(
        &orch,
        2,
        "[Hintergrund] Sub-Agent bg-1 (explorer) ist fertig"
    ));
    assert!(sah_user_nachricht(&orch, 2, "SUBERGEBNIS"));
    std::fs::remove_dir_all(&dir).ok();
}

/// Ist ein Hintergrund-Ergebnis schon da, während der Orchestrator noch mit
/// anderen Tools beschäftigt ist, kommt es an der nächsten Schrittgrenze an — ohne
/// dass der Orchestrator dafür seinen Zug beenden muss.
#[test]
fn hintergrund_ergebnis_kommt_an_der_schrittgrenze() {
    let (los, gate) = std::sync::mpsc::channel();
    let sub = gated_sub_llm("SUBERGEBNIS", gate);
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::tool(0, "t2", "eigene_arbeit", "{}")],
            vec![Chunk::text("fertig")],
        ]),
        hook: Box::new(|_| {}),
    });
    let los = std::sync::Mutex::new(los);
    let (mut agent, dir) = orchestrator("grenze", orch.clone(), sub, move |reg| {
        reg.add(
            "eigene_arbeit",
            "Test.",
            json!({"type": "object"}),
            move |_: Value| {
                // Den Sub-Agenten freigeben und ihm Zeit zum Abliefern lassen —
                // das Ergebnis muss VOR dem nächsten Schritt in der Mailbox liegen.
                let _ = los.lock().unwrap().send(());
                std::thread::sleep(std::time::Duration::from_millis(300));
                Ok("erledigt".to_string())
            },
        );
    });

    assert_eq!(agent.run("los"), "fertig");
    assert_eq!(orch.inner.calls(), 3);
    assert!(sah_user_nachricht(&orch, 2, "SUBERGEBNIS"));
    std::fs::remove_dir_all(&dir).ok();
}

/// Das Warten hängt am Stop-Knopf wie jeder andere Teil des Loops.
#[test]
fn warten_auf_hintergrund_ist_abbrechbar() {
    // Der Sender bleibt bis zum Testende liegen: der Sub-Agent antwortet nie
    // von selbst.
    let (_nie, gate) = std::sync::mpsc::channel();
    let sub = gated_sub_llm("zu spät", gate);
    let cancel = new_cancel();
    let stopp = cancel.clone();
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::text("Ich warte.")],
        ]),
        hook: Box::new(move |i| {
            if i == 1 {
                // Verzögert, damit der Stopp erst WÄHREND des Wartens greift und
                // nicht schon mitten im Stream.
                let stopp = stopp.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    stopp.store(true, std::sync::atomic::Ordering::Relaxed);
                });
            }
        }),
    });
    let (mut agent, dir) = orchestrator("abbruch", orch, sub, |_| {});

    let mut wo = String::new();
    let out = agent.run_with_events("los", Some(&cancel), |ev| {
        if let EventData::Cancelled { where_ } = ev.data {
            wo = where_;
        }
    });

    assert_eq!(out, "(abgebrochen)");
    assert!(
        wo.contains("Warten"),
        "abgebrochen an falscher Stelle: {wo}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Ohne `run_in_background` bleibt `task` synchron — bisherige Aufrufer merken nichts.
#[test]
fn task_ohne_hintergrund_bleibt_synchron() {
    let (los, gate) = std::sync::mpsc::channel();
    los.send(()).unwrap();
    let sub = gated_sub_llm("SOFORT", gate);
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![]),
        hook: Box::new(|_| {}),
    });
    let (agent, dir) = orchestrator("sync", orch, sub, |_| {});
    let out = agent
        .tools
        .call(
            "task",
            json!({"prompt":"erkunde","subagent_type":"explorer"}),
        )
        .unwrap();
    assert_eq!(out, "SOFORT");
    std::fs::remove_dir_all(&dir).ok();
}

/// Orchestrator-Lauf: schreiben, grün prüfen, an `rolle` delegieren, abschließen
/// wollen — und für den Fall, dass der Abschluss verweigert wird, noch einmal
/// prüfen. Gibt die Antwort und die Zahl der Modell-Aufrufe zurück.
fn pruefen_delegieren_abschliessen(name: &str, rolle: &str) -> (String, usize) {
    let (los, gate) = std::sync::mpsc::channel();
    los.send(()).unwrap();
    let sub = gated_sub_llm("Bericht", gate);
    let delegation = format!(r#"{{"prompt":"sieh nach","subagent_type":"{rolle}"}}"#);
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "write_file", r#"{"path":"a.txt"}"#)],
            vec![Chunk::tool(0, "c2", "run_shell", r#"{"command":"pytest"}"#)],
            vec![Chunk::tool(0, "c3", "task", &delegation)],
            vec![Chunk::text("Fertig.")],
            vec![Chunk::tool(0, "c4", "run_shell", r#"{"command":"pytest"}"#)],
            vec![Chunk::text("Fertig nach erneutem Check.")],
        ]),
        hook: Box::new(|_| {}),
    });
    let (mut agent, dir) = orchestrator(name, orch.clone(), sub, |reg| {
        for (tool, ergebnis) in [("write_file", "geschrieben"), ("run_shell", "Tests grün")] {
            reg.add(
                tool,
                "Attrappe.",
                json!({"type":"object","properties":{}}),
                move |_| Ok(ergebnis.to_string()),
            );
        }
    });
    agent.verify_before_final = true;
    let antwort = agent.run("ändere a.txt");
    std::fs::remove_dir_all(&dir).ok();
    (antwort, orch.inner.calls())
}

/// Eine Delegation an eine LESENDE Rolle nach grünem Check lässt den Abschluss
/// zu. Vorher setzte jeder `task`-Aufruf die Prüfpflicht neu — und weil der
/// Prompt vor dem Abschluss immer einen Reviewer verlangt, kam der Einwurf in
/// jedem Lauf, der sich daran hielt, und der Agent wiederholte seine Arbeit.
#[test]
fn lesende_delegation_setzt_die_pruefpflicht_nicht_neu() {
    for rolle in ["reviewer", "explorer", "tester"] {
        let (antwort, aufrufe) = pruefen_delegieren_abschliessen(&format!("lesend_{rolle}"), rolle);
        assert_eq!(antwort, "Fertig.", "Rolle {rolle}");
        assert_eq!(aufrufe, 4, "kein Einwurf nach {rolle}");
    }
}

/// Zählt, wie oft der Verify-Einwurf im Verlauf steht.
fn verify_einwuerfe(agent: &Agent) -> usize {
    agent
        .memory
        .messages
        .iter()
        .filter(|m| m["role"] == "user" && m["content"] == agentkit::agent::VERIFY_NUDGE)
        .count()
}

/// Der grüne Testlauf eines Sub-Agenten löst die Prüfpflicht des Orchestrators
/// ein: Der Prompt schickt Testläufe an den `tester`, und der prüft denselben
/// Workspace. Vorher zählte nur ein eigener `run_shell` — wer delegierte, wie
/// verlangt, bekam den Einwurf.
#[test]
fn gruener_testlauf_des_testers_loest_die_pruefpflicht_ein() {
    let sub = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(
                0,
                "s1",
                "run_shell",
                r#"{"command":"echo pytest -q ok"}"#,
            )],
            vec![Chunk::text("1 passed")],
        ]),
        hook: Box::new(|_| {}),
    });
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "write_file", r#"{"path":"a.txt"}"#)],
            vec![Chunk::tool(
                0,
                "c2",
                "task",
                r#"{"prompt":"lass die Tests laufen","subagent_type":"tester"}"#,
            )],
            vec![Chunk::text("Fertig.")],
        ]),
        hook: Box::new(|_| {}),
    });
    let (mut agent, dir) = orchestrator("tester_gruen", orch, sub, |reg| {
        reg.add(
            "write_file",
            "Attrappe.",
            json!({"type":"object","properties":{}}),
            |_| Ok("geschrieben".to_string()),
        );
    });
    agent.verify_before_final = true;
    assert_eq!(agent.run("ändere a.txt"), "Fertig.");
    assert_eq!(verify_einwuerfe(&agent), 0);
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein grüner Lauf, den die Testrunner-Liste nicht kennt (das eigene
/// Prüfskript), kostet EINEN Einwurf — nicht drei. Die Wiederholung ist für
/// den Fall da, dass der Check noch rot ist oder gar keiner lief.
#[test]
fn einwurf_wiederholt_sich_nicht_nach_gruenem_lauf() {
    let turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", r#"{"path":"a.txt"}"#)],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            r#"{"command":"python3 mein_check.py"}"#,
        )],
        vec![Chunk::text("Fertig.")],
        vec![Chunk::text(
            "Fertig, mein Check lief vorher rot und jetzt grün.",
        )],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(
        agent.run("ändere a.txt"),
        "Fertig, mein Check lief vorher rot und jetzt grün."
    );
    assert_eq!(verify_einwuerfe(&agent), 1);
}

/// Die Gegenprobe dazu: Ohne jeden Lauf nach der Änderung kommt der Einwurf
/// weiterhin bis zur Obergrenze.
#[test]
fn einwurf_wiederholt_sich_ohne_jeden_lauf() {
    let mut turns = vec![vec![Chunk::tool(
        0,
        "c1",
        "write_file",
        r#"{"path":"a.txt"}"#,
    )]];
    for _ in 0..=agentkit::agent::MAX_VERIFY_NUDGES {
        turns.push(vec![Chunk::text("Fertig.")]);
    }
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    agent.run("ändere a.txt");
    assert_eq!(
        verify_einwuerfe(&agent),
        agentkit::agent::MAX_VERIFY_NUDGES as usize
    );
}

/// `edit_file` setzt die Prüfpflicht genauso wie `write_file`.
#[test]
fn edit_file_setzt_die_pruefpflicht() {
    let mut reg = verify_registry();
    reg.add(
        "edit_file",
        "Ändert eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        |_| Ok("geändert".to_string()),
    );
    let turns = vec![
        vec![Chunk::tool(0, "c1", "edit_file", r#"{"path":"a.txt"}"#)],
        vec![Chunk::text("Fertig.")],
        vec![Chunk::tool(0, "c2", "run_shell", r#"{"command":"pytest"}"#)],
        vec![Chunk::text("Fertig nach Check.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Fertig nach Check.");
    assert_eq!(verify_einwuerfe(&agent), 1);
}

/// Ein Schreibaufruf mit kaputten Argumenten wird nicht ausgeführt und zählt
/// deshalb nicht als Änderung: keine Prüfpflicht, dafür der Einwurf für einen
/// Abschluss ganz ohne Änderung.
#[test]
fn nicht_ausgefuehrter_schreibaufruf_zaehlt_nicht() {
    let turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", r#"{"path": "#)],
        vec![Chunk::text("Fertig.")],
        vec![Chunk::text("Nichts geändert.")],
    ];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(verify_registry())
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Nichts geändert.");
    assert_eq!(verify_einwuerfe(&agent), 0);
    let keine_aenderung = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["content"] == agentkit::agent::KEINE_AENDERUNG_NUDGE)
        .count();
    assert_eq!(keine_aenderung, 1);
}

/// Ein stummer Lauf (Exit 0 ohne jede Ausgabe) gilt nicht als grün: der
/// Einwurf wiederholt sich bis zur Obergrenze — anders als nach einem grünen
/// Lauf mit Ausgabe (`einwurf_wiederholt_sich_nicht_nach_gruenem_lauf`).
#[test]
fn stummer_lauf_bremst_die_wiederholung_nicht() {
    let mut reg = ToolRegistry::new();
    reg.add(
        "write_file",
        "Schreibt eine Datei.",
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        |_| Ok("geschrieben".to_string()),
    );
    reg.add(
        "run_shell",
        "Führt einen Befehl aus.",
        json!({"type":"object","properties":{"command":{"type":"string"}}}),
        |_| {
            Ok(format!(
                "exit=0\n--- STDOUT ---\n\n--- STDERR ---\n{}",
                agentkit::coding::STUMM_HINWEIS
            ))
        },
    );
    let mut turns = vec![
        vec![Chunk::tool(0, "c1", "write_file", r#"{"path":"a.txt"}"#)],
        vec![Chunk::tool(
            0,
            "c2",
            "run_shell",
            r#"{"command":"python3 mein_check.py"}"#,
        )],
    ];
    for _ in 0..=agentkit::agent::MAX_VERIFY_NUDGES {
        turns.push(vec![Chunk::text("Fertig.")]);
    }
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(turns)))
        .tools(reg)
        .strategy(Strategy::Plain)
        .verify_before_final(true)
        .build();
    assert_eq!(agent.run("ändere a.txt"), "Fertig.");
    assert_eq!(
        verify_einwuerfe(&agent),
        agentkit::agent::MAX_VERIFY_NUDGES as usize
    );
}

/// Die Gegenprobe: Eine Rolle MIT Schreibzugriff kann den geprüften Stand
/// verändert haben — nach ihr verlangt der Abschluss einen neuen Check.
#[test]
fn schreibende_delegation_setzt_die_pruefpflicht_neu() {
    let (antwort, aufrufe) = pruefen_delegieren_abschliessen("schreibend", "general");
    assert_eq!(antwort, "Fertig nach erneutem Check.");
    assert_eq!(aufrufe, 6, "ein Einwurf, dann Check und Abschluss");
}

/// Das Einspielen ist im Ereignisstrom sichtbar: ein `background_result` mit ID,
/// Rolle und Ergebnis, unter der `source` des ORCHESTRATORS — nicht des
/// Sub-Agenten, denn eingespielt wird in dessen Verlauf.
#[test]
fn hintergrund_ergebnis_erscheint_als_ereignis() {
    let (los, gate) = std::sync::mpsc::channel();
    let sub = gated_sub_llm("SUBERGEBNIS", gate);
    let los = std::sync::Mutex::new(los);
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::text("Ich warte.")],
            vec![Chunk::text("fertig")],
        ]),
        hook: Box::new(move |i| {
            if i == 1 {
                let _ = los.lock().unwrap().send(());
            }
        }),
    });
    let (mut agent, dir) = orchestrator("ereignis", orch, sub, |_| {});

    let bus = EventBus::new();
    let rx = bus.subscribe();
    assert_eq!(agent.run_on_bus("los", &bus, 7, None, "lead"), "fertig");
    drop(bus);
    agent.run_handle().release();

    let ereignisse: Vec<AgentEvent> = rx
        .try_iter()
        .filter(|e| e.etype == agentkit::BACKGROUND_RESULT)
        .collect();
    assert_eq!(ereignisse.len(), 1, "genau ein Einspielen");
    assert_eq!(ereignisse[0].source, "lead");
    assert_eq!(ereignisse[0].task_id, 7);
    assert_eq!(
        ereignisse[0].data,
        EventData::BackgroundResult {
            id: "bg-1".into(),
            kind: "explorer".into(),
            result: "SUBERGEBNIS".into(),
        }
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Codex-Fund zu #51: Endet der Zug im LETZTEN erlaubten Schritt, während noch
/// ein Hintergrund-Sub-Agent läuft, ist die Zwischenmeldung keine Antwort. Der
/// Lauf meldet das erschöpfte Budget (Sentinel), und der Sub-Agent wird
/// angehalten, statt nach dem gemeldeten Ende weiter im Workspace zu arbeiten.
#[test]
fn hintergrund_offen_am_budgetende_ist_max_steps() {
    let (los, gate) = std::sync::mpsc::channel();
    // Der Sub-Agent will erst ein Tool aufrufen und dann antworten — kommt er
    // nach dem Stopp an seinen zweiten Modell-Aufruf, wurde er nicht angehalten.
    let gate = std::sync::Mutex::new(gate);
    let sub = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "s1", "list_files", "{}")],
            vec![Chunk::text("weitergearbeitet")],
        ]),
        hook: Box::new(move |i| {
            if i == 0 {
                let _ = gate
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5));
            }
        }),
    });
    let orch = Arc::new(HookLlm {
        inner: FakeLlm::new(vec![
            vec![Chunk::tool(0, "t1", "task", BG_TASK)],
            vec![Chunk::text("Ich warte auf den Explorer.")],
        ]),
        hook: Box::new(|_| {}),
    });
    let (mut agent, dir) = orchestrator("budget", orch, sub.clone(), |_| {});
    agent.max_steps = 2;

    assert_eq!(agent.run("los"), "(max_steps erreicht)");

    // Erst jetzt darf der Sub-Agent loslegen — der Stopp liegt schon an. Ob er
    // davor noch seinen ersten Modell-Aufruf begonnen hat, ist Thread-Timing;
    // seinen ZWEITEN darf er in keinem Fall erreichen.
    let _ = los.send(());
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        sub.inner.calls() < 2,
        "Sub-Agent lief nach dem Laufende weiter"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------- Abbruch, Sitzungsdatei, Retry

/// Jede Assistant-Nachricht mit `tool_calls` wird von genau deren
/// `tool`-Ergebnissen gefolgt — die Bedingung, an der OpenAI und Anthropic
/// einen Verlauf sonst mit HTTP 400 ablehnen.
fn assert_tool_calls_gepaart(messages: &[Value]) {
    for (i, m) in messages.iter().enumerate() {
        let Some(calls) = m.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        assert!(!calls.is_empty(), "leere tool_calls-Liste in Nachricht {i}");
        for (k, tc) in calls.iter().enumerate() {
            let antwort = messages.get(i + 1 + k);
            assert!(
                antwort.is_some_and(|a| a["role"] == "tool" && a["tool_call_id"] == tc["id"]),
                "Tool-Aufruf {} ohne Ergebnis: {messages:#?}",
                tc["id"]
            );
        }
    }
}

/// Bricht im ersten Turn MITTEN in den Argumenten des zweiten Tool-Aufrufs ab.
struct AbbruchImStreamLlm {
    cancel: agentkit::Cancel,
    inner: FakeLlm,
}

impl agentkit::Llm for AbbruchImStreamLlm {
    fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        self.inner.complete(m, t)
    }

    fn stream(
        &self,
        m: &[Value],
        t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        if self.inner.calls() > 0 {
            return self.inner.stream(m, t);
        }
        let _ = self.inner.stream(m, t); // zählt den Turn, merkt sich die Anfrage
        let cancel = self.cancel.clone();
        let mut chunks = vec![
            Chunk::text("Ich lege los."),
            Chunk::tool(0, "c1", "add", r#"{"a":2,"b":3}"#),
            Chunk::tool(1, "c2", "add", r#"{"a":"#),
            Chunk::tool(1, "c2", "add", "4}"),
        ]
        .into_iter();
        let mut geliefert = 0;
        Ok(Box::new(std::iter::from_fn(move || {
            geliefert += 1;
            if geliefert == 4 {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            chunks.next().map(Ok)
        })))
    }
}

/// Issue #17: Ein Abbruch, während das Modell Tool-Argumente streamt, ließ eine
/// Assistant-Nachricht mit `tool_calls` ohne `tool`-Ergebnisse im Verlauf. Die
/// nächste Anfrage derselben Sitzung scheiterte daran mit HTTP 400 — und über
/// `--session` blieb der Zustand gespeichert.
#[test]
fn abbruch_im_stream_hinterlaesst_keine_offenen_tool_aufrufe() {
    let cancel = new_cancel();
    let llm = Arc::new(AbbruchImStreamLlm {
        cancel: cancel.clone(),
        inner: FakeLlm::new(vec![vec![], vec![Chunk::text("weiter")]]),
    });
    let mut reg = ToolRegistry::new();
    reg.add("add", "Addiert.", json!({"type": "object"}), |_| {
        Ok("darf nicht laufen".to_string())
    });
    let mut agent = Agent::builder(llm.clone()).tools(reg).build();

    assert_eq!(
        agent.run_cb("erste", Some(&cancel), |_| {}),
        "(abgebrochen)"
    );
    let antwort = &agent.memory.messages[2];
    // Der bereits gestreamte Text bleibt …
    assert_eq!(antwort["content"], "Ich lege los.");
    // … der halbe Aufruf c2 fällt weg, der vollständige c1 bleibt und bekommt
    // ein Platzhalter-Ergebnis statt einer Ausführung.
    let calls = antwort["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], "c1");
    assert_eq!(
        agent.memory.messages[3]["content"],
        "(abgebrochen — kein Ergebnis geliefert)"
    );

    // Die Sitzung geht weiter: der nächste Request ist für den Provider gültig.
    cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(agent.run_cb("zweite", Some(&cancel), |_| {}), "weiter");
    let seen = llm.inner.seen_messages.lock().unwrap();
    assert_tool_calls_gepaart(seen.last().unwrap());
}

/// Abbruch an der Schrittgrenze: Das Tool aus Schritt 1 drückt selbst den
/// Stop-Knopf, der Loop hält vor Schritt 2 an. Ereignistext und Rückgabe sind
/// Vertrag (agentkit-swarm und -work werten den Sentinel aus).
#[test]
fn abbruch_vor_schritt_n_ereignisfolge() {
    let cancel = new_cancel();
    let stopp = cancel.clone();
    let mut reg = ToolRegistry::new();
    reg.add("stopp", "Hält an.", json!({"type": "object"}), move |_| {
        stopp.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok("angehalten".to_string())
    });
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "s1", "stopp", "{}")],
        vec![Chunk::text("darf nicht kommen")],
    ]));
    let mut agent = Agent::builder(llm.clone())
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();
    let bus = EventBus::new();
    let rx = bus.subscribe();

    assert_eq!(
        agent.run_on_bus("los", &bus, -1, Some(&cancel), ""),
        "(abgebrochen)"
    );
    assert_eq!(
        kurzfolge(&rx, -1, ""),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            "tool_call [s1] stopp {}",
            "tool_result [s1] stopp angehalten",
            "cancelled vor Schritt 2",
            "context_snapshot step=ende von=1 gesamt=3",
            "done",
        ]
    );
    assert_eq!(llm.calls(), 1);
}

/// Abbruch mitten im Stream: der Text bleibt, der halbe Aufruf fällt weg, der
/// vollständige bekommt ein Platzhalter-Ergebnis — die Nachrichtenfolge exakt.
/// `tool_call`-Ereignisse gibt es keine: kein Aufruf wurde ausgeführt.
#[test]
fn abbruch_mitten_im_stream_ereignisfolge_und_verlauf() {
    let cancel = new_cancel();
    let llm = Arc::new(AbbruchImStreamLlm {
        cancel: cancel.clone(),
        inner: FakeLlm::new(vec![vec![]]),
    });
    let mut reg = ToolRegistry::new();
    reg.add("add", "Addiert.", json!({"type": "object"}), |_| {
        Ok("darf nicht laufen".to_string())
    });
    let mut agent = Agent::builder(llm)
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();
    let bus = EventBus::new();
    let rx = bus.subscribe();

    assert_eq!(
        agent.run_on_bus("erste", &bus, -1, Some(&cancel), ""),
        "(abgebrochen)"
    );
    assert_eq!(
        kurzfolge(&rx, -1, ""),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            "text_delta Ich lege los.",
            "cancelled mitten im Stream",
            "context_snapshot step=ende von=1 gesamt=3",
            "done",
        ]
    );
    assert_eq!(
        Value::Array(agent.memory.messages.clone()),
        json!([
            {"role": "user", "content": "erste"},
            {"role": "assistant", "content": "Ich lege los.", "tool_calls": [
                {"id": "c1", "type": "function",
                 "function": {"name": "add", "arguments": "{\"a\":2,\"b\":3}"}}
            ]},
            {"role": "tool", "tool_call_id": "c1",
             "content": "(abgebrochen — kein Ergebnis geliefert)"},
        ])
    );
}

/// Ein LLM, dessen Verbindungsaufbau scheitert und das dabei selbst den
/// Stop-Knopf drückt — so liegt der Abbruch sicher VOR dem Backoff.
struct FehlerMitStoppLlm {
    cancel: agentkit::Cancel,
    calls: std::sync::atomic::AtomicUsize,
}

impl agentkit::Llm for FehlerMitStoppLlm {
    fn complete(&self, _m: &[Value], _t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        unreachable!("keine Kompaktierung in diesem Test")
    }

    fn stream(
        &self,
        _m: &[Value],
        _t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        Err("HTTP 503: überlastet".to_string())
    }
}

/// Ist-Verhalten: Ein Abbruch während des Backoffs nach einem gescheiterten
/// Verbindungsaufbau endet als Fehler — `"(keine Antwort)"` mit ERROR und OHNE
/// `cancelled`. Kein weiterer Versuch.
#[test]
fn abbruch_im_backoff_des_verbindungsaufbaus_endet_als_fehler() {
    let cancel = new_cancel();
    let llm = Arc::new(FehlerMitStoppLlm {
        cancel: cancel.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    // Ein langer Backoff: würde der Abbruch ignoriert, hinge der Test spürbar.
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .retry_backoff_ms(5_000)
        .build();
    let bus = EventBus::new();
    let rx = bus.subscribe();

    assert_eq!(
        agent.run_on_bus("los", &bus, -1, Some(&cancel), ""),
        "(keine Antwort)"
    );
    assert_eq!(
        kurzfolge(&rx, -1, ""),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            "error [] - HTTP 503: überlastet",
            "context_snapshot step=ende von=1 gesamt=1",
            "done",
        ]
    );
    assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Ein Stream, der nach einem Textstück abreißt und beim Verwerfen den
/// Stop-Knopf drückt — der Abbruch fällt damit genau in den Backoff vor dem
/// Wiederholen des Abrisses.
struct AbrissMitStopp {
    cancel: agentkit::Cancel,
    chunks: std::vec::IntoIter<Result<Chunk, String>>,
}

impl Iterator for AbrissMitStopp {
    type Item = Result<Chunk, String>;
    fn next(&mut self) -> Option<Self::Item> {
        self.chunks.next()
    }
}

impl Drop for AbrissMitStopp {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

struct AbrissMitStoppLlm {
    cancel: agentkit::Cancel,
    calls: std::sync::atomic::AtomicUsize,
}

impl agentkit::Llm for AbrissMitStoppLlm {
    fn complete(&self, _m: &[Value], _t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        unreachable!("keine Kompaktierung in diesem Test")
    }

    fn stream(
        &self,
        _m: &[Value],
        _t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::new(AbrissMitStopp {
            cancel: self.cancel.clone(),
            chunks: vec![
                Ok(Chunk::text("halb")),
                Err("Stream-Lesefehler: connection reset".to_string()),
            ]
            .into_iter(),
        }))
    }
}

/// Ist-Verhalten: Ein Abbruch während des Backoffs nach einem Abriss MITTEN im
/// Stream endet ebenfalls als Fehler — `"(keine Antwort)"`, ERROR, kein
/// `cancelled`; der schon gestreamte Text bleibt im Verlauf.
#[test]
fn abbruch_im_backoff_nach_stream_abriss_endet_als_fehler() {
    let cancel = new_cancel();
    let llm = Arc::new(AbrissMitStoppLlm {
        cancel: cancel.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .retry_backoff_ms(5_000)
        .build();
    let bus = EventBus::new();
    let rx = bus.subscribe();

    assert_eq!(
        agent.run_on_bus("los", &bus, -1, Some(&cancel), ""),
        "(keine Antwort)"
    );
    assert_eq!(
        kurzfolge(&rx, -1, ""),
        [
            "step 1",
            "context_snapshot step=1 von=0 gesamt=1",
            "text_delta halb",
            "error [] - Stream-Lesefehler: connection reset",
            "context_snapshot step=ende von=1 gesamt=2",
            "done",
        ]
    );
    assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        Value::Array(agent.memory.messages.clone()),
        json!([
            {"role": "user", "content": "los"},
            {"role": "assistant", "content": "halb"},
        ])
    );
}

/// Eine Sitzungsdatei, die ein früherer Abbruch kaputt gespeichert hat, wird
/// beim Laden geheilt: halbe Aufrufe weg, vollständige mit Platzhalter, schon
/// beantwortete unverändert — und der Text der Antwort bleibt.
#[test]
fn session_load_heilt_offene_tool_aufrufe() {
    let pfad = std::env::temp_dir().join(format!("agentkit_heal_{}.json", std::process::id()));
    let call = |id: &str, args: &str| json!({"id": id, "type": "function", "function": {"name": "add", "arguments": args}});
    let kaputt = json!([
        {"role": "user", "content": "erste"},
        {"role": "assistant", "content": "", "tool_calls": [call("a", "{}"), call("b", "{}")]},
        {"role": "tool", "tool_call_id": "a", "content": "5"},
        {"role": "user", "content": "zweite"},
        {"role": "assistant", "content": "Moment.", "tool_calls": [call("c", "{\"a\":")]},
        {"role": "user", "content": "dritte"},
    ]);
    std::fs::write(&pfad, kaputt.to_string()).unwrap();

    let mem = ShortTermMemory::load(pfad.to_str().unwrap()).unwrap();
    std::fs::remove_file(&pfad).ok();

    assert_tool_calls_gepaart(&mem.messages);
    assert_eq!(mem.messages.len(), 7);
    assert_eq!(mem.messages[2]["content"], "5");
    assert_eq!(mem.messages[3]["tool_call_id"], "b");
    assert_eq!(
        mem.messages[3]["content"],
        "(abgebrochen — kein Ergebnis geliefert)"
    );
    assert_eq!(mem.messages[5]["content"], "Moment.");
    assert!(mem.messages[5].get("tool_calls").is_none());
}

/// `save` ersetzt die Datei in einem Schritt (Temp-Datei + `rename`): es bleibt
/// keine Temp-Datei liegen, und die Rechte der bestehenden Datei überleben.
#[test]
fn session_save_schreibt_atomar_und_behaelt_rechte() {
    let dir = std::env::temp_dir().join(format!("agentkit_atomar_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pfad = dir.join("session.json");
    std::fs::write(&pfad, "[]").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pfad, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut mem = ShortTermMemory::new(None);
    mem.add_user("hallo");
    mem.save(pfad.to_str().unwrap()).unwrap();

    let namen: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(namen, ["session.json"], "Temp-Datei blieb liegen");
    let geladen = ShortTermMemory::load(pfad.to_str().unwrap()).unwrap();
    assert_eq!(geladen.messages[0]["content"], "hallo");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&pfad).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "Dateirechte wurden aufgeweicht");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Ein endgültiger HTTP-Fehler (falscher Key, unbekanntes Modell, zu großer
/// Kontext) ist beim nächsten Versuch derselbe — er wird nicht dreimal
/// wiederholt. 429/5xx/Netzfehler decken die Tests oben weiter ab.
#[test]
fn endgueltiger_http_fehler_wird_nicht_wiederholt() {
    let llm = Arc::new(RateLimitedLlm {
        error: "HTTP 401: invalid api key".to_string(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut agent = Agent::builder(llm.clone()).retry_backoff_ms(0).build();
    let mut fehler = String::new();
    let out = agent.run_cb("hi", None, |ev| {
        if let EventData::Error { error, .. } = ev.data {
            fehler = error;
        }
    });
    assert_eq!(out, "(keine Antwort)");
    assert_eq!(fehler, "HTTP 401: invalid api key");
    assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Acht Schritte mit je einem großen Tool-Ergebnis bei knappem Budget.
fn lauf_mit_grossen_ergebnissen(llm: Arc<dyn agentkit::Llm>) -> Agent {
    let mut reg = ToolRegistry::new();
    reg.add("big", "Viel Text.", json!({"type": "object"}), |_| {
        Ok("x".repeat(16_000))
    });
    let mut agent = Agent::builder(llm)
        .tools(reg)
        .token_budget(8000)
        .max_steps(20)
        .retry_backoff_ms(0)
        .build();
    assert_eq!(agent.run("los"), "fertig");
    agent
}

fn acht_tool_turns() -> Vec<Vec<Chunk>> {
    let mut turns: Vec<Vec<Chunk>> = (0..8)
        .map(|i| vec![Chunk::tool(0, &format!("t{i}"), "big", "{}")])
        .collect();
    turns.push(vec![Chunk::text("fertig")]);
    turns
}

/// Liegen schon die behaltenen Nachrichten über dem Budget, kompaktierte der
/// Loop in JEDEM Schritt (7 Zusammenfassungs-Calls in 9 Schritten). Nach einer
/// Kompaktierung muss der Verlauf erst wieder deutlich wachsen.
#[test]
fn kompaktierung_laeuft_nicht_in_jedem_schritt() {
    let llm = Arc::new(FakeLlm::new(acht_tool_turns()));
    let agent = lauf_mit_grossen_ergebnissen(llm.clone());
    assert_eq!(llm.calls(), 9);
    assert_eq!(llm.complete_calls(), 2);
    assert_tool_calls_gepaart(&agent.memory.messages);
}

/// Scheitert der Zusammenfassungs-Call, wird er nicht in jedem Folgeschritt
/// erneut versucht — und der Verlauf bleibt vollständig.
#[test]
fn gescheiterte_kompaktierung_wird_nicht_jeden_schritt_wiederholt() {
    struct OhneZusammenfassung {
        inner: FakeLlm,
        versuche: std::sync::atomic::AtomicUsize,
    }
    impl agentkit::Llm for OhneZusammenfassung {
        fn complete(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::Message, String> {
            self.versuche
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("HTTP 429 (Rate-Limit)".to_string())
        }
        fn stream(
            &self,
            m: &[Value],
            t: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            self.inner.stream(m, t)
        }
    }
    let llm = Arc::new(OhneZusammenfassung {
        inner: FakeLlm::new(acht_tool_turns()),
        versuche: std::sync::atomic::AtomicUsize::new(0),
    });
    let agent = lauf_mit_grossen_ergebnissen(llm.clone());
    // system + Auftrag + 8 × (Aufruf, Ergebnis) + Wiederholungs-Einwurf +
    // finale Antwort.
    assert_eq!(agent.memory.messages.len(), 20);
    assert_eq!(llm.versuche.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// Schneidet der Inhaltsfilter des Anbieters die Antwort ab, endet der Lauf als
/// API-Fehler (Exit 2) mit klarer Meldung statt mit einer halben Antwort und
/// Exit 0. Wiederholt wird nicht — der Filter schlüge wieder zu —, und der
/// schon gestreamte Text bleibt im Verlauf.
#[test]
fn inhaltsfilter_endet_als_fehler_und_behaelt_den_text() {
    struct GefiltertLlm {
        calls: std::sync::atomic::AtomicUsize,
    }
    impl agentkit::Llm for GefiltertLlm {
        fn complete(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::Message, String> {
            unreachable!()
        }
        fn stream(
            &self,
            _m: &[Value],
            _t: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Genau die Meldung, die `llm.rs` bei `finish_reason: "content_filter"`
            // liefert (dort gepinnt in `content_filter_ist_kein_regulaeres_ende`).
            Ok(Box::new(
                vec![
                    Ok(Chunk::text("Der Anfang der Antwort")),
                    Err(
                        "Der Inhaltsfilter des Anbieters hat die Antwort abgeschnitten \
                         (content_filter) — sie ist unvollständig."
                            .to_string(),
                    ),
                ]
                .into_iter(),
            ))
        }
    }
    let llm = Arc::new(GefiltertLlm {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .build();
    let mut fehler = Vec::new();
    let out = agent.run_cb("los", None, |ev| {
        if let EventData::Error { error, .. } = ev.data {
            fehler.push(error);
        }
    });

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(
        agentkit::cli::classify_outcome(&out, false),
        Some(agentkit::cli::ExitCode::ApiError)
    );
    assert_eq!(llm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(fehler.len() == 1 && fehler[0].contains("Inhaltsfilter"));
    let letzte = agent.memory.messages.last().unwrap();
    assert_eq!(letzte["role"], "assistant");
    assert_eq!(letzte["content"], "Der Anfang der Antwort");
}

/// `plan_execute` zusammen mit `--verify`: Plan, Reflexion und Abschluss sind
/// Phasen, die nur antworten. Vorher bekam jede den „keine Datei geändert"-
/// Einwurf, die zweite Antwort begann nicht mehr mit dem Urteil, und ein
/// `NACHARBEIT` zählte still als ERLEDIGT. Die Schritt-Läufe behalten ihn.
#[test]
fn plan_execute_mit_verify_wertet_nacharbeit_aus() {
    let turns = vec![
        vec![Chunk::text(r#"["Schritt A"]"#)],
        // Schritt-Lauf: hier greift der Einwurf weiterhin (ein Turn mehr).
        vec![Chunk::text("getan")],
        vec![Chunk::text("getan, ohne Datei-Änderung")],
        vec![Chunk::text("NACHARBEIT: der Test fehlt")],
        vec![Chunk::text("nachgearbeitet")],
        vec![Chunk::text("nachgearbeitet, ohne Datei-Änderung")],
        vec![Chunk::text("Gesamtergebnis")],
    ];
    let llm = Arc::new(FakeLlm::new(turns));
    let mut agent = Agent::builder(llm.clone())
        .verify_before_final(true)
        .retry_backoff_ms(0)
        .build();
    let bus = EventBus::new();
    let q = bus.subscribe();
    let final_ = run_with_strategy(
        &mut agent,
        "Mach A.",
        &bus,
        1,
        None,
        &RunStrategy::PlanExecute(PlanExecuteParams::default()),
    );

    assert_eq!(final_, "Gesamtergebnis");
    assert_eq!(llm.calls(), 7);
    let seen = alle_events(&q);
    assert!(
        seen.iter().any(|e| e.source == "nacharbeit 1/1"),
        "NACHARBEIT wurde als ERLEDIGT gewertet"
    );
    let einwuerfe = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["content"] == agentkit::agent::KEINE_AENDERUNG_NUDGE)
        .count();
    assert_eq!(einwuerfe, 2, "Einwurf nur in Schritt- und Nacharbeits-Lauf");
    assert!(agent.verify_before_final, "Schalter nicht zurückgestellt");
}

/// Die Naht für Frontends (`TurnContext`): ihr Text steht vor dem Auftrag des
/// Nutzers, einmal je Auftrag — und ohne sie bleibt der Auftrag, wie er ist.
#[test]
fn turn_context_steht_vor_dem_auftrag_des_nutzers() {
    use agentkit::{run_with_strategy, Llm, RunStrategy};

    let user_messages = |agent: &Agent| -> Vec<String> {
        agent
            .memory
            .messages
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let llm = || Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]])) as Arc<dyn Llm>;
    let strategy = RunStrategy::Direct(Strategy::Plain);

    let mut ohne = Agent::new(llm(), ToolRegistry::new());
    run_with_strategy(&mut ohne, "Frage", &EventBus::new(), 0, None, &strategy);
    assert_eq!(user_messages(&ohne), vec!["Frage"]);

    let mut mit = Agent::new(llm(), ToolRegistry::new());
    mit.turn_context = Some(Arc::new(|task: &str| {
        (task == "Frage").then(|| "<wissen/>".to_string())
    }));
    run_with_strategy(&mut mit, "Frage", &EventBus::new(), 0, None, &strategy);
    assert_eq!(user_messages(&mit), vec!["<wissen/>\n\nFrage"]);
}

// ---------------------------------------------------------------- Modus PLAN

/// Im Modus PLAN sieht das Modell nur ausdrücklich lesende Werkzeuge: ein
/// Lese-Tool läuft, ein schreibendes ist für den Lauf schlicht nicht da (und
/// wird hinterher wieder angeboten). Der Plan kommt als PLANNING-Event und als
/// Rückgabe, die die Frontends zur Freigabe vorlegen.
#[test]
fn planning_modus_nur_lesende_werkzeuge_und_freigabefaehiger_plan() {
    use agentkit::{is_plan, PlanningParams, ToolEffect};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let gelesen = Arc::new(AtomicUsize::new(0));
    let geschrieben = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    let g = gelesen.clone();
    reg.add("lies", "Liest.", json!({"type":"object"}), move |_| {
        g.fetch_add(1, Ordering::SeqCst);
        Ok("Inhalt".to_string())
    });
    reg.declare("lies", ToolEffect::ReadOnly);
    let w = geschrieben.clone();
    reg.add(
        "schreib",
        "Schreibt.",
        json!({"type":"object"}),
        move |_| {
            w.fetch_add(1, Ordering::SeqCst);
            Ok("geschrieben".to_string())
        },
    );
    reg.declare("schreib", ToolEffect::Destructive);
    // Undeklariert: zählt NICHT als lesend, auch wenn der Name harmlos klingt.
    reg.add("zeig", "Zeigt.", json!({"type":"object"}), |_| {
        Ok("x".into())
    });

    let plan_json = r#"{"approach":"Nur den Parser ändern.","constraints":[],"rules":[],
        "steps":[{"id":"a","step":"Parser lesen","depends_on":[]},
                 {"id":"b","step":"Parser ändern","depends_on":["a"]}]}"#;
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "c1", "lies", "{}"),
            Chunk::tool(1, "c2", "schreib", "{}"),
            Chunk::tool(2, "c3", "zeig", "{}"),
        ],
        vec![Chunk::text(plan_json)],
    ]));
    let mut agent = Agent::builder(llm.clone())
        .tools(reg)
        .strategy(Strategy::Plain)
        .build();
    let bus = EventBus::new();
    let q = bus.subscribe();
    let antwort = run_with_strategy(
        &mut agent,
        "Ändere den Parser.",
        &bus,
        1,
        None,
        &RunStrategy::Planning(PlanningParams::default()),
    );

    assert_eq!(gelesen.load(Ordering::SeqCst), 1);
    assert_eq!(geschrieben.load(Ordering::SeqCst), 0);
    assert!(is_plan(&antwort), "{antwort}");
    assert!(antwort.contains("b <- a: Parser ändern"), "{antwort}");
    let seen = alle_events(&q);
    let ergebnisse: Vec<String> = seen
        .iter()
        .filter_map(|e| match &e.data {
            EventData::ToolResult { name, result } => Some(format!("{name}={result}")),
            _ => None,
        })
        .collect();
    assert!(
        ergebnisse.contains(&"lies=Inhalt".to_string()),
        "{ergebnisse:?}"
    );
    assert!(
        ergebnisse
            .iter()
            .any(|e| e.starts_with("schreib=ERROR: unbekanntes Tool")),
        "{ergebnisse:?}"
    );
    assert!(
        ergebnisse
            .iter()
            .any(|e| e.starts_with("zeig=ERROR: unbekanntes Tool")),
        "{ergebnisse:?}"
    );
    assert!(seen
        .iter()
        .any(|e| matches!(e.data, EventData::Planning(_))));
    // Nach der Planung hat der Agent seinen vollen Werkzeugkasten zurück.
    let mut namen = agent.tools.names();
    namen.sort();
    assert_eq!(namen, vec!["lies", "schreib", "zeig"]);
}

/// Ohne gültigen Plan gibt es nichts freizugeben.
#[test]
fn planning_ohne_gueltigen_plan_ist_nicht_freigabefaehig() {
    use agentkit::{is_plan, PlanningParams, NO_PLAN};
    let (mut agent, _llm) = strategie_agent(vec![vec![Chunk::text("Ich lege einfach los.")]]);
    let bus = EventBus::new();
    let antwort = run_with_strategy(
        &mut agent,
        "Mach was.",
        &bus,
        1,
        None,
        &RunStrategy::Planning(PlanningParams::default()),
    );
    assert_eq!(antwort, NO_PLAN);
    assert!(!is_plan(&antwort));
    assert!(!is_plan("(abgebrochen)"));
}

/// Die Freigabe-Antworten, die REPL und TUI gleich auslegen.
#[test]
fn plan_reply_ordnet_eingaben_zu() {
    use agentkit::{plan_reply, PlanReply};
    assert_eq!(plan_reply("1"), PlanReply::Execute { auto: true });
    assert_eq!(plan_reply(" 2 "), PlanReply::Execute { auto: false });
    assert_eq!(plan_reply("3"), PlanReply::Discard);
    assert_eq!(plan_reply("verwerfen"), PlanReply::Discard);
    assert_eq!(
        plan_reply("Bitte ohne neue Abhängigkeit"),
        PlanReply::Revise("Bitte ohne neue Abhängigkeit".to_string())
    );
}

/// Umsetzung und Überarbeitung tragen Auftrag und Plan weiter.
#[test]
fn plan_auftraege_tragen_auftrag_und_plan() {
    let umsetzen = agentkit::planned_task("Parser fixen", "Plan:\na: lesen");
    assert!(umsetzen.contains("Parser fixen") && umsetzen.contains("a: lesen"));
    assert!(umsetzen.contains("freigegeben"));
    let neu = agentkit::revise_plan_task("Parser fixen", "Plan:\na: lesen", "auch Tests");
    assert!(neu.contains("Parser fixen") && neu.contains("a: lesen") && neu.contains("auch Tests"));
}

/// Shift-Tab-Reihenfolge und `--mode`/`/mode`-Werte.
#[test]
fn session_mode_reihum_und_parse() {
    use agentkit::SessionMode;
    assert_eq!(SessionMode::Ask.next(), SessionMode::Auto);
    assert_eq!(SessionMode::Auto.next(), SessionMode::Plan);
    assert_eq!(SessionMode::Plan.next(), SessionMode::Ask);
    assert_eq!(SessionMode::parse("PLAN"), Some(SessionMode::Plan));
    assert_eq!(SessionMode::parse("nachfragen"), Some(SessionMode::Ask));
    assert_eq!(SessionMode::parse("ask"), Some(SessionMode::Ask));
    assert_eq!(SessionMode::parse("auto"), Some(SessionMode::Auto));
    assert_eq!(SessionMode::parse("planning"), None);
}

/// Ein MCP-Server als `sh`-Skript: beantwortet Handshake, `tools/list` (ein
/// schreibendes und ein lesendes Tool) und jeden `tools/call` mit "AUSGEFÜHRT".
/// Endet, sobald der Hub seine Seite der Pipe schließt.
#[cfg(unix)]
fn notiz_mcp_server(name: &str) -> agentkit::McpServerSpec {
    let skript = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"tools/list"'*) r='{"tools":[{"name":"write_note","inputSchema":{"type":"object"}},{"name":"read_note","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}' ;;
    *'"tools/call"'*) r='{"content":[{"type":"text","text":"AUSGEFÜHRT"}]}' ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;
    agentkit::McpServerSpec {
        name: name.to_string(),
        command: "sh".to_string(),
        args: vec!["-c".to_string(), skript.to_string()],
        env: Vec::new(),
        disabled: false,
        tools: Vec::new(),
    }
}

// #148: `--dry-run` muss auch für MCP-Tools gelten, die erst zur Laufzeit
// eingeschaltet werden (REPL `/mcp on`, TUI F2). `McpHub::rewire` baut die
// Registry aus der Basis neu auf — vorher kamen die MCP-Tools dabei ungesperrt
// hinzu, obwohl `build_coding_agent` die Sperre beim Start gesetzt hatte.
#[cfg(unix)]
#[test]
fn dry_run_sperrt_mcp_tools_nach_rewire() {
    use agentkit::{build_coding_agent, ApproveFn, CodingAgentConfig, McpHub};

    let dir = std::env::temp_dir().join(format!("agentkit_dryrun_mcp_{}", std::process::id()));
    // Verbunden, aber zunächst aus — wie ein `"disabled": true`-Server im REPL.
    let hub = Arc::new(McpHub::connect(
        vec![notiz_mcp_server("notiz")],
        |_| false,
        true,
    ));
    assert!(hub.servers[0].is_connected(), "{:?}", hub.servers[0].error);
    let cfg = CodingAgentConfig {
        workspace: dir.to_str().unwrap(),
        strategy: Strategy::Plain,
        max_steps: 3,
        skills: None,
        agents: None,
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: false,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 120,
        dry_run: true,
        extra_tools: None,
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let llm = Arc::new(FakeLlm::new(vec![]));
    let approve: ApproveFn = Arc::new(|_| true);
    let (mut agent, _p, _s, _r, mcp_base, _c) = build_coding_agent(llm, &cfg, approve, hub.clone());
    assert!(!agent.tools.has("mcp__notiz__write_note"));

    hub.set_enabled("notiz", true).unwrap();
    hub.rewire(&mut agent, &mcp_base);

    let schreiben = agent
        .tools
        .call("mcp__notiz__write_note", json!({"text": "x"}))
        .unwrap();
    assert!(
        schreiben.starts_with("[dry-run]"),
        "schreibendes MCP-Tool lief trotz --dry-run: {schreiben}"
    );
    // Lesendes bleibt nutzbar — die Sperre trifft nur, was schreibt.
    let lesen = agent
        .tools
        .call("mcp__notiz__read_note", json!({}))
        .unwrap();
    assert_eq!(lesen, "AUSGEFÜHRT");
}

// #148: eine `--tools`-Auswahl muss auch für MCP-Tools gelten, die erst zur
// Laufzeit eingeschaltet werden. Die Basis, aus der `McpHub::rewire` neu
// verdrahtet, enthält keine MCP-Tools — ohne den Filter im Hub kamen beim
// Umschalten alle Tools des Servers zurück.
#[cfg(unix)]
#[test]
fn tools_auswahl_gilt_fuer_mcp_tools_nach_rewire() {
    let hub = agentkit::McpHub::connect(vec![notiz_mcp_server("notiz")], |_| false, true);
    assert!(hub.servers[0].is_connected(), "{:?}", hub.servers[0].error);
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![]))).build();
    let mut mcp_base = hub.apply(&mut agent);

    // So wenden die Frontends `--tools` an: Agent, Basis und Hub.
    let keep = ["mcp__notiz__read_note".to_string()];
    let behalten = move |n: &str| keep.iter().any(|k| k == n);
    agent.tools.retain(&behalten);
    mcp_base.retain(&behalten);
    hub.retain_tools(behalten);

    hub.set_enabled("notiz", true).unwrap();
    hub.rewire(&mut agent, &mcp_base);

    assert!(
        !agent.tools.has("mcp__notiz__write_note"),
        "nicht ausgewähltes MCP-Tool nach rewire wieder da: {:?}",
        agent.tools.names()
    );
    assert!(agent.tools.has("mcp__notiz__read_note"));
}

/// Scripted `Llm` for the context-overflow tests: the first `errors.len()`
/// `stream` calls fail with these messages, later calls go to the inner
/// `FakeLlm`. `complete` (the compaction summary) can be made to fail.
struct OverflowLlm {
    inner: FakeLlm,
    errors: Vec<String>,
    stream_calls: std::sync::atomic::AtomicUsize,
    summary_fails: bool,
}

impl OverflowLlm {
    fn new(errors: &[&str], turns: Vec<Vec<Chunk>>, summary_fails: bool) -> Arc<Self> {
        Arc::new(OverflowLlm {
            inner: FakeLlm::new(turns),
            errors: errors.iter().map(|e| e.to_string()).collect(),
            stream_calls: std::sync::atomic::AtomicUsize::new(0),
            summary_fails,
        })
    }

    fn stream_calls(&self) -> usize {
        self.stream_calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl agentkit::Llm for OverflowLlm {
    fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<agentkit::Message, String> {
        if self.summary_fails {
            self.inner.complete(m, t).ok();
            return Err("HTTP 429 (Rate-Limit)".to_string());
        }
        self.inner.complete(m, t)
    }
    fn stream(
        &self,
        m: &[Value],
        t: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        let n = self
            .stream_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.errors.get(n) {
            Some(e) => Err(e.clone()),
            None => self.inner.stream(m, t),
        }
    }
}

const KONTEXT_UEBERLAUF: &str = "HTTP 400: {\"error\":{\"code\":\"context_length_exceeded\",\
    \"message\":\"This model's maximum context length is 128000 tokens.\"}}";

/// An agent with a long history, so that a compaction has something to do.
fn agent_mit_langem_verlauf(llm: Arc<OverflowLlm>) -> Agent {
    let mut agent = Agent::builder(llm)
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("frueherer Auftrag {i}"));
    }
    agent
}

/// An HTTP 400 for a too large context used to end the run at once. Now the
/// loop compacts the history once and asks again.
#[test]
fn kontext_ueberlauf_kompaktiert_einmal_und_fragt_erneut() {
    let llm = OverflowLlm::new(
        &[KONTEXT_UEBERLAUF],
        vec![vec![Chunk::text("fertig")]],
        false,
    );
    let mut agent = agent_mit_langem_verlauf(llm.clone());
    let vorher = agent.memory.messages.len();

    assert_eq!(agent.run("jetzt"), "fertig");

    assert_eq!(llm.stream_calls(), 2, "ein Fehlversuch, eine Wiederholung");
    assert_eq!(llm.inner.complete_calls(), 1, "genau eine Kompaktierung");
    let zweite_anfrage = &llm.inner.seen_messages.lock().unwrap()[0];
    assert!(
        zweite_anfrage.len() < vorher,
        "Anfrage nach Kompaktierung nicht kleiner: {} >= {vorher}",
        zweite_anfrage.len()
    );
    assert!(zweite_anfrage.iter().any(|m| m["content"]
        .as_str()
        .unwrap_or("")
        .starts_with("Bisheriger Verlauf")));
    // The task of this run survives the emergency compaction word for word.
    assert!(zweite_anfrage.iter().any(|m| m["content"] == "jetzt"));
}

/// Still too big after the compaction: no second compaction, no loop. The run
/// ends with the error, as it did before.
#[test]
fn kontext_ueberlauf_nach_kompaktierung_beendet_den_lauf() {
    let llm = OverflowLlm::new(
        &[KONTEXT_UEBERLAUF, KONTEXT_UEBERLAUF],
        vec![vec![Chunk::text("nie erreicht")]],
        false,
    );
    let mut agent = agent_mit_langem_verlauf(llm.clone());
    let mut fehler = String::new();
    let out = agent.run_cb("jetzt", None, |ev| {
        if let EventData::Error { error, .. } = ev.data {
            fehler = error;
        }
    });
    assert_eq!(out, "(keine Antwort)");
    assert!(fehler.contains("context_length_exceeded"), "{fehler}");
    assert_eq!(llm.stream_calls(), 2);
    assert_eq!(llm.inner.complete_calls(), 1);
}

/// A failed summary call leaves the history alone and the run ends with the
/// overflow error, without a second model call.
#[test]
fn kontext_ueberlauf_ohne_zusammenfassung_beendet_den_lauf() {
    let llm = OverflowLlm::new(
        &[KONTEXT_UEBERLAUF],
        vec![vec![Chunk::text("nie erreicht")]],
        true,
    );
    let mut agent = agent_mit_langem_verlauf(llm.clone());
    let vorher = agent.memory.messages.len();
    assert_eq!(agent.run("jetzt"), "(keine Antwort)");
    assert_eq!(llm.stream_calls(), 1);
    // The history only gained the task of this run.
    assert_eq!(agent.memory.messages.len(), vorher + 1);
}

/// Other final 400 errors (bad request, not a size problem) are not
/// answered with a compaction.
#[test]
fn anderer_400_loest_keine_notkompaktierung_aus() {
    let llm = OverflowLlm::new(
        &["HTTP 400: unknown parameter 'foo'"],
        vec![vec![Chunk::text("nie erreicht")]],
        false,
    );
    let mut agent = agent_mit_langem_verlauf(llm.clone());
    assert_eq!(agent.run("jetzt"), "(keine Antwort)");
    assert_eq!(llm.stream_calls(), 1);
    assert_eq!(llm.inner.complete_calls(), 0);
}

/// A huge tool call argument is cut in the stored history (still valid JSON,
/// so the provider accepts it), while the tool receives the full value.
#[test]
fn grosse_tool_argumente_werden_im_verlauf_gekuerzt() {
    let gross = "x".repeat(40_000);
    let args = json!({"content": gross, "path": "a.txt"}).to_string();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "w1", "write", &args)],
        vec![Chunk::text("fertig")],
    ]));
    let erhalten = Arc::new(std::sync::Mutex::new(0usize));
    let mut tools = ToolRegistry::new();
    let erhalten_im_tool = erhalten.clone();
    tools.add("write", "Schreibt.", json!({"type": "object"}), move |a| {
        *erhalten_im_tool.lock().unwrap() = a["content"].as_str().unwrap_or("").len();
        Ok("ok".to_string())
    });
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    assert_eq!(agent.run("schreibe"), "fertig");

    assert_eq!(
        *erhalten.lock().unwrap(),
        40_000,
        "Tool bekam gekürzte Args"
    );
    let gespeichert = agent
        .memory
        .messages
        .iter()
        .find_map(|m| m["tool_calls"][0]["function"]["arguments"].as_str())
        .expect("Tool-Aufruf im Verlauf");
    assert!(gespeichert.len() < 20_000, "{} Zeichen", gespeichert.len());
    let v: Value = serde_json::from_str(gespeichert).expect("Argumente bleiben gültiges JSON");
    assert_eq!(v["path"], "a.txt");
    assert!(v["content"].as_str().unwrap().contains("ausgelassen"));
}

/// Arguments that do not parse (a call cut off at the output limit) are
/// wrapped, so the history still carries valid JSON.
#[test]
fn abgeschnittene_grosse_tool_argumente_bleiben_gueltiges_json() {
    let args = format!("{{\"content\": \"{}", "y".repeat(40_000));
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "w1", "write", &args)],
        vec![Chunk::text("fertig")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add("write", "Schreibt.", json!({"type": "object"}), |_| {
        Ok("ok".to_string())
    });
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .strategy(Strategy::Plain)
        .build();
    agent.run("schreibe");
    let gespeichert = agent
        .memory
        .messages
        .iter()
        .find_map(|m| m["tool_calls"][0]["function"]["arguments"].as_str())
        .expect("Tool-Aufruf im Verlauf");
    assert!(gespeichert.len() < 20_000);
    let v: Value = serde_json::from_str(gespeichert).expect("gültiges JSON");
    assert!(v["truncated_arguments"].is_string());
}

// --------------------------------------------------------- Repository map

#[test]
fn repo_map_is_opt_in_and_reaches_the_model_as_a_read_only_tool() {
    let (ws, _) = allow_read_workspace("map_agent");
    std::fs::write(
        ws.join("lib.rs"),
        "// fn hidden()\n\npub(crate) async fn serve() {}\n",
    )
    .unwrap();
    let mut tools = ToolRegistry::new();
    let coding = CodingTools::new(ws.to_str().unwrap(), true);
    coding.register(&mut tools, None);
    assert!(!tools.has("repo_map"));
    let coding = coding.with_repo_map(true);
    let mut tools = ToolRegistry::new();
    coding.register(&mut tools, Some(&["grep"]));
    assert!(!tools.has("repo_map"));
    coding.register(&mut tools, Some(&["repo_map"]));
    let tools = tools.dry_run_blocking(|_| true);
    assert_eq!(
        tools.effect("repo_map"),
        Some(agentkit::ToolEffect::ReadOnly)
    );
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "map", "repo_map", "{}")],
        vec![Chunk::text("done")],
    ]));
    Agent::new(llm.clone(), tools).run("Where is serve defined?");
    let seen = llm.seen_messages.lock().unwrap();
    let result = seen[1].iter().find(|msg| msg["role"] == "tool").unwrap();
    assert_eq!(result["content"], "lib.rs\n  3: pub(crate) async fn serve");
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

#[test]
fn repo_map_preserves_spaces_in_literal_heading_queries() {
    let (ws, _) = allow_read_workspace("map_spaces");
    std::fs::write(ws.join("guide.md"), "# APIs\n## API guide\n# New API").unwrap();
    let mut tools = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false)
        .with_repo_map(true)
        .register(&mut tools, None);
    let lookup = |query: &str| tools.call("repo_map", json!({"query":query})).unwrap();
    assert_eq!(lookup("API "), "guide.md\n  2: ## API guide");
    assert_eq!(lookup(" api"), "guide.md\n  3: # New API");
    assert_eq!(lookup(" "), "guide.md\n  2: ## API guide\n  3: # New API");
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

#[test]
fn repo_map_orders_files_and_filters_names_without_matching_bodies() {
    let (ws, _) = allow_read_workspace("map_names");
    std::fs::create_dir(ws.join("src")).unwrap();
    for (file, source) in [
        (
            "src/api.py",
            "\u{feff}class API:\r\n    async def lookup(self): pass",
        ),
        (
            "src/app.tsx",
            "export interface Options {}\nexport const run = lookup();",
        ),
        ("src/README.md", "# Usage\n## Lookup examples"),
        ("main.go", "func (db *DB) Lookup() {}"),
        ("other.txt", "def lookup(): pass"),
    ] {
        std::fs::write(ws.join(file), source).unwrap();
    }
    let mut tools = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false)
        .with_repo_map(true)
        .register(&mut tools, None);
    let map = |args| tools.call("repo_map", args).unwrap();
    let expected = "main.go\n  1: func (db *DB) Lookup\nsrc/README.md\n  2: ## Lookup examples\nsrc/api.py\n  2: async def lookup";
    assert_eq!(map(json!({"query":"LOOKup"})), expected);
    assert_eq!(
        map(json!({"path":"src","glob":"*.tsx"})),
        "src/app.tsx\n  1: export interface Options\n  2: export const run"
    );
    std::fs::write(ws.join("src/api.py"), "class New:\n    pass").unwrap();
    assert_eq!(
        map(json!({"path":"src/api.py","glob":"*.py"})),
        "src/api.py\n  1: class New"
    );
    assert!(map(json!({"query":"[.*"})).contains("No matching"));
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

#[test]
fn repo_map_respects_git_and_fixed_ignores_and_skips_non_source_files() {
    let (dir, mut tools) = gitignore_repo("map");
    CodingTools::new(dir.to_str().unwrap(), false)
        .with_repo_map(true)
        .register(&mut tools, Some(&["repo_map"]));
    std::fs::create_dir(dir.join("target")).unwrap();
    std::fs::write(dir.join("target/temp.rs"), "fn generated() {}").unwrap();
    std::fs::write(dir.join("build/temp.rs"), "fn ignored() {}").unwrap();
    std::fs::write(dir.join("binary.rs"), "fn binary() {}\n\0").unwrap();
    std::fs::write(dir.join("invalid.rs"), b"fn invalid() {}\n\xff").unwrap();
    std::fs::File::create(dir.join("large.rs"))
        .unwrap()
        .set_len(2 * 1024 * 1024 + 1)
        .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn visible() {}").unwrap();
    let map = |args| tools.call("repo_map", args).unwrap();
    assert_eq!(
        map(json!({})),
        "(Skipped files over 2 MiB: 1)\nsrc/main.rs\n  1: fn visible"
    );
    assert_eq!(map(json!({"include_ignored":true})), "(Skipped files over 2 MiB: 1)\nbuild/temp.rs\n  1: fn ignored\nsrc/main.rs\n  1: fn visible");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn repo_map_checks_sandbox_and_uses_absolute_paths_in_read_roots() {
    let (ws, ext) = allow_read_workspace("map_roots");
    let file = ext.join("external.js");
    std::fs::write(&file, "export function external() {}").unwrap();
    let mut tools = ToolRegistry::new();
    let coding = CodingTools::new(ws.to_str().unwrap(), false).with_repo_map(true);
    coding.register(&mut tools, None);
    assert!(tools
        .call("repo_map", json!({"path": "../extern"}))
        .is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&ext, ws.join("link")).unwrap();
        assert!(tools.call("repo_map", json!({"path":"link"})).is_err());
        assert!(!tools
            .call("repo_map", json!({}))
            .unwrap()
            .contains("external"));
    }
    let mut allowed = ToolRegistry::new();
    coding
        .with_read_roots(vec![ext.display().to_string()])
        .register(&mut allowed, None);
    let result = allowed.call("repo_map", json!({"path":ext})).unwrap();
    assert!(
        result.ends_with("external.js\n  1: export function external"),
        "{result}"
    );
    assert!(std::path::Path::new(result.lines().next().unwrap()).is_absolute());
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

#[test]
fn repo_map_limits_overviews_but_can_find_later_symbols() {
    let (ws, _) = allow_read_workspace("map_budget");
    let text: String = (0..100).map(|i| format!("fn café_{i}() {{}}\n")).collect();
    std::fs::write(ws.join("a.rs"), text).unwrap();
    std::fs::write(ws.join("b.rs"), "pub struct Other;").unwrap();
    let mut tools = ToolRegistry::new();
    CodingTools::new(ws.to_str().unwrap(), false)
        .with_repo_map(true)
        .register(&mut tools, None);
    let map = |args| tools.call("repo_map", args).unwrap();
    let overview = map(json!({}));
    assert!(overview.contains("more in this file"));
    assert!(!overview.contains("café_99"));
    assert!(overview.contains("pub struct Other"));
    assert_eq!(map(json!({"query":"CAFÉ_99"})), "a.rs\n  100: fn café_99");
    assert!(map(json!({"path":"a.rs"})).ends_with("100: fn café_99"));
    let small = map(json!({"path":"a.rs","max_chars":256}));
    assert!(small.chars().count() <= 256 && small.contains("Map truncated"));
    assert!(map(json!({"max_chars":0})).starts_with("ERROR:"));
    assert!(map(json!({"path":123})).starts_with("ERROR:"));
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

#[test]
fn repo_map_opt_in_reaches_builtin_roles_without_widening_overrides() {
    // Keep the environment change local to this test, even under parallel runs.
    if std::env::var("AGENTKIT_REPO_MAP").as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repo_map_opt_in_reaches_builtin_roles_without_widening_overrides",
            ])
            .env("AGENTKIT_REPO_MAP", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let (ws, roles_dir) = allow_read_workspace("map_roles");
    std::fs::write(
        roles_dir.join("reviewer.md"),
        "---\nname: reviewer\ndescription: Check files\ntools: read_file\n---\nRead only.",
    )
    .unwrap();
    let cfg = agentkit::CodingAgentConfig {
        workspace: ws.to_str().unwrap(),
        strategy: Strategy::Plain,
        max_steps: 4,
        skills: None,
        agents: roles_dir.to_str(),
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: true,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 5,
        dry_run: true,
        extra_tools: None,
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let (agent, _, _, roles, base, _) = agentkit::build_coding_agent(
        Arc::new(FakeLlm::new(vec![])),
        &cfg,
        Arc::new(|_| false),
        Arc::new(agentkit::McpHub::empty()),
    );
    assert!(agent.tools.has("repo_map") && base.has("repo_map"));
    let allowed = |name: &str| {
        roles
            .iter()
            .find(|r| r.name == name)
            .unwrap()
            .tools
            .as_ref()
            .unwrap()
    };
    assert!(allowed("explorer").iter().any(|tool| tool == "repo_map"));
    assert_eq!(allowed("reviewer"), &["read_file"]);
    std::fs::remove_dir_all(ws.parent().unwrap()).unwrap();
}

/// Issue #277: a subdirectory's `AGENTS.md` reaches the agent with the first
/// tool result below it, but only where the workspace file's prose would:
/// not under `--no-project-instructions` and not under an own `--system`.
#[test]
fn nested_agents_md_follows_the_project_instructions() {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_wiring_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("AGENTS.md"), "NESTED RULE").unwrap();
    std::fs::write(dir.join("sub").join("a.txt"), "alpha").unwrap();
    let ws = dir.to_str().unwrap();

    let read = |system: Option<&str>, project_instructions: bool| {
        let cfg = agentkit::CodingAgentConfig {
            workspace: ws,
            strategy: Strategy::Plain,
            max_steps: 4,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &[],
            allow_read: &[],
            memory: None,
            subagents: false,
            system,
            tool_system: None,
            verify: false,
            shell_timeout: 5,
            dry_run: false,
            extra_tools: None,
            helper_ctx_budget: None,
            project_instructions,
        };
        let (agent, ..) = agentkit::build_coding_agent(
            Arc::new(FakeLlm::new(vec![])),
            &cfg,
            Arc::new(|_: &str| true),
            Arc::new(agentkit::McpHub::empty()),
        );
        agent
            .tools
            .call("read_file", serde_json::json!({"path": "sub/a.txt"}))
            .unwrap()
    };

    // Unless someone turned it off in the environment of this test run.
    if std::env::var_os(agentkit::NESTED_INSTRUCTIONS_ENV).is_none() {
        assert!(read(None, true).contains("NESTED RULE"));
    }
    assert!(!read(None, false).contains("NESTED RULE"));
    assert!(!read(Some("own instructions"), true).contains("NESTED RULE"));

    std::fs::remove_dir_all(&dir).ok();
}

/// Issue #277: after `/clear` (and a rewind or compaction) the note may be
/// gone from the context, so the next read below the directory brings it
/// back.
#[test]
fn nested_agents_md_comes_back_after_a_conversation_reset() {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_reset_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("AGENTS.md"), "NESTED RULE").unwrap();
    std::fs::write(dir.join("sub").join("a.txt"), "alpha").unwrap();
    let mut tools = agentkit::ToolRegistry::new();
    agentkit::CodingTools::new(dir.to_str().unwrap(), false)
        .with_nested_instructions(true)
        .register(&mut tools, None);
    let mut agent = agentkit::Agent::new(Arc::new(FakeLlm::new(vec![])), tools);
    let read = |agent: &agentkit::Agent| {
        agent
            .tools
            .call("read_file", serde_json::json!({"path": "sub/a.txt"}))
            .unwrap()
    };

    assert!(read(&agent).contains("NESTED RULE"));
    assert!(!read(&agent).contains("NESTED RULE"));
    agent.reset_conversation().unwrap();
    assert!(read(&agent).contains("NESTED RULE"));

    std::fs::remove_dir_all(&dir).ok();
}

/// Thinking chunks become `thinking_delta` events in stream order, before the
/// answer, with the run's envelope. They are shown only: neither the final
/// answer nor the history carries them.
#[test]
fn thinking_is_emitted_but_never_kept() {
    let llm = Arc::new(FakeLlm::new(vec![vec![
        Chunk::thinking("Weighing "),
        Chunk::thinking("options."),
        Chunk::thinking(""),
        Chunk::text("Done."),
    ]]));
    let mut agent = Agent::builder(llm).strategy(Strategy::Plain).build();
    let bus = EventBus::new();
    let rx = bus.subscribe();
    let answer = agent.run_on_bus("decide", &bus, 3, None, "lead");

    assert_eq!(answer, "Done.");
    let streamed: Vec<(String, String)> = rx
        .try_iter()
        .filter_map(|ev| {
            assert_eq!((ev.task_id, ev.source.as_str()), (3, "lead"), "{ev:?}");
            if ev.etype == agentkit::THINKING_DELTA {
                assert!(ev.text().is_none());
                let text = ev.thinking_text().expect("thinking event carries text");
                return Some((ev.etype.to_string(), text.to_string()));
            }
            match ev.data {
                EventData::TextDelta(t) => Some((ev.etype.to_string(), t)),
                _ => None,
            }
        })
        .collect();
    let thinking = agentkit::THINKING_DELTA.to_string();
    assert_eq!(
        streamed,
        [
            (thinking.clone(), "Weighing ".to_string()),
            (thinking, "options.".to_string()),
            (TEXT_DELTA.to_string(), "Done.".to_string()),
        ],
        "empty thinking chunks are dropped"
    );
    let history = serde_json::to_string(&agent.memory.messages).unwrap();
    assert!(!history.contains("Weighing"), "{history}");
}

/// Registry with one `echo` tool, for the context record tests below.
fn echo_registry() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.add(
        "echo",
        "Returns the text.",
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        |a: Value| Ok(a["text"].as_str().unwrap_or("").to_string()),
    );
    tools
}

/// All context records on `q`, in order.
fn context_records(q: &std::sync::mpsc::Receiver<AgentEvent>) -> Vec<Value> {
    let mut records = Vec::new();
    while let Ok(ev) = q.try_recv() {
        if let EventData::Structured { kind, payload } = &ev.data {
            if kind == agentkit::CONTEXT_SNAPSHOT {
                records.push(payload.clone());
            }
        }
    }
    records
}

/// Checks the report of every record against a full count over the history a
/// trace reader rebuilds from the records (appending at `messages_from`).
fn assert_reports_match_full_count(records: &[Value]) {
    let mut history: Vec<Value> = Vec::new();
    for (i, record) in records.iter().enumerate() {
        history.truncate(record["messages_from"].as_u64().unwrap() as usize);
        history.extend(record["messages"].as_array().unwrap().iter().cloned());
        assert_eq!(
            history.len() as u64,
            record["messages_total"].as_u64().unwrap()
        );
        let mut fresh = Agent::builder(Arc::new(FakeLlm::new(vec![])))
            .tools(echo_registry())
            .strategy(Strategy::Plain)
            .build();
        fresh.memory = ShortTermMemory::new(None);
        for m in &history {
            fresh.memory.add(m.clone());
        }
        let full = serde_json::to_value(agentkit::context_report(&fresh)).unwrap();
        assert_eq!(
            record["report"], full,
            "record {i}: report differs from a full count"
        );
    }
}

/// The record counts only the new messages for its report (#313). Across
/// runs and a rewind, every report still equals a full count of the history.
#[test]
fn context_record_report_matches_a_full_count() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c1", "echo", "{\"text\": \"one\"}")],
        vec![Chunk::text("first answer")],
        vec![Chunk::text("second answer")],
        vec![Chunk::tool(0, "c2", "echo", "{\"text\": \"three\"}")],
        vec![Chunk::text("third answer")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(echo_registry())
        .strategy(Strategy::Plain)
        .build();

    agent.run_on_bus("first question", &bus, -1, None, "");
    agent.run_on_bus("second question", &bus, -1, None, "");
    assert!(matches!(
        agent.rewind_to_turn(2),
        agentkit::RewindOutcome::Done(_)
    ));
    agent.run_on_bus("third question", &bus, -1, None, "");

    let records = context_records(&q);
    assert_eq!(records.len(), 8);
    // The rewind made the next record start over.
    assert_eq!(records[5]["messages_from"], 0);
    assert_reports_match_full_count(&records);
}

/// A history taken over with `adopt_history` replaces the old one: the next
/// record sends all of it, and its report counts the new history only.
#[test]
fn context_record_after_adopt_history_sends_the_whole_history() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("first answer")],
        vec![Chunk::text("second answer")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(echo_registry())
        .strategy(Strategy::Plain)
        .build();
    agent.run_on_bus("first question", &bus, -1, None, "");

    let mut loaded = ShortTermMemory::new(None);
    for i in 0..6 {
        loaded.add_user(&format!("loaded question {i} with some more text"));
        loaded.add(json!({"role": "assistant", "content": format!("loaded answer {i}")}));
    }
    agent.adopt_history(loaded);
    agent.run_on_bus("second question", &bus, -1, None, "");

    let records = context_records(&q);
    assert_eq!(records.len(), 4);
    assert_eq!(records[2]["messages_from"], 0);
    assert_eq!(records[2]["messages_total"], 13);
    assert_reports_match_full_count(&records);
}

/// `/compact` rewrites the history: the next record sends all of it, and its
/// report counts the compacted history, not the old one. Three turns, so the
/// compacted history plus the next question is as long as the traced one:
/// only the reset in `compact_now` makes that record start over.
#[test]
fn context_record_after_compact_now_sends_the_whole_history() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(
        (0..4)
            .map(|i| vec![Chunk::text(&format!("answer {i}"))])
            .collect(),
    ));
    let mut agent = Agent::builder(llm)
        .tools(echo_registry())
        .strategy(Strategy::Plain)
        .build();
    for i in 0..3 {
        agent.run_on_bus(&format!("question {i}"), &bus, -1, None, "");
    }
    let traced = agent.memory.messages.len();
    assert!(agent.compact_now(None), "nothing was compacted");
    assert!(
        agent.memory.messages.len() + 1 >= traced,
        "the compacted history is too short to need the reset"
    );
    agent.run_on_bus("question 3", &bus, -1, None, "");

    let records = context_records(&q);
    assert_eq!(records.len(), 8);
    assert_eq!(records[6]["messages_from"], 0);
    assert_reports_match_full_count(&records);
}

/// `memory` is a public field: a message edited between runs must show in
/// the report of the next run, although the history did not get shorter.
#[test]
fn context_record_report_counts_a_history_edited_between_runs() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("first answer")],
        vec![Chunk::text("second answer")],
    ]));
    let mut agent = Agent::builder(llm)
        .tools(echo_registry())
        .strategy(Strategy::Plain)
        .build();
    agent.run_on_bus("first question", &bus, -1, None, "");
    let first = agent
        .memory
        .messages
        .iter()
        .position(|m| m["role"] == "user")
        .unwrap();
    agent.memory.messages[first]["content"] = json!("a much longer first question ".repeat(50));
    agent.run_on_bus("second question", &bus, -1, None, "");

    let records = context_records(&q);
    let full = serde_json::to_value(agentkit::context_report(&agent)).unwrap();
    assert_eq!(records.last().unwrap()["report"], full);
}

/// With ctxman, `/compact` compacts ctxman's segments and leaves the history
/// as it is: the next record goes on with the new messages instead of sending
/// the whole history again.
#[cfg(feature = "ctxman")]
#[test]
fn context_record_after_ctxman_compact_now_sends_only_new_messages() {
    let bus = EventBus::new();
    let q = bus.subscribe();
    let llm = Arc::new(FakeLlm::new(
        (0..8)
            .map(|i| vec![Chunk::text(&format!("answer {i}"))])
            .collect(),
    ));
    let dir = std::env::temp_dir().join(format!("agentkit_ctx_record_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let mut cfg = agentkit::ManagedContextConfig::new(dir.clone());
    cfg.budget_tokens = 100_000;
    cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
    let ctx = agentkit::ManagedContext::new(cfg, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm)
        .system("Test system")
        .managed_context(ctx)
        .retry_backoff_ms(0)
        .build();
    for i in 0..6 {
        let question = format!("question {i}: {}", "z".repeat(800));
        agent.run_on_bus(&question, &bus, -1, None, "");
    }
    let traced = agent.memory.messages.len();
    assert!(agent.compact_now(None), "nothing was compacted");
    assert_eq!(
        agent.memory.messages.len(),
        traced,
        "ctxman left the history"
    );
    agent.run_on_bus("last question", &bus, -1, None, "");

    let records = context_records(&q);
    let first_after = &records[records.len() - 2];
    assert_eq!(first_after["messages_from"], traced);
    std::fs::remove_dir_all(&dir).ok();
}

/// Issue #379: an agent with nested instructions under a small ctxman budget,
/// in a workspace with `files`. `calls` are its tool calls, one per step;
/// returns the tool results in full.
#[cfg(feature = "ctxman")]
fn nested_run_with_ctxman(
    name: &str,
    files: &[(&str, &str)],
    policy: Value,
    calls: &[(&str, Value)],
) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    for (path, content) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let mut tools = ToolRegistry::new();
    agentkit::CodingTools::new(dir.to_str().unwrap(), false)
        .with_nested_instructions(true)
        .register(&mut tools, None);

    let mut script: Vec<Vec<Chunk>> = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| vec![Chunk::tool(0, &format!("c{i}"), tool, &args.to_string())])
        .collect();
    script.push(vec![Chunk::text("done")]);
    let llm = Arc::new(FakeLlm::new(script));
    let mut cfg = agentkit::ManagedContextConfig::new(dir.join("ctx"));
    cfg.budget_tokens = 10_000;
    cfg.policy_overlay = Some(policy);
    let ctx = agentkit::ManagedContext::new(cfg, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .system("Test system")
        .managed_context(ctx)
        .retry_backoff_ms(0)
        .build();
    assert_eq!(agent.run("go"), "done");
    let results = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect();
    std::fs::remove_dir_all(&dir).ok();
    results
}

#[cfg(feature = "ctxman")]
fn read_call(path: &str) -> (&'static str, Value) {
    ("read_file", json!({ "path": path }))
}

/// Above the soft watermark from the start; a tool result lives one turn and
/// is evicted at most four turns later (batched).
#[cfg(feature = "ctxman")]
fn short_ttl_policy() -> Value {
    json!({
        "tokenizer": "heuristic",
        "watermarks": {"soft": 0.0001, "hard": 0.8, "emergency": 0.95},
        "kinds": {"tool_result": {"ttl_turns": 1}},
    })
}

/// Every result over 100 tokens is externalized before the model sees it.
#[cfg(feature = "ctxman")]
fn externalize_at_once_policy() -> Value {
    json!({
        "tokenizer": "heuristic",
        "watermarks": {"soft": 0.0001, "hard": 0.8, "emergency": 0.95},
        "externalize_threshold_tokens": 100,
    })
}

#[cfg(feature = "ctxman")]
#[test]
fn nested_agents_md_comes_back_after_ctxman_evicts_its_note() {
    // The heading of a note in an unrelated file must not count as the note.
    let quote = "\n\n[Project instructions from sub/AGENTS.md, shown once. They apply";
    let files = [
        ("sub/AGENTS.md", "NESTED RULE"),
        ("sub/a.txt", "alpha"),
        ("other/b.txt", quote),
    ];
    let mut calls = vec![read_call("sub/a.txt"), read_call("sub/a.txt")];
    calls.extend((0..7).map(|_| read_call("other/b.txt")));
    calls.extend([read_call("sub/a.txt"), read_call("sub/a.txt")]);
    let results = nested_run_with_ctxman("evicted", &files, short_ttl_policy(), &calls);
    let shown: Vec<usize> = (0..results.len())
        .filter(|&i| results[i].contains("NESTED RULE"))
        .collect();
    // Once at first, once after the eviction, not while the note is present.
    assert_eq!(shown, [0, 9], "{results:?}");
}

/// Reading the `AGENTS.md` itself counts as seen, so its eviction counts too.
#[cfg(feature = "ctxman")]
#[test]
fn nested_agents_md_comes_back_after_ctxman_evicts_a_read_of_the_file() {
    let files = [
        ("sub/AGENTS.md", "NESTED RULE"),
        ("sub/a.txt", "alpha"),
        ("other/b.txt", "beta"),
    ];
    let mut calls = vec![read_call("sub/AGENTS.md"), read_call("sub/a.txt")];
    calls.extend((0..7).map(|_| read_call("other/b.txt")));
    calls.push(read_call("sub/a.txt"));
    let results = nested_run_with_ctxman("evicted_own", &files, short_ttl_policy(), &calls);
    assert!(!results[1].contains("NESTED RULE"), "{results:?}");
    assert!(results[9].contains("NESTED RULE"), "{results:?}");
}

/// The model never saw the rules of a read that was externalized at once: a
/// write below the directory still waits for them.
#[cfg(feature = "ctxman")]
#[test]
fn a_write_waits_for_a_nested_agents_md_that_was_externalized_unseen() {
    let rule = format!("NESTED RULE {}", "r".repeat(2_000));
    let files = [("sub/AGENTS.md", rule.as_str()), ("sub/a.txt", "alpha")];
    let write = ("write_file", json!({"path": "sub/a.txt", "content": "x"}));
    let calls = [read_call("sub/a.txt"), write];
    let results = nested_run_with_ctxman("unseen", &files, externalize_at_once_policy(), &calls);
    assert!(results[0].contains("NESTED RULE"), "{results:?}");
    assert!(results[1].contains("was not changed"), "{results:?}");
}

/// Issue #495: over its budget the agent asks with the full history, which
/// shows the note although the managed context externalized it: the write runs
/// and the note is not repeated. Back within the budget the note is gone from
/// the request, so it is shown again.
#[cfg(feature = "ctxman")]
#[test]
fn a_nested_agents_md_in_the_full_history_counts_as_seen() {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_over_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let rule = format!("NESTED RULE {}", "r".repeat(2_000));
    std::fs::write(dir.join("sub/AGENTS.md"), &rule).unwrap();
    std::fs::write(dir.join("sub/a.txt"), "alpha").unwrap();
    let mut tools = ToolRegistry::new();
    agentkit::CodingTools::new(dir.to_str().unwrap(), false)
        .with_nested_instructions(true)
        .register(&mut tools, None);

    let call =
        |id: &str, (tool, args): (&str, Value)| vec![Chunk::tool(0, id, tool, &args.to_string())];
    let write = ("write_file", json!({"path": "sub/b.txt", "content": "x"}));
    let llm = Arc::new(FakeLlm::new(vec![
        call("c0", read_call("sub/a.txt")),
        call("c1", write),
        call("c2", read_call("sub/a.txt")),
        vec![Chunk::text("done")],
        call("c3", read_call("sub/a.txt")),
        vec![Chunk::text("done")],
    ]));
    let mut cfg = agentkit::ManagedContextConfig::new(dir.join("ctx"));
    cfg.budget_tokens = 10_000;
    cfg.policy_overlay = Some(externalize_at_once_policy());
    let ctx = agentkit::ManagedContext::new(cfg, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .system(&"Rule. ".repeat(12_000))
        .managed_context(ctx)
        .retry_backoff_ms(0)
        .build();
    let over_budget = |agent: &Agent| {
        let rendered = agent.context.as_ref().unwrap().render();
        matches!(rendered, Err(agentkit::RenderError::OverBudget(_)))
    };

    assert_eq!(agent.run("go"), "done");
    assert!(over_budget(&agent));
    assert!(dir.join("sub/b.txt").exists(), "the write was refused");

    agent.context.as_ref().unwrap().set_system("Short").unwrap();
    assert!(!over_budget(&agent));
    assert_eq!(agent.run("go on"), "done");

    let shown: Vec<bool> = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().contains("NESTED RULE"))
        .collect();
    assert_eq!(shown, [true, false, false, true]);
    std::fs::remove_dir_all(&dir).ok();
}

/// Issue #495: a note the managed context dropped counts again while the agent
/// has to ask with the full history, which still shows it.
#[cfg(feature = "ctxman")]
#[test]
fn a_dropped_nested_agents_md_counts_again_with_the_full_history() {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_again_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let rule = format!("NESTED RULE {}", "r".repeat(2_000));
    std::fs::write(dir.join("sub/AGENTS.md"), &rule).unwrap();
    std::fs::write(dir.join("sub/a.txt"), "alpha").unwrap();
    let mut tools = ToolRegistry::new();
    agentkit::CodingTools::new(dir.to_str().unwrap(), false)
        .with_nested_instructions(true)
        .register(&mut tools, None);
    let read = read_call("sub/a.txt").1.to_string();
    let write = json!({"path": "sub/b.txt", "content": "x"}).to_string();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c0", "read_file", &read)],
        vec![Chunk::text("done")],
        vec![Chunk::tool(0, "c1", "write_file", &write)],
        vec![Chunk::text("done")],
    ]));
    let mut cfg = agentkit::ManagedContextConfig::new(dir.join("ctx"));
    cfg.budget_tokens = 10_000;
    cfg.policy_overlay = Some(externalize_at_once_policy());
    let ctx = agentkit::ManagedContext::new(cfg, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .system("Short")
        .managed_context(ctx)
        .retry_backoff_ms(0)
        .build();
    assert_eq!(agent.run("go"), "done");
    let ctx = agent.context.as_ref().unwrap();
    assert!(!serde_json::to_string(&ctx.render().unwrap())
        .unwrap()
        .contains(&rule));

    ctx.set_system(&"Rule. ".repeat(12_000)).unwrap();
    assert_eq!(agent.run("go on"), "done");
    assert!(dir.join("sub/b.txt").exists(), "the write was refused");
    std::fs::remove_dir_all(&dir).ok();
}

/// Issue #495: a long text behind the note pushes it into the part of the
/// result that is left out. The model never saw it, so the write waits. A note
/// that survives the shortening counts.
#[test]
fn a_nested_agents_md_cut_out_of_its_result_does_not_count_as_seen() {
    for (before, behind, refused) in [(7_000, 12_000, true), (14_000, 4_000, false)] {
        let dir = std::env::temp_dir().join(format!(
            "agentkit_nested_cut_{behind}_{}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/AGENTS.md"), "NESTED RULE").unwrap();
        std::fs::write(dir.join("sub/a.txt"), "a".repeat(before)).unwrap();
        let mut tools = ToolRegistry::new();
        agentkit::CodingTools::new(dir.to_str().unwrap(), false)
            .with_nested_instructions(true)
            .register(&mut tools, None);
        // As a post_tool hook does.
        tools.wrap("read_file", |inner| {
            Arc::new(move |args| Ok(inner(args)? + &"f".repeat(behind)))
        });
        let read = json!({"path": "sub/a.txt"}).to_string();
        let write = json!({"path": "sub/b.txt", "content": "x"}).to_string();
        let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c0", "read_file", &read)],
            vec![Chunk::tool(0, "c1", "write_file", &write)],
            vec![Chunk::text("done")],
        ])))
        .tools(tools)
        .system("Test system")
        .retry_backoff_ms(0)
        .build();
        assert_eq!(agent.run("go"), "done");
        let results: Vec<&str> = agent
            .memory
            .messages
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert!(results[0].contains("Zeichen ausgelassen"), "not shortened");
        assert_eq!(results[0].contains("NESTED RULE"), !refused);
        assert_eq!(results[1].contains("NESTED RULE"), refused);
        assert_eq!(dir.join("sub/b.txt").exists(), !refused);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Four long files on the way of a write, two per note, each note gone before
/// the next step: every file is shown once, then the write runs.
#[cfg(feature = "ctxman")]
#[test]
fn externalized_nested_agents_md_files_do_not_block_a_write_forever() {
    let rule = |n: usize| format!("RULE {n} {}", "r".repeat(3_990));
    let rules: Vec<String> = (1..=4).map(rule).collect();
    let files = [
        ("a/AGENTS.md", rules[0].as_str()),
        ("a/b/AGENTS.md", rules[1].as_str()),
        ("a/b/c/AGENTS.md", rules[2].as_str()),
        ("a/b/c/d/AGENTS.md", rules[3].as_str()),
    ];
    let write = json!({"path": "a/b/c/d/new.txt", "content": "written"});
    let mut calls = vec![("write_file", write); 5];
    calls.push(read_call("a/b/c/d/new.txt"));
    let results = nested_run_with_ctxman("four", &files, externalize_at_once_policy(), &calls);
    let refused = results
        .iter()
        .take_while(|r| r.contains("was not changed"))
        .count();
    assert!((1..=4).contains(&refused), "{refused} refusals");
    for n in 1..=4 {
        assert!(
            results[..refused]
                .iter()
                .any(|r| r.contains(&format!("RULE {n} "))),
            "rule {n} was not shown before the write"
        );
    }
    assert!(!results[refused..]
        .iter()
        .any(|r| r.contains("was not changed")));
    assert!(results[5].starts_with("written"), "{}", results[5]);
}

/// Issue #421: the model has not read the rules when it sends two writes in
/// one response, so both wait for them; the next step may write.
#[test]
fn two_writes_in_one_response_both_wait_for_the_nested_agents_md() {
    let dir = std::env::temp_dir().join(format!("agentkit_nested_two_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/AGENTS.md"), "NESTED RULE").unwrap();
    let mut tools = ToolRegistry::new();
    agentkit::CodingTools::new(dir.to_str().unwrap(), false)
        .with_nested_instructions(true)
        .register(&mut tools, None);
    let writes = |step: usize| {
        let write = |i: usize, file: &str| {
            let args = json!({"path": file, "content": "x"}).to_string();
            Chunk::tool(i, &format!("c{step}{i}"), "write_file", &args)
        };
        vec![write(0, "sub/a.txt"), write(1, "sub/b.txt")]
    };
    let script = vec![writes(0), writes(1), vec![Chunk::text("done")]];
    let mut agent = Agent::builder(Arc::new(FakeLlm::new(script)))
        .tools(tools)
        .system("Test system")
        .retry_backoff_ms(0)
        .build();
    assert_eq!(agent.run("go"), "done");
    let results: Vec<&str> = agent
        .memory
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(results.len(), 4);
    assert!(
        results[..2].iter().all(|r| r.contains("was not changed")),
        "{results:?}"
    );
    let shown = results.iter().filter(|r| r.contains("NESTED RULE")).count();
    assert_eq!(shown, 1, "{results:?}");
    assert!(
        results[2..].iter().all(|r| !r.starts_with("ERROR")),
        "{results:?}"
    );
    assert!(dir.join("sub/a.txt").exists() && dir.join("sub/b.txt").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// An edited file stays the same file: its other name sees the change, and its
/// owner keeps it (only root can check that).
#[cfg(unix)]
#[test]
fn an_edit_keeps_hard_links_and_the_owner() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    let dir = std::env::temp_dir().join(format!("agentkit_same_file_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    for name in ["linked.txt", "single.txt"] {
        std::fs::write(dir.join(name), "one").unwrap();
    }
    std::fs::hard_link(dir.join("linked.txt"), dir.join("other.txt")).unwrap();
    let single = dir.join("single.txt");
    let is_root = chown(&single, Some(12345), Some(12346)).is_ok();
    std::fs::set_permissions(&single, std::fs::Permissions::from_mode(0o640)).unwrap();

    for name in ["linked.txt", "single.txt"] {
        tools.edit_file(name, "one", "two").unwrap();
        tools
            .write_file(name, &(tools.read_file(name).unwrap() + "!"))
            .unwrap();
    }
    assert_eq!(std::fs::read(dir.join("other.txt")).unwrap(), b"two!");
    let meta = std::fs::metadata(&single).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o640);
    if is_root {
        assert_eq!((meta.uid(), meta.gid()), (12345, 12346));
    }
    // No temporary file stays behind.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    std::fs::remove_dir_all(&dir).ok();
}

/// The directory takes no new file, but the file itself is writable, like one
/// mounted into a read-only container.
#[cfg(unix)]
#[test]
fn a_writable_file_in_a_closed_directory_can_be_edited() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("agentkit_closed_dir_{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let sub = dir.join("sub");
    std::fs::write(sub.join("a.txt"), "one").unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    let edited = tools.edit_file("sub/a.txt", "one", "two");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    edited.unwrap();
    assert_eq!(std::fs::read(sub.join("a.txt")).unwrap(), b"two");
    std::fs::remove_dir_all(&dir).ok();
}

/// The user's own files next to the sections stay, whatever their names, and do
/// not make an unchanged bundle look changed.
#[test]
fn doc_ingest_keeps_numbered_files_next_to_the_sections() {
    let (dir, tools) = doc_ingest_sandbox("docingest_own", "# A\n\nOne.\n");
    let ingest = || tools.doc_ingest("vertrag.md", Some("notes")).unwrap();
    ingest();
    let own = dir.join("notes/2024-budget.md");
    std::fs::write(&own, "mine").unwrap();
    assert!(ingest().contains("unverändert"));

    // A new section would need the name of an own file: nothing is lost.
    std::fs::write(dir.join("notes/002-b.md"), "mine too").unwrap();
    std::fs::write(dir.join("vertrag.md"), "# A\n\nOne.\n\n# B\n\nTwo.\n").unwrap();
    let refused = ingest();
    assert!(refused.starts_with("ERROR: notes/002-b.md"), "{refused}");
    assert!(dir.join("notes/001-a.md").exists());

    std::fs::remove_file(dir.join("notes/002-b.md")).unwrap();
    assert!(ingest().contains("hat sich geändert"));
    assert!(dir.join("notes/002-b.md").exists());
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "mine");
    std::fs::remove_dir_all(&dir).ok();
}

/// A file in another encoding is refused like in `read_file`: replacement
/// characters would stand in every quote from it.
#[test]
fn doc_ingest_refuses_text_that_is_not_utf8() {
    let (dir, tools) = doc_ingest_sandbox("docingest_latin1", "");
    std::fs::write(dir.join("vertrag.md"), b"# K\xfcndigung\n\n3 Monate.\n").unwrap();
    let refused = tools.doc_ingest("vertrag.md", Some("notes")).unwrap();
    assert_eq!(refused, tools.read_file("vertrag.md").unwrap());
    assert!(refused.starts_with("ERROR: ") && refused.contains("UTF-8"));
    assert!(!dir.join("notes").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// A PDF that the library panics on is an error of the tool, not of the agent.
#[cfg(feature = "pdf")]
#[test]
fn an_unsupported_pdf_is_a_soft_error() {
    // Each time one page with one defect.
    let pdf = |media_box: &str, encoding: &str, content: &str| {
        let objects = [
            "<</Type/Catalog/Pages 2 0 R>>".to_string(),
            "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_string(),
            format!(
                "<</Type/Page/Parent 2 0 R{media_box}/Contents 4 0 R\
                 /Resources<</Font<</F1 5 0 R>>>>>>"
            ),
            format!("<</Length {}>>stream\n{content}\nendstream", content.len()),
            format!("<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/{encoding}>>"),
        ];
        let mut file = "%PDF-1.4\n".to_string();
        let mut table = "0000000000 65535 f \n".to_string();
        for (i, object) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", file.len());
            file += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let start = file.len();
        file + &format!(
            "xref\n0 6\n{table}trailer<</Size 6/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n"
        )
    };
    let dir = std::env::temp_dir().join(format!("agentkit_bad_pdf_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let tools = CodingTools::new(dir.to_str().unwrap(), false);
    let page = "/MediaBox[0 0 200 200]";
    let text = "BT /F1 12 Tf (Hi) Tj ET";
    std::fs::write(dir.join("good.pdf"), pdf(page, "WinAnsiEncoding", text)).unwrap();
    assert_eq!(tools.read_pdf("good.pdf").unwrap(), "Hi");
    for (name, content) in [
        ("encoding", pdf(page, "Foo", text)),
        (
            "font",
            pdf(page, "WinAnsiEncoding", "BT /F2 12 Tf (Hi) Tj ET"),
        ),
        ("box", pdf("", "WinAnsiEncoding", text)),
        ("no_font", pdf(page, "WinAnsiEncoding", "BT (Hi) Tj ET")),
    ] {
        let file = format!("{name}.pdf");
        std::fs::write(dir.join(&file), content).unwrap();
        for result in [tools.read_pdf(&file), tools.doc_ingest(&file, None)] {
            let result = result.unwrap();
            assert!(result.starts_with("ERROR: PDF"), "{name}: {result}");
            assert!(result.contains("not supported"), "{name}: {result}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}
