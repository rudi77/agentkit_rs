//! Die Hilfetexte: `agentkit --help` (Kurzfassung) und `agentkit --help all`.

use super::VERSION;

/// Der vollständige Hilfetext (`agentkit --help all`) — als Funktion statt eines
/// direkt gedruckten String-Literals, damit ein Test prüfen kann, dass neue
/// Abschnitte (z. B. `work`) wirklich drin stehen, ohne stdout mitschneiden zu müssen.
///
/// `-s plan` and `-s plain` still parse but are not advertised: `plan` is too
/// easily confused with `--mode plan`, and `plain` is what `--tools none` sets.
pub(super) fn cli_help_text() -> String {
    format!(
        "agentkit {VERSION} — Claude-Code-artiges CLI/TUI für den agentkit-Agenten\n\n\
         AUFRUF:\n  agentkit [OPTIONEN] [AUFTRAG …]\n\n\
         BETRIEBSARTEN:\n  \
           agentkit \"Frage\"        One-shot: Auftrag ausführen, Antwort streamen\n  \
           agentkit                 interaktive Session (REPL)\n  \
           agentkit --tui           interaktives Terminal-UI (nur mit Feature `tui`)\n  \
           agentkit config          Konfiguration prüfen (show|path|init) — ~/.agentkit/config.json\n  \
           agentkit completions SH  Shell-Completion ausgeben (bash|zsh|fish|powershell)\n  \
           agentkit read-pdf FILE   PDF-Text extrahieren auf stdout (kein LLM; Feature `pdf`)\n  \
           agentkit work SUB        work runtime (feature `work`): split a project into work\n  \
                                    items and work through them — outlives the process. SUB is\n  \
                                    one of create|list|run|resume|status|items|events|watch|\n  \
                                    budget|pause|cancel|cleanup|add-items|edit-item|\n  \
                                    delete-item|retry|approve|reject|migrate.\n  \
                                    Details: `agentkit work --help`\n  \
           agentkit viz             Ereignisstrom eines Laufs im Browser ansehen (Feature `viz`):\n  \
                                    Agenten, Verlauf, Kontext, Schwarm-Verkehr, Graph und Work.\n  \
                                    Braucht einen mit `--trace DIR` geschriebenen Trace.\n  \
                                    Details: `agentkit viz --help`\n  \
           agentkit graph SUB       view and maintain the memory (feature `graph`): status|list|\n  \
                                    show|forget|merge|rename|doctor [--repair]|trust|promote\n  \
                                    --user. doctor --repair renames unreadable documents to\n  \
                                    <name>.md.broken (asks first). Details: `agentkit graph --help`\n  \
           agentkit workspace       gespeicherte Workspaces: list | show NAME | delete NAME\n  \
           agentkit checkpoints purge [--all] [-w DIR]\n  \
                                    delete the stored /undo checkpoints of workspace DIR\n  \
                                    (default: .), with --all those of every workspace.\n  \
                                    Persistent undo is opt-in: \"persist_undo\": true in\n  \
                                    config.json\n  \
           agentkit skills SUB      Skills installieren: list | install NAME|PFAD|--all |\n  \
                                    remove NAME | pack DIR. Installierte Skills (~/.agentkit/\n  \
                                    skills) lädt jeder Lauf mit, außer unter --tools\n  \
           agentkit plugins SUB     Plugins (Skills, Befehle, Rollen; nur Text): list | install\n  \
                                    NAME|PFAD|--all | remove | enable | disable NAME | pack DIR.\n  \
                                    Z. B. `agentkit plugins install dokumente`, dann\n  \
                                    `agentkit run dokumente`\n  \
           agentkit mcp-serve       agentkit als MCP-Server auf stdio (für Claude Code, Cursor, …):\n  \
                                    Tool `agentkit` delegiert einen Auftrag; mit --expose-tools\n  \
                                    zusätzlich die Werkzeuge selbst. Optionen wie unten (-w, -y, …)\n  \
           agentkit acp             agentkit als Agent für Editoren mit Agent Client Protocol\n  \
                                    (z. B. Zed); Shell-Freigaben fragt der Editor. Über stdio, oder\n  \
                                    auf einem anderen Rechner: dort `acp --listen ADDR:PORT -w WURZEL`,\n  \
                                    beim Editor `acp --connect HOST:PORT [--dir PFAD]`.\n  \
                                    --permission-timeout DURATION: an approval without an\n  \
                                    answer is denied after this time (default: 5m)\n  \
           agentkit gateway         talk to the agent from Telegram, with approvals as buttons\n  \
                                    and files in both directions (feature `gateway`).\n  \
                                    Details: `agentkit gateway --help`\n  \
           agentkit run NAME        eigener Befehl aus ~/.agentkit/commands/NAME.md (Frontmatter =\n  \
                                    Einstellungen wie --profile, Text = System-Prompt) oder aus\n  \
                                    einem Plugin. Als Symlink (`ln -s agentkit NAME`) geht auch\n  \
                                    `cat log | NAME`; `agentkit run NAME acp` für Editoren\n\n\
         UNIX-PIPE:\n  \
           stdin  = Kontext (per Pipe), wird an die Query angehängt\n  \
           stdout = nur das finale Resultat (bei Pipe/--format json/--print)\n  \
           stderr = Status, Tool-Spur, ReAct-Gedanken, Fehler\n  \
           Exit:  0 Erfolg · 1 Laufzeit · 2 API/Netz · 3 Kontext/Prompt/Anbieter · 4 Format · 124 Timeout\n\n\
         UNIX-WERKZEUG:\n  \
           --tools none|LISTE    none = reiner Modell-Aufruf ohne Werkzeuge (schnell, billig,\n  \
                                 ohne Rückfrage); LISTE = nur diese Werkzeuge, z. B.\n  \
                                 read_file,grep oder read_only\n  \
           --check               Ja/Nein-Prüfung: Exit 0 = ja, 1 = nein; Begründung auf stderr\n  \
           --schema FILE         Antwort als JSON nach JSON-Schema; wo möglich erzwingt der\n  \
                                 Anbieter die Struktur, sonst prüft agentkit und wiederholt\n  \
           --each                jede stdin-Zeile ein eigener Auftrag ({{}} im Prompt = die Zeile),\n  \
                                 Ergebnisse als JSONL in Eingabe-Reihenfolge\n  \
           -j, --jobs N          mit --each: N Aufträge gleichzeitig (Default: 1)\n  \
           --patch               auf einer Kopie arbeiten, Unified Diff auf stdout (git apply)\n  \
           --cache DIR           Ergebnis bei gleichem Auftrag/Modell/Format wiederverwenden\n  \
           --timeout DAUER       Obergrenze der Laufzeit (90, 30s, 5m, 1h) -> sonst Exit 124\n  \
           -f, --file DATEI      Datei mit Namen als Kontext (mehrfach möglich)\n  \
           --image FILE          attach a PNG, JPEG, GIF or WebP image to the prompt (repeatable)\n  \
           -o, --output DATEI    Resultat in DATEI statt auf stdout\n  \
           -q, --quiet           stderr komplett stumm; Shell nur per -y/allow-Liste\n\n\
         OPTIONEN:\n  \
           -w, --workspace DIR   Sandbox-/Arbeitsverzeichnis (Default: .)\n  \
           -s, --strategy S      react | plan_execute (default: react)\n  \
                                 plan_execute: plan first, then one ReAct pass per\n  \
                                 step with a short done check; if the plan turns out\n  \
                                 not to work, the rest is replanned (limited, see profile)\n  \
           --mode M              nachfragen | auto (= -y) | plan: erst nur einen\n  \
                                 Plan erstellen (nur lesende Werkzeuge); im REPL/TUI\n  \
                                 danach umsetzen, anpassen oder verwerfen\n  \
           --skills DIR          Skills-Verzeichnis aktivieren (SKILL.md-Ordner);\n  \
                                 mehrfach angebbar, wird intern mit `;` verkettet\n  \
           --agents DIR          Custom-Sub-Agenten aus *.md laden (subagent_type);\n  \
                                 mehrere Verzeichnisse mit `;`, das letzte gewinnt\n  \
           --agents-only         die Rollen aus --agents ERSETZEN die eingebauten, statt sie\n  \
                                 zu ergänzen (ohne --agents wirkungslos)\n  \
           --session FILE        Verlauf laden/speichern — Resume über Prozessgrenzen\n  \
           --reasoning-effort STUFE  Denktiefe für OpenAI/Azure, z. B. low, medium, high (modellabhängig)\n  \
           --wire-api FORMAT     chat | responses: Leitungsformat des Anbieters openai\n  \
                                 (Default chat; responses = /v1/responses, z. B. für\n  \
                                 Tools mit Denktiefe). Auch OPENAI_WIRE_API\n  \
           --model NAME          Modell wählen: ein Name aus \"models\" in config.json\n  \
                                 (Anbieter + Modell) oder ein roher Modellname\n  \
           --notify              Glocke/Desktop-Meldung bei langen Läufen\n  \
           -c, --continue        jüngste Sitzung dieses Projekts fortsetzen\n  \
           --resume              Sitzung aus der Liste auswählen\n  \
           --ctx DIR             Zustand des Kontext-Managements (ctxman) in DIR statt am\n  \
                                 Default-Ort. Es ist ohne Flag an (Feature `ctxman`):\n  \
                                 Watermarks/GC, expand_context_ref; mit Sitzung liegt der\n  \
                                 Zustand in ~/.agentkit/ctx/<projekt>/<sitzung> und wird mit\n  \
                                 ihr fortgesetzt, ohne Sitzung lebt er nur für den Lauf\n  \
           --no-ctx              kein Kontext-Management in diesem Lauf (dauerhaft: \"ctx\":\n  \
                                 false in config.json oder im Profil). Aus ist es auch mit\n  \
                                 --tools: eine Stufe mit eigener Werkzeugauswahl ist ein Filter\n  \
           --ctx-budget N        Budget des Kontext-Managements in Tokens (Default: 100000):\n  \
                                 daran richten sich Auslagern und Verdichten aus (kein Abbruchkriterium)\n  \
           --ctx-policy FILE     partielles Policy-Overlay (JSON) für --ctx: Watermarks,\n  \
                                 kinds-TTLs, tokenizer (heuristic|o200k|cl100k), max_share, …\n  \
           --ctx-compaction-model NAME  separates (günstiges) LLM nur für Compaction/\n  \
                                 Fact-Extraction (Azure-Deployment- bzw. OpenAI-Modellname)\n  \
           --graph DIR           Projekt-Bundle des Gedächtnisses an anderem Ort. Ohne\n  \
                                 Angabe: <workspace>/.agentkit/graph, angelegt beim ersten\n  \
                                 Merken. Dazu das Benutzer-Wissen in ~/.agentkit/graph.\n  \
                                 Tools: graph_search/-neighbors/-evidence/-remember/\n  \
                                 -promote/-retract; Recall vor jedem Auftrag (Feature `graph`)\n  \
           --graph-readonly      Gedächtnis nur lesen (kein graph_remember/-promote/-retract)\n  \
           --no-graph            kein Gedächtnis in diesem Lauf (dauerhaft: \"graph\": false\n  \
                                 in config.json oder im Profil)\n  \
           --consolidate         am Sitzungsende EIN zusätzlicher Modellaufruf, der aus dem\n  \
                                 Verlauf Aussagen bildet; dauerhaft wird nur, was ein\n  \
                                 Tool-Ergebnis belegt (immer an: \"graph_consolidate\": true\n  \
                                 in config.json). Erst ab fünf Tool-Aufrufen.\n  \
           --graph-scope NAME    Name des Arbeits-Scopes im Gedächtnis; Läufe mit demselben\n  \
                                 Namen sehen ihre vorläufigen Notizen gegenseitig. Ohne\n  \
                                 Angabe: Name der --session-Datei, sonst je Prozess ein eigener\n  \
           --allow-read DIR      zusätzliche NUR-LESBARE Sandbox-Wurzel (mehrfach möglich);\n  \
                                 KEIN -w — die Schreib-Sandbox bleibt eng, nur read_file/\n  \
                                 glob_files/grep dürfen dorthin\n  \
           --protect-paths LISTE  Pfadmuster (kommagetrennt, z. B. 'tests/**,*.lock'), die\n  \
                                 write_file/edit_file für bestehende Dateien ablehnen — auch\n  \
                                 für Sub-Agenten; run_shell nur über naheliegende Schreibwege\n  \
           --add-dir DIR         zusätzliches Arbeitsverzeichnis neben dem Workspace (mehrfach\n  \
                                 möglich): Lesen UND Schreiben erlaubt. Relative Pfade der\n  \
                                 Tools und run_shell bleiben im Workspace (-w). Im REPL/TUI\n  \
                                 auch zur Laufzeit: /add-dir <pfad>\n  \
           --ws NAME             gespeicherten Workspace laden: sein Ordner wird der Workspace\n  \
                                 (wie -w), seine Zusatzverzeichnisse kommen dazu. Speichern\n  \
                                 in einer Sitzung: /workspace save NAME; danach führt\n  \
                                 /add-dir den Eintrag nach. Verwalten: agentkit workspace\n  \
                                 [list | show NAME | delete NAME]\n  \
           --trace DIR           kompletten Ereignisstrom als NDJSON nach DIR mitschreiben\n  \
                                 (z. B. .agentkit/trace) — Datengrundlage für `agentkit viz`.\n  \
                                 ACHTUNG: enthält Dateiinhalte, Shell-Ausgaben und Modell-\n  \
                                 antworten unredigiert, also möglicherweise Geheimnisse\n  \
           --usage-file DATEI    nach einem One-shot-Lauf (auch -p, --each, --patch) nur den\n  \
                                 gemessenen Token-Verbrauch als JSON nach DATEI schreiben:\n  \
                                 Modell, input/cached_input/output_tokens, alle Agenten\n  \
                                 zusammen. Ohne Inhalte — für Kostenabrechnung ohne Trace.\n  \
                                 Kompaktierungs-Calls zählen mit. Endet der Lauf vor\n  \
                                 dem Schreiben, fehlt die Datei (eine alte wird gelöscht)\n  \
           --provider P          auto | azure | openai | openai/responses | anthropic | demo (Default: auto)\n  \
           --demo                Demo-Modus erzwingen (netzfrei)\n  \
           --max-steps N         Max. Loop-Schritte (Default: 600)\n  \
           --token-limit N       Verbrauchs-Budget: abbrechen, sobald die gemessenen Tokens (ein + aus,\n  \
                                 alle Agenten zusammen) N übersteigen (Exit 1)\n  \
           --hooks FILE          Hook-Datei (JSON) für Shell-Kommandos bei session_start,\n  \
                                 session_end, user_prompt und stop sowie vor und nach\n  \
                                 Aufrufen von Coding-, MCP- und Graph-Tools. Exit 2 blockiert\n  \
                                 Prompts oder Tool-Aufrufe. Nach einem Aufruf ergänzt Exit 2\n  \
                                 das Ergebnis. Zusätzlich wird ~/.agentkit/hooks.json immer geladen\n  \
           --sandbox             Linux only (Landlock, kernel 6.2+): shell commands may write\n  \
                                 only to the workspace, --add-dir dirs and a private temp\n  \
                                 dir. Exit 3 when the sandbox is unavailable\n  \
           --sandbox-no-tcp      --sandbox (kernel 6.7+) and no TCP bind or connect for\n  \
                                 these commands. UDP and Unix sockets stay open.\n  \
                                 Exit 3 when unavailable\n  \
           --verify              vor der finalen Antwort einen ausgeführten Check verlangen\n  \
           --shell-timeout N     Timeout je run_shell-Befehl in Sekunden (Default: 120)\n  \
           --no-subagents        disable the 'task' tool and the 'swarm' tool (wins over\n  \
                                 --swarm and the config)\n  \
           --swarm               das 'swarm'-Tool dazugeben: der Agent kann zur Laufzeit\n  \
                                 einen Schwarm aus mehreren Agenten bilden (dauerhaft:\n  \
                                 \"swarm\": true in config.json oder im Profil)\n  \
           --no-swarm            das 'swarm'-Tool nicht dazugeben (der Default; hebt die\n  \
                                 Config auf)\n  \
           --swarm-spec FILE     prescribe a part of every swarm, e.g.\n  \
                                 {{\"topologie\": \"baum\"}}: a JSON file with the keys of the\n  \
                                 'swarm' tool. It wins over the model. Implies --swarm\n  \
           --no-project-instructions  AGENTS.md nicht laden (weder Prompt noch Leitplanken)\n  \
           -y, --yes             Shell-Befehle ohne Rückfrage ausführen\n  \
           --steps               Schritt-Grenzen anzeigen\n  \
           --no-color            Farbausgabe aus\n  \
           -p, --print           One-shot: nur finale Antwort ausgeben\n  \
           --format T            text | json | stream-json (json: erzwingt + validiert\n  \
                                 strukturierten Output; stream-json: jedes Ereignis als\n  \
                                 JSON-Zeile auf stdout, zum Schluss ein result-Datensatz)\n  \
           --dry-run             zerstörerische Schreibvorgänge blockieren (nur stderr-Log)\n  \
           --max-context N       Obergrenze für den Auftrag samt stdin und -f-Dateien in Tokens\n  \
                                 (Default: 128000), vor dem Lauf geschätzt -> sonst Exit 3\n  \
           --json-retries N      Versuche für gültiges JSON (Default: 3) -> sonst Exit 4\n  \
           --mcp-config FILE     MCP-Server aus .mcp.json laden (sonst Auto-Discovery)\n  \
           --mcp NAME            nur diesen MCP-Server aktiv (mehrfach möglich)\n  \
           --no-mcp              MCP komplett deaktivieren\n  \
           --system TEXT         agenten-spezifischer Zusatz-System-Prompt (Pipe-Stage)\n  \
           --system-file FILE    System-Prompt aus Datei (überschreibt --system)\n  \
           --profile FILE        Config-Bündel je Agent (JSON oder Befehlsdatei .md); Flags gewinnen\n  \
           --tui                 Terminal-UI (nur mit Feature `tui`)\n  \
           --repl                interaktive Session erzwingen (auch bei gepiptem stdin; scriptbar)\n  \
           --upgrade [X.Y.Z]     Selbst-Update (Feature `upgrade`): ohne Angabe die neueste\n  \
                                 Release-Version, mit Angabe (auch `vX.Y.Z`) genau diese —\n  \
                                 auch ein Downgrade. Ersetzt die laufende Binary\n  \
           -h, --help / -V, --version\n\n\
         HUMAN-IN-THE-LOOP: Im REPL/TUI stellt der Agent eine Rückfrage einfach als Antwort und\n  \
           beendet seinen Zug; deine nächste Eingabe beantwortet sie, und er macht mit vollem\n  \
           Gesprächsverlauf weiter — kein Sonderwerkzeug nötig. `--repl` macht die Session scriptbar\n  \
           (Kommandos + Folge-Antworten via stdin).\n\n\
         MCP: .mcp.json im Format {{\"mcpServers\": {{name: {{command, args, env, disabled}}}}}}.\n  \
           Tools erscheinen namespaced als mcp__<server>__<tool>. Im REPL/TUI live umschaltbar.\n\n\
         LLM-AUSWAHL (ohne --demo): AZURE_OPENAI_* -> Azure, OPENAI_API_KEY oder OPENAI_BASE_URL\n  \
           -> OpenAI(-kompatibel), ANTHROPIC_API_KEY -> Anthropic, sonst Demo (headless: Exit 3).\n  \
           Lokale Server (Ollama, LM Studio, vLLM, …):\n  \
           OPENAI_BASE_URL=http://localhost:11434/v1 + OPENAI_MODEL setzen; API-Key optional."
    )
}

/// Die Kurzfassung für `agentkit --help`: Betriebsarten und die Optionen des
/// Alltags. Alles Weitere steht in [`cli_help_text`] (`agentkit --help all`).
pub(super) fn cli_help_kurz() -> String {
    format!(
        "agentkit {VERSION} — Claude-Code-artiges CLI/TUI für den agentkit-Agenten\n\n\
         AUFRUF:\n  agentkit [OPTIONEN] [AUFTRAG …]\n\n\
         BETRIEBSARTEN:\n  \
           agentkit \"Frage\"        One-shot: Auftrag ausführen, Antwort streamen\n  \
           agentkit                 interaktive Session (REPL); /help zeigt die Befehle\n  \
           agentkit --tui           interaktives Terminal-UI (nur mit Feature `tui`)\n  \
           agentkit work SUB        langes Vorhaben, überlebt den Prozess: `agentkit work --help`\n  \
           agentkit viz             einen mit --trace geschriebenen Lauf im Browser ansehen\n  \
           agentkit config          Konfiguration prüfen (show|path|init)\n\n\
         HÄUFIGE OPTIONEN:\n  \
           -w, --workspace DIR   Sandbox-/Arbeitsverzeichnis (Default: .)\n  \
           -y, --yes             Shell-Befehle ohne Rückfrage ausführen\n  \
           --mode M              nachfragen | auto (= -y) | plan (erst planen, dann freigeben)\n  \
           -s, --strategy S      react (Default) | plan_execute (planen, dann Schritt für Schritt)\n  \
           -c, --continue        jüngste Sitzung dieses Projekts fortsetzen\n  \
           --resume              Sitzung aus der Liste auswählen\n  \
           --model NAME          Modell überschreiben\n  \
           --provider P          auto | azure | openai | openai/responses | anthropic | demo (Default: auto)\n  \
           --demo                Demo-Modus erzwingen (netzfrei, ohne API-Key)\n  \
           -p, --print           One-shot: nur die finale Antwort auf stdout (für Pipes)\n  \
           --format T            text | json | stream-json\n  \
           -f, --file DATEI      Datei als Kontext mitgeben (mehrfach möglich)\n  \
           --dry-run             zerstörerische Schreibvorgänge blockieren\n  \
           --trace DIR           Ereignisstrom mitschreiben — Grundlage für `agentkit viz`\n  \
           --upgrade [X.Y.Z]     Selbst-Update (Feature `upgrade`)\n  \
           -h, --help / -V, --version\n\n\
         Kontext-Management, Gedächtnis (Wissensgraph), Sub-Agenten und Sitzungen laufen\n\
         ohne Option mit.\n\n\
         ALLES WEITERE: `agentkit --help all` — sämtliche Optionen, Unterkommandos (graph,\n\
         skills, plugins, mcp-serve, acp, run, …), die Unix-Werkzeug-Optionen und Exit-Codes."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::pruefe_golden;

    /// Der Hilfetext muss den `work`-Abschnitt tragen — sonst weiß niemand ohne
    /// `--features work`-Build, dass es das Verb gibt.
    #[test]
    fn cli_help_text_enthaelt_work_abschnitt() {
        let text = cli_help_text();
        assert!(text.contains("agentkit work"));
        assert!(text.contains("agentkit work --help"));
    }

    /// Der Hilfetext muss `--upgrade` erwähnen — sonst weiß niemand ohne
    /// Blick in den Quellcode, dass es den Selbst-Update gibt.
    #[test]
    fn cli_help_text_enthaelt_upgrade_option() {
        assert!(cli_help_text().contains("--upgrade"));
    }

    /// Die Kurzhilfe (`agentkit --help`) muss den Weg zur vollständigen nennen
    /// und `--upgrade` tragen — der Release-Smoke-Test sucht es in `--help`.
    #[test]
    fn kurzhilfe_verweist_auf_die_vollstaendige() {
        let kurz = cli_help_kurz();
        assert!(kurz.contains("agentkit --help all"));
        assert!(kurz.contains("--upgrade"));
        assert!(kurz.contains("agentkit work --help"));
        assert!(
            kurz.lines().count() < cli_help_text().lines().count() / 3,
            "die Kurzhilfe soll kurz bleiben"
        );
    }

    /// Ersetzt die Versionsnummer im Kopf der Hilfe, damit ein Versions-Bump
    /// die Fixtures nicht bricht.
    fn ohne_version(text: &str) -> String {
        text.replacen(&format!("agentkit {VERSION} "), "agentkit <VERSION> ", 1)
    }

    // `println!` hängt ein `\n` an: die Fixture ist genau das, was die
    // Binary auf stdout schreibt.
    #[test]
    fn golden_hilfe_kurz() {
        pruefe_golden(
            "hilfe_kurz.txt",
            &ohne_version(&format!("{}\n", cli_help_kurz())),
            include_str!("golden/hilfe_kurz.txt"),
        );
    }

    #[test]
    fn golden_hilfe_alle() {
        pruefe_golden(
            "hilfe_alle.txt",
            &ohne_version(&format!("{}\n", cli_help_text())),
            include_str!("golden/hilfe_alle.txt"),
        );
    }
}
