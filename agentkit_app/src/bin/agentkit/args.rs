//! Kommandozeile und Profil → [`Args`]: Optionslisten, Normalisierung, Parser.

use agentkit::{
    run_strategy_from_str, strategy_from_str, ExitCode, OutputFormat, RunStrategy, Strategy,
};

use super::PLUGIN_DIR_KEY;

#[derive(Clone)]
pub(super) struct Args {
    pub(super) prompt: String,
    pub(super) workspace: String,
    pub(super) strategy: Strategy,
    /// Wie der Auftrag ausgeführt wird (`-s plan_execute` → Phasen-Treiber);
    /// `strategy` daneben bleibt das Preamble der einzelnen Läufe.
    pub(super) run_strategy: RunStrategy,
    pub(super) skills: Option<String>,
    pub(super) agents: Option<String>,
    /// `--agents-only`: geladene Rollen ERSETZEN die eingebauten.
    pub(super) agents_only: bool,
    /// Der Lauf ist der Befehl eines Plugins (dessen Verzeichnis): dann zählen
    /// von den installierten Skills nur die dieses Plugins. `find_command`
    /// trägt es über das Profil ein (`PLUGIN_DIR_KEY`). Ein eigenes Profil
    /// könnte den Schlüssel auch setzen; es bekäme damit nur, was `skills`
    /// ohnehin erlaubt, nämlich ein anderes Skill-Verzeichnis.
    pub(super) plugin_dir: Option<String>,
    /// `--sub-rules TEXT`: wenige Sätze, die für jeden Sub-Agenten gelten.
    pub(super) sub_rules: Option<String>,
    pub(super) memory: Option<String>,
    pub(super) provider: String,
    pub(super) demo: bool,
    pub(super) max_steps: usize,
    /// Selbstverifikation vor der finalen Antwort (`--verify`).
    pub(super) verify: bool,
    /// Timeout (Sekunden) für run_shell (`--shell-timeout`, Default 120).
    pub(super) shell_timeout: u64,
    pub(super) no_subagents: bool,
    /// Das `swarm`-Tool abschalten (`--no-swarm`).
    pub(super) no_swarm: bool,
    /// Projekt-Instruktionen (`AGENTS.md`) laden (`--no-project-instructions`
    /// setzt es auf `false`) — siehe
    /// [`agentkit::CodingAgentConfig::project_instructions`].
    pub(super) project_instructions: bool,
    pub(super) yes: bool,
    pub(super) steps: bool,
    pub(super) no_color: bool,
    pub(super) print_mode: bool,
    pub(super) tui: bool,
    /// REPL erzwingen (auch bei gepiptem stdin) — scriptbare interaktive Session inkl. HITL.
    pub(super) repl: bool,
    // Unix-Pipe-Optionen.
    pub(super) format: OutputFormat,
    pub(super) dry_run: bool,
    pub(super) max_context: usize,
    pub(super) json_retries: u32,
    // MCP-Optionen.
    pub(super) mcp_config: Option<String>,
    /// Allowlist: nur diese Server aktiv (leer = alle nicht-`disabled` aus der Config).
    pub(super) mcp_enable: Vec<String>,
    pub(super) no_mcp: bool,
    /// Agenten-spezifischer Zusatz-System-Prompt (aus `--system`/`--system-file`/`--profile`).
    pub(super) system: Option<String>,
    /// Session-Datei: Verlauf wird daraus geladen und nach jedem Auftrag dorthin
    /// gespeichert — Resume über Prozessgrenzen (One-shot-Ketten UND REPL).
    pub(super) session: Option<String>,
    /// `--continue`/`-c`: die jüngste automatisch gespeicherte Sitzung dieses
    /// Projekts fortsetzen (statt `--session <datei>` von Hand).
    pub(super) continue_last: bool,
    /// `--notify`: Glocke + Desktop-Meldung, wenn ein langer Auftrag fertig
    /// ist oder eine Freigabe wartet.
    pub(super) notify: bool,
    /// `--model NAME`: überschreibt das Modell aus der Umgebung. Wird vor dem
    /// Bauen des LLM auf `OPENAI_MODEL` bzw. `AZURE_OPENAI_DEPLOYMENT`
    /// abgebildet — derselbe Weg, den auch `~/.agentkit/config.json` nimmt,
    /// statt ein zweites Modell-Konzept einzuführen.
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    /// `--resume`: die Sitzungen dieses Projekts auflisten und auswählen lassen.
    /// Nimmt bewusst KEINEN Pfad — dafür gibt es `--session <datei>`.
    pub(super) resume: bool,
    /// ctxman-Zustandsverzeichnis (`--ctx DIR`, nur mit Feature `ctxman`): aktiviert
    /// das volle Context-Management (Watermarks/GC/Externalisierung + Snapshot-Resume).
    pub(super) ctx: Option<String>,
    /// `--no-ctx`: kein Kontext-Management in diesem Lauf (auch: `"ctx": false`
    /// in config.json oder im Profil).
    #[cfg_attr(not(feature = "ctxman"), allow(dead_code))]
    pub(super) no_ctx: bool,
    /// Modell-Kontext-Budget B für ctxman (Tokens).
    pub(super) ctx_budget: u32,
    /// Partielles Policy-Overlay als JSON-Datei (`--ctx-policy FILE`).
    pub(super) ctx_policy: Option<String>,
    /// Separates Compaction-LLM (`--ctx-compaction-model NAME` — Azure-Deployment
    /// bzw. OpenAI-Modellname aus derselben Provider-Umgebung).
    pub(super) ctx_compaction_model: Option<String>,
    /// Graph-Verzeichnis (`--graph DIR`, nur mit Feature `graph`): schaltet den
    /// Wissensgraphen frei (graph_search/-neighbors/-evidence/-remember/-promote).
    pub(super) graph: Option<String>,
    /// `--graph-readonly`: der Agent darf den Graphen lesen, aber nicht schreiben.
    pub(super) graph_readonly: bool,
    /// `--consolidate`: am Sitzungsende macht ein zusätzlicher Modellaufruf aus
    /// dem Verlauf Aussagen (auch: `"graph_consolidate": true` in config.json).
    #[cfg_attr(not(feature = "graph"), allow(dead_code))]
    pub(super) consolidate: bool,
    /// `--no-graph`: kein Gedächtnis in diesem Lauf — weder Tools noch Recall.
    #[cfg_attr(not(feature = "graph"), allow(dead_code))]
    pub(super) no_graph: bool,
    /// Schlüssel für ein Bundle am Default-Ort; gesetzt von [`resolve_graph`]
    /// zusammen mit `graph`, nie von der Kommandozeile.
    #[cfg_attr(not(feature = "graph"), allow(dead_code))]
    pub(super) graph_owner_key: Option<String>,
    /// `--graph-scope ID`: Arbeits-Scope des Graphen. Läufe mit derselben ID
    /// teilen ihr vorläufiges Wissen; ohne Angabe bekommt jeder Lauf einen
    /// eigenen (siehe `graph_run_id`).
    pub(super) graph_scope: Option<String>,
    /// `--protect-paths MUSTER[,MUSTER…]`: Pfade, die `write_file`/`edit_file`
    /// nicht anfassen dürfen (siehe [`agentkit::CodingTools::with_protected_paths`]).
    pub(super) protect_paths: Vec<String>,
    /// `--allow-read DIR` (wiederholbar): zusätzliche NUR-LESBARE Sandbox-Wurzeln
    /// (siehe [`agentkit::CodingTools::with_read_roots`]). Bewusst read-only statt
    /// den Workspace (`-w`) weiter zu fassen — die Schreib-Sandbox soll eng
    /// bleiben. Öffnet keine neue Angriffsfläche: `run_shell` ist ohnehin nicht
    /// pfadbeschränkt, eine Shell in der Sandbox konnte diese Dateien schon immer
    /// per `cat`/`type` lesen.
    pub(super) allow_read: Vec<String>,
    /// `--add-dir DIR` (wiederholbar): zusätzliche Arbeitsverzeichnisse neben
    /// dem Workspace, in denen gelesen UND geschrieben werden darf (siehe
    /// [`agentkit::CodingTools::add_dir`]). Im REPL/TUI auch zur Laufzeit per
    /// `/add-dir`.
    pub(super) add_dirs: Vec<String>,
    /// `--ws NAME`: der gespeicherte Workspace, aus dem `workspace` und die
    /// ersten `add_dirs` stammen (siehe [`agentkit::workspaces`]).
    pub(super) ws_name: Option<String>,
    /// Trace-Verzeichnis (`--trace DIR`): schreibt den kompletten Ereignisstrom
    /// des Laufs als NDJSON dorthin — die Datengrundlage für `agentkit viz`.
    /// Ohne dieses Flag entsteht KEINE Datei (siehe `agentkit::trace`).
    pub(super) trace: Option<String>,
    /// `--usage-file DATEI`: schreibt nach dem Lauf NUR den gemessenen
    /// Token-Verbrauch als JSON dorthin — ohne Inhalte, anders als `--trace`.
    /// Für Kostenabrechnung, wo ein Trace wegen seiner Inhalte nicht entstehen soll.
    pub(super) usage_file: Option<String>,
    /// `--token-limit N`: bricht den Lauf ab, sobald die GEMESSENEN Tokens
    /// (Eingabe + Ausgabe, alle Agenten zusammen) N übersteigen. `None` = kein
    /// Limit.
    pub(super) token_limit: Option<u64>,
    /// `--hooks FILE`: zusätzliche Hook-Datei (siehe `agentkit::hooks`). Wird
    /// als `AGENTKIT_HOOKS` in die Umgebung gelegt — daraus lesen alle
    /// Bauwege der Coding-Tools.
    pub(super) hooks: Option<String>,
    // Unix-Werkzeug-Optionen (siehe `run_job`/`run_each`).
    /// `--format stream-json`: jedes Ereignis als JSON-Zeile auf stdout, zum
    /// Schluss ein `result`-Datensatz. Ein eigenes Feld statt einer weiteren
    /// [`OutputFormat`]-Variante: die Enum ist öffentliche API, und
    /// agentkit-work matcht sie erschöpfend.
    pub(super) stream_json: bool,
    /// `--tools none|NAME,…`: `none` = ein reiner Modell-Aufruf ohne Werkzeuge,
    /// eine Liste = nur diese Werkzeuge (`read_only` und Claude-Code-Namen wie
    /// bei Rollen, siehe [`agentkit::parse_tools_field`]). `None` = alle.
    pub(super) tools: Option<String>,
    /// `--check`: Ja/Nein-Prüfung — Exit 0 bei Ja, 1 bei Nein, Begründung auf stderr.
    pub(super) check: bool,
    /// `--schema FILE`: Antwort als JSON nach diesem Schema (erzwingt JSON-Ausgabe).
    pub(super) schema: Option<String>,
    /// `--each`: jede stdin-Zeile ist ein eigener Auftrag, Ausgabe als JSONL.
    pub(super) each: bool,
    /// `-j N`: so viele `--each`-Aufträge gleichzeitig (Default 1).
    pub(super) jobs: usize,
    /// `--patch`: auf einer Kopie arbeiten und einen Unified Diff ausgeben.
    pub(super) patch: bool,
    /// `--cache DIR`: Ergebnisse gleicher Aufträge wiederverwenden.
    pub(super) cache: Option<String>,
    /// `--timeout DAUER`: Obergrenze der Laufzeit, danach Exit 124.
    pub(super) timeout: Option<std::time::Duration>,
    /// `-f DATEI` (wiederholbar): Dateien mit Namen als Kontext.
    pub(super) files: Vec<String>,
    /// `-o DATEI`: das Resultat in diese Datei statt auf stdout.
    pub(super) output: Option<String>,
    /// `-q`: stderr komplett stumm (Exit-Code trägt die Information).
    pub(super) quiet: bool,
}

impl Args {
    /// Setzt BEIDE Strategie-Felder aus einem Konfigurationswert: das Preamble
    /// (`strategy`) und den Ausführungs-Treiber (`run_strategy`). Eine Stelle
    /// für Flag und Profil, damit die zwei Felder nicht auseinanderlaufen —
    /// z. B. muss ein explizites `--react` ein `"strategy": "plan_execute"`
    /// aus dem Profil vollständig überstimmen.
    fn set_strategy(&mut self, value: &str) {
        self.strategy = strategy_from_str(value);
        self.run_strategy = run_strategy_from_str(value);
    }

    /// `--format`-Wert: `text`, `json` oder `stream-json`.
    fn set_format(&mut self, value: &str) {
        self.stream_json = matches!(
            value.trim().to_lowercase().as_str(),
            "stream-json" | "stream_json"
        );
        self.format = parse_format(value);
    }

    /// `--tools none` (oder leer): gar keine Werkzeuge, ein reiner Modell-Aufruf.
    pub(super) fn tools_none(&self) -> bool {
        self.tools
            .as_deref()
            .is_some_and(|t| t.trim().is_empty() || t.trim().eq_ignore_ascii_case("none"))
    }

    /// Antwortet der Lauf als JSON? (`--format json`, `--schema`, `--check`)
    pub(super) fn structured(&self) -> bool {
        self.format == OutputFormat::Json || self.schema.is_some() || self.check
    }

    #[cfg(test)]
    pub(super) fn parse(argv: &[String]) -> Args {
        Args::try_parse_with(argv, None).expect("gültige Argumente")
    }

    /// Wie [`Args::try_parse_with`], aber ein Fehler beendet den Prozess mit
    /// Exit 3 — ein Tippfehler in `--dry-run` darf nicht zu einem Lauf OHNE
    /// den Schutz führen, den der Nutzer verlangt hat.
    pub(super) fn parse_with(argv: &[String], base: Option<&serde_json::Value>) -> Args {
        Args::try_parse_with(argv, base).unwrap_or_else(|e| {
            eprintln!("[ERROR] {e}\n        Alle Optionen: agentkit --help");
            std::process::exit(ExitCode::ContextError.code());
        })
    }

    /// Wie `parse`, mit einem Basis-Profil darunter — ein eigener Befehl
    /// (`agentkit run NAME`, Symlink), dessen Werte `--profile` und explizite
    /// Flags überstimmen.
    ///
    /// `Err` bei einer unbekannten Option, einem fehlenden oder einem nicht
    /// lesbaren Wert — nichts davon wird still durch einen Default ersetzt.
    fn try_parse_with(argv: &[String], base: Option<&serde_json::Value>) -> Result<Args, String> {
        let mut a = Args {
            prompt: String::new(),
            workspace: ".".to_string(),
            strategy: Strategy::React,
            run_strategy: RunStrategy::Direct(Strategy::React),
            skills: None,
            agents: None,
            agents_only: false,
            plugin_dir: None,
            sub_rules: None,
            memory: None,
            // Default aus der Umgebung (gespeist u. a. aus `"provider"` in
            // `~/.agentkit/config.json`); `--provider` überschreibt ihn weiterhin.
            provider: std::env::var("AGENTKIT_PROVIDER").unwrap_or_else(|_| "auto".to_string()),
            demo: false,
            max_steps: 600,
            verify: false,
            shell_timeout: 120,
            no_subagents: false,
            no_swarm: false,
            project_instructions: true,
            yes: false,
            steps: false,
            no_color: false,
            print_mode: false,
            tui: false,
            repl: false,
            format: OutputFormat::Text,
            dry_run: false,
            max_context: 128_000,
            json_retries: 3,
            mcp_config: None,
            mcp_enable: Vec::new(),
            no_mcp: false,
            system: None,
            session: None,
            model: None,
            reasoning_effort: None,
            notify: false,
            continue_last: false,
            resume: false,
            ctx: None,
            no_ctx: false,
            ctx_budget: 100_000,
            ctx_policy: None,
            ctx_compaction_model: None,
            graph: None,
            graph_readonly: false,
            consolidate: false,
            no_graph: false,
            graph_owner_key: None,
            graph_scope: None,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            add_dirs: Vec::new(),
            ws_name: None,
            trace: None,
            usage_file: None,
            token_limit: None,
            hooks: None,
            tools: None,
            check: false,
            schema: None,
            each: false,
            jobs: 1,
            patch: false,
            cache: None,
            timeout: None,
            files: Vec::new(),
            output: None,
            quiet: false,
            stream_json: false,
        };
        // `--flag=value` in zwei Tokens aufspalten und `--` als Ende-der-Optionen-Marker
        // respektieren (GNU/POSIX): so greifen `--workspace=/tmp` und Prompts, die mit
        // `-` beginnen (`agentkit -- "-n als Text"`).
        let norm = normalize_args(argv);
        // Profil ZUERST anwenden (Basis), damit explizite Flags danach gewinnen.
        if let Some(v) = base {
            apply_profile_value(&mut a, v);
        }
        if let Some(path) = find_flag_value(&norm, "--profile") {
            apply_profile(&mut a, &path);
        }
        let mut prompt: Vec<String> = Vec::new();
        let mut it = norm.iter().peekable();
        let mut literal = false; // alles nach `--` ist wörtlicher Auftrag
                                 // `--skills` ist als einziges Flag mehrfach angebbar und verkettet seine
                                 // Werte. Gegenüber dem PROFIL muss es sich trotzdem verhalten wie jedes
                                 // andere Flag: ersetzen, nicht anhängen. Ohne diese Merker-Variable hinge
                                 // die erste `--skills`-Angabe an den Profilwert an, und der ließe sich
                                 // über die Kommandozeile gar nicht mehr abwählen.
        let mut skills_von_flag = false;
        while let Some(arg) = it.next() {
            if literal {
                prompt.push(arg.clone());
                continue;
            }
            if arg == "--" {
                literal = true;
                continue;
            }
            let mut take = || {
                it.next()
                    .cloned()
                    .ok_or_else(|| format!("Option {arg} braucht einen Wert."))
            };
            match arg.as_str() {
                "-w" | "--workspace" => a.workspace = take()?,
                "-s" | "--strategy" => a.set_strategy(&take()?),
                "--skills" => {
                    // Mehrfach angebbar: Werte intern mit `;` verketten (Skills::new
                    // erschließt mehrere Wurzelverzeichnisse getrennt durch `;`).
                    // Verkettet wird aber nur mit VORHERIGEN `--skills`-Flags — ein
                    // Profilwert wird von der ersten Angabe ersetzt.
                    let v = take()?;
                    a.skills = Some(match a.skills.take() {
                        Some(prev) if skills_von_flag => format!("{prev};{v}"),
                        _ => v,
                    });
                    skills_von_flag = true;
                }
                "--agents" => a.agents = Some(take()?),
                "--agents-only" => a.agents_only = true,
                "--sub-rules" => a.sub_rules = Some(take()?),
                "--memory" => a.memory = Some(take()?),
                "--provider" => a.provider = take()?,
                "--max-steps" => a.max_steps = parse_zahl(arg, &take()?)?,
                "--verify" => a.verify = true,
                "--shell-timeout" => a.shell_timeout = parse_zahl(arg, &take()?)?,
                "--plan" => a.set_strategy("plan"),
                "--mode" => {
                    let wert = take()?;
                    match agentkit::SessionMode::parse(&wert) {
                        Some(agentkit::SessionMode::Plan) => a.set_strategy("planning"),
                        Some(agentkit::SessionMode::Auto) => a.yes = true,
                        Some(agentkit::SessionMode::Ask) => a.yes = false,
                        None => {
                            return Err(format!(
                                "--mode '{wert}' unbekannt (nachfragen | auto | plan)."
                            ))
                        }
                    }
                }
                "--plain" => a.set_strategy("plain"),
                "--react" => a.set_strategy("react"),
                "--demo" => a.demo = true,
                "--no-subagents" => a.no_subagents = true,
                "--no-swarm" => a.no_swarm = true,
                "--no-project-instructions" => a.project_instructions = false,
                "-y" | "--yes" => a.yes = true,
                "--steps" => a.steps = true,
                "--no-color" => a.no_color = true,
                "-p" | "--print" => a.print_mode = true,
                "--tui" => a.tui = true,
                "--repl" => a.repl = true, // REPL erzwingen (auch bei gepiptem stdin)
                "--format" => {
                    let v = take()?;
                    if !format_gueltig(&v) {
                        return Err(format!(
                            "--format: unbekanntes Format »{v}« — gültig: text, json, stream-json."
                        ));
                    }
                    a.set_format(&v)
                }
                "--dry-run" => a.dry_run = true,
                "--max-context" => a.max_context = parse_zahl(arg, &take()?)?,
                "--json-retries" => a.json_retries = parse_zahl(arg, &take()?)?,
                "--mcp-config" => a.mcp_config = Some(take()?),
                "--mcp" => {
                    let name = take()?;
                    if !name.is_empty() {
                        a.mcp_enable.push(name);
                    }
                }
                "--no-mcp" => a.no_mcp = true,
                "--session" => a.session = Some(take()?),
                "--model" => a.model = Some(take()?),
                "--reasoning-effort" => {
                    let effort = take()?;
                    if effort.trim().is_empty() {
                        return Err("--reasoning-effort braucht eine Stufe".into());
                    }
                    a.reasoning_effort = Some(effort.trim().to_owned());
                }
                "--notify" => a.notify = true,
                "--continue" | "-c" => a.continue_last = true,
                // `--resume` nimmt optional einen Pfad: das nächste Token gehört
                // nur dazu, wenn es kein weiteres Flag ist.
                // `--resume <datei>` ist nichts anderes als `--session <datei>`;
                // ohne Pfad die Auswahlliste.
                "--resume" => match it.peek().filter(|s| !s.starts_with('-')) {
                    Some(p) => {
                        a.session = Some((*p).clone());
                        it.next();
                    }
                    None => a.resume = true,
                },
                "--ctx" => a.ctx = Some(take()?),
                "--no-ctx" => a.no_ctx = true,
                "--ctx-budget" => a.ctx_budget = parse_zahl(arg, &take()?)?,
                "--ctx-policy" => a.ctx_policy = Some(take()?),
                "--ctx-compaction-model" => a.ctx_compaction_model = Some(take()?),
                "--graph" => a.graph = Some(take()?),
                "--graph-readonly" => a.graph_readonly = true,
                "--no-graph" => a.no_graph = true,
                "--consolidate" => a.consolidate = true,
                "--graph-scope" => a.graph_scope = Some(take()?),
                "--protect-paths" => {
                    a.protect_paths = take()?
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                }
                "--allow-read" => {
                    let dir = take()?;
                    if !dir.is_empty() {
                        a.allow_read.push(dir);
                    }
                }
                "--add-dir" => a.add_dirs.push(take()?),
                "--ws" => a.ws_name = Some(take()?),
                "--trace" => a.trace = Some(take()?),
                "--usage-file" => a.usage_file = Some(take()?),
                "--token-limit" => {
                    a.token_limit = Some(parse_zahl(arg, &take()?)?).filter(|n| *n > 0)
                }
                "--hooks" => a.hooks = Some(take()?),
                "--tools" => a.tools = Some(take()?),
                "--check" => a.check = true,
                "--schema" => a.schema = Some(take()?),
                "--each" => a.each = true,
                "-j" | "--jobs" => a.jobs = parse_zahl::<usize>(arg, &take()?)?.max(1),
                "--patch" => a.patch = true,
                "--cache" => a.cache = Some(take()?),
                "--timeout" => {
                    let v = take()?;
                    a.timeout = Some(parse_duration(&v).ok_or_else(|| {
                        format!("--timeout: ungültige Dauer »{v}« (z. B. 90, 30s, 5m, 1h).")
                    })?);
                }
                "-f" | "--file" => {
                    let f = take()?;
                    if !f.is_empty() {
                        a.files.push(f);
                    }
                }
                "-o" | "--output" => a.output = Some(take()?),
                "-q" | "--quiet" => a.quiet = true,
                // `-j8` wie bei make/xargs, ohne Leerzeichen.
                other if other.starts_with("-j") && other[2..].parse::<usize>().is_ok() => {
                    a.jobs = parse_jobs(&other[2..])
                }
                "--system" => a.system = Some(take()?),
                "--system-file" => match std::fs::read_to_string(take()?) {
                    Ok(s) => a.system = Some(s),
                    Err(e) => eprintln!("[WARN] --system-file nicht lesbar: {e}"),
                },
                // Bereits vor der Schleife angewandt — hier nur den Wert konsumieren.
                "--profile" => {
                    take()?;
                }
                // Abbruch statt Warnung: wer `--dry-rnu` tippt, bekäme sonst
                // einen Lauf OHNE den verlangten Schutz — und Exit 0. Ein
                // einzelnes `-` und negative Zahlen (`rechne -5 + 3`) bleiben
                // Auftragstext.
                other
                    if other.starts_with('-')
                        && other.len() > 1
                        && other.parse::<f64>().is_err() =>
                {
                    return Err(unbekannte_option(other));
                }
                other => prompt.push(other.to_string()),
            }
        }
        a.prompt = prompt.join(" ");
        // Ohne Werkzeuge gibt es nichts zu planen und nichts zu begründen: ein
        // ReAct- oder Plan-Preamble würde von Tools reden, die es nicht gibt.
        if a.tools_none() {
            a.set_strategy("plain");
        }
        a.provider = a.provider.trim().to_lowercase();
        if !PROVIDER.contains(&a.provider.as_str()) {
            return Err(format!(
                "Unbekannter Anbieter »{}« — gültig: {}.",
                a.provider,
                PROVIDER.join(", ")
            ));
        }
        if let Some(name) = a.ws_name.clone() {
            a.lade_workspace(&name)?;
        }
        Ok(a)
    }

    /// `--ws NAME`: der gespeicherte Workspace bestimmt den Ordner (`-w`) und
    /// stellt seine Zusatzverzeichnisse vor die per `--add-dir` genannten.
    ///
    /// Ein Workspace, dessen Ordner es nicht mehr gibt, ist ein Fehler — sonst
    /// legte der Start ihn stillschweigend leer wieder an.
    fn lade_workspace(&mut self, name: &str) -> Result<(), String> {
        let config_dir = agentkit::config::config_dir()
            .ok_or("--ws: Kein Benutzerverzeichnis gefunden (USERPROFILE/HOME).")?;
        let ws = agentkit::workspaces::load_workspace(&config_dir, name)
            .map_err(|e| format!("--ws: {e}"))?;
        if !ws.root.is_dir() {
            return Err(format!(
                "--ws: Der Ordner von Workspace '{name}' existiert nicht mehr: {}",
                ws.root.display()
            ));
        }
        self.workspace = ws.root.to_string_lossy().to_string();
        let mut dirs: Vec<String> = ws
            .dirs
            .iter()
            .map(|d| d.to_string_lossy().to_string())
            .collect();
        dirs.append(&mut self.add_dirs);
        self.add_dirs = dirs;
        Ok(())
    }
}

/// Die Anbieter, die `--provider` (bzw. `AGENTKIT_PROVIDER`, Profil) kennt.
const PROVIDER: &[&str] = &["auto", "azure", "openai", "anthropic", "demo"];

/// Optionen, die einen Wert verlangen. Gebraucht, um `-h`/`-V`/`--upgrade`
/// VOR dem Parsen zu erkennen, ohne den Wert einer anderen Option dafür zu
/// halten (`--system "-h"`). Der Test `optionslisten_passen_zum_parser` hält
/// beide Listen deckungsgleich mit [`Args::try_parse_with`].
pub(super) const OPTIONEN_MIT_WERT: &[&str] = &[
    "-w",
    "--mode",
    "--workspace",
    "-s",
    "--strategy",
    "--skills",
    "--agents",
    "--sub-rules",
    "--memory",
    "--provider",
    "--max-steps",
    "--shell-timeout",
    "--format",
    "--max-context",
    "--json-retries",
    "--mcp-config",
    "--mcp",
    "--session",
    "--model",
    "--reasoning-effort",
    "--ctx",
    "--ctx-budget",
    "--ctx-policy",
    "--ctx-compaction-model",
    "--graph",
    "--graph-scope",
    "--protect-paths",
    "--allow-read",
    "--add-dir",
    "--ws",
    "--trace",
    "--usage-file",
    "--token-limit",
    "--hooks",
    "--tools",
    "--schema",
    "-j",
    "--jobs",
    "--cache",
    "--timeout",
    "-f",
    "--file",
    "-o",
    "--output",
    "--system",
    "--system-file",
    "--profile",
];

/// Optionen ohne Wert (`--resume` nimmt optional einen Pfad).
pub(super) const OPTIONEN_OHNE_WERT: &[&str] = &[
    "--agents-only",
    "--verify",
    "--plan",
    "--plain",
    "--react",
    "--demo",
    "--no-subagents",
    "--no-swarm",
    "--no-project-instructions",
    "-y",
    "--yes",
    "--steps",
    "--no-color",
    "-p",
    "--print",
    "--tui",
    "--repl",
    "--dry-run",
    "--no-mcp",
    "--notify",
    "--continue",
    "-c",
    "--resume",
    "--graph-readonly",
    "--no-graph",
    "--consolidate",
    "--no-ctx",
    "--check",
    "--each",
    "--patch",
    "-q",
    "--quiet",
];

/// Prozess-Kommandos, die `main` vor dem Parsen abfängt.
pub(super) const META_OPTIONEN: &[&str] = &["-h", "--help", "-V", "--version", "--upgrade"];

/// Die Meldung zu einer unbekannten Option — mit der nächstliegenden
/// bekannten, wenn der Abstand nach einem Tippfehler aussieht.
fn unbekannte_option(option: &str) -> String {
    let meldung = agentkit_app::optionen::unbekannte_option(
        option,
        &[OPTIONEN_MIT_WERT, OPTIONEN_OHNE_WERT, META_OPTIONEN],
    );
    format!("{meldung} (Gehört der Text zum Auftrag, ein `--` davor setzen.)")
}

/// Wo steht `flag` als OPTION im rohen `argv` — also vor `--` und nicht als
/// Wert einer anderen Option? (`agentkit -- "--upgrade"` ist ein Auftrag.)
pub(super) fn meta_option_pos(argv: &[String], flag: &str) -> Option<usize> {
    let mut i = 0;
    while i < argv.len() && argv[i] != "--" {
        if argv[i] == flag {
            return Some(i);
        }
        // `--flag=wert` trägt seinen Wert im selben Token — nur die getrennte
        // Schreibweise verbraucht das nächste.
        if OPTIONEN_MIT_WERT.contains(&argv[i].as_str()) {
            i += 1;
        }
        i += 1;
    }
    None
}

/// Zahlenwert einer Option — ein Tippfehler ist ein Fehler, kein Default.
fn parse_zahl<T: std::str::FromStr>(option: &str, wert: &str) -> Result<T, String> {
    wert.trim()
        .parse()
        .map_err(|_| format!("{option}: »{wert}« ist keine gültige Zahl."))
}

/// Kennt `--format` diesen Wert?
fn format_gueltig(s: &str) -> bool {
    matches!(
        s.trim().to_lowercase().as_str(),
        "text" | "json" | "stream-json" | "stream_json"
    )
}

/// `-j N` → mindestens 1.
fn parse_jobs(s: &str) -> usize {
    s.trim().parse::<usize>().unwrap_or(1).max(1)
}

/// Dauer für `--timeout`: Sekunden (auch mit Nachkommastellen) oder mit
/// Einheit `s`/`m`/`h` wie bei `timeout(1)`. `None` bei Unsinn oder 0.
fn parse_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    let (zahl, faktor) = match s.char_indices().last()? {
        (i, 's') => (&s[..i], 1.0),
        (i, 'm') => (&s[..i], 60.0),
        (i, 'h') => (&s[..i], 3600.0),
        _ => (s, 1.0),
    };
    let secs = zahl.trim().parse::<f64>().ok()? * faktor;
    (secs.is_finite() && secs > 0.0).then(|| std::time::Duration::from_secs_f64(secs))
}

/// `--format`-Wert -> [`OutputFormat`] (unbekannt => Text).
fn parse_format(s: &str) -> OutputFormat {
    match s.trim().to_lowercase().as_str() {
        "json" => OutputFormat::Json,
        _ => OutputFormat::Text,
    }
}

/// Ersten Wert eines `--flag WERT`-Paars aus `argv` ziehen (für Optionen, die VOR der
/// Haupt-Schleife gebraucht werden, z. B. `--profile`). Erwartet ein bereits durch
/// [`normalize_args`] normalisiertes `argv` und ignoriert alles ab `--` (literaler Auftrag).
pub(super) fn find_flag_value(argv: &[String], flag: &str) -> Option<String> {
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    argv[..end]
        .iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1).cloned())
}

/// Bereitet `argv` fürs Parsen vor (GNU/POSIX-Konventionen):
/// - `--flag=value` wird zu den zwei Tokens `--flag`, `value` (nur Lang-Optionen).
/// - Ein alleinstehendes `--` bleibt erhalten (Ende-der-Optionen-Marker); alles danach
///   wird unverändert durchgereicht (wörtlicher Auftrag, auch wenn es mit `-` beginnt).
pub(super) fn normalize_args(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut literal = false;
    for a in argv {
        if literal {
            out.push(a.clone());
            continue;
        }
        if a == "--" {
            literal = true;
            out.push(a.clone());
            continue;
        }
        if a.starts_with("--") && a.len() > 2 {
            if let Some((k, v)) = a.split_once('=') {
                out.push(k.to_string());
                out.push(v.to_string());
                continue;
            }
        }
        out.push(a.clone());
    }
    out
}

/// Eine **Profil-Datei** (JSON) auf die Args anwenden — ein Config-Bündel je Agent, damit
/// eine Pipe-Stage mit `--profile stage.json "…"` auskommt statt vieler Einzel-Flags.
/// Bewusst dependency-frei über `serde_json::Value` geparst. Explizite CLI-Flags werden
/// NACH diesem Aufruf verarbeitet und überschreiben die Profilwerte.
///
/// Erkannte Felder (alle optional):
/// `system` (Text) / `system_file` (Pfad), `workspace`, `skills`, `agents`, `memory`,
/// `provider`, `strategy` (react|plan|plain|planning|plan_execute), `strategy_params`
/// (Objekt: `max_plan_steps`, `plan_max_steps`, `step_max_steps`, `reflect`,
/// `max_rework_per_step`, `max_replans` — nur für `plan_execute`), `max_steps`,
/// `no_subagents`,
/// `no_project_instructions`, `demo`, `format` (text|json), `dry_run`,
/// `mcp_config`, `mcp` (Liste), `no_mcp`, `tools`, `schema`, `check`, `timeout`,
/// `cache`, `model`.
fn apply_profile(a: &mut Args, path: &str) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[WARN] --profile nicht lesbar ({path}): {e}");
            return;
        }
    };
    let v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[WARN] --profile kein gültiges JSON ({path}): {e}");
            return;
        }
    };
    apply_profile_value(a, &v);
}

/// Wendet ein bereits geparstes Profil an — gemeinsam für `--profile FILE` und
/// eigene Befehle (`~/.agentkit/commands/NAME.md`).
fn apply_profile_value(a: &mut Args, v: &serde_json::Value) {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool());

    if let Some(sys) = s("system") {
        a.system = Some(sys);
    }
    if let Some(file) = s("system_file") {
        match std::fs::read_to_string(&file) {
            Ok(t) => a.system = Some(t),
            Err(e) => eprintln!("[WARN] --profile: system_file nicht lesbar ({file}): {e}"),
        }
    }
    if let Some(w) = s("workspace") {
        a.workspace = w;
    }
    if let Some(x) = s("skills") {
        a.skills = Some(x);
    }
    if let Some(x) = s("agents") {
        a.agents = Some(x);
    }
    if let Some(x) = s(PLUGIN_DIR_KEY) {
        a.plugin_dir = Some(x);
    }
    if let Some(x) = s("memory") {
        a.memory = Some(x);
    }
    if let Some(x) = s("provider") {
        a.provider = x;
    }
    if let Some(x) = s("strategy") {
        a.set_strategy(&x);
    }
    // Feintuning für `"strategy": "plan_execute"` — bei jeder anderen
    // Strategie wirkungslos, gewarnt wird nicht (ein Profil darf die Werte
    // vorhalten und die Strategie separat umschalten).
    if let Some(p) = v.get("strategy_params").and_then(|x| x.as_object()) {
        if let RunStrategy::PlanExecute(params) = &mut a.run_strategy {
            let n = |k: &str| p.get(k).and_then(|x| x.as_u64()).map(|x| x as usize);
            if let Some(x) = n("max_plan_steps") {
                params.max_plan_steps = x;
            }
            if let Some(x) = n("plan_max_steps") {
                params.plan_max_steps = x;
            }
            if let Some(x) = n("step_max_steps") {
                params.step_max_steps = x;
            }
            if let Some(x) = n("max_rework_per_step") {
                params.max_rework_per_step = x;
            }
            if let Some(x) = n("max_replans") {
                params.max_replans = x;
            }
            if let Some(x) = p.get("reflect").and_then(|x| x.as_bool()) {
                params.reflect = x;
            }
        }
    }
    if let Some(n) = v.get("max_steps").and_then(|x| x.as_u64()) {
        a.max_steps = n as usize;
    }
    if let Some(x) = s("hooks") {
        a.hooks = Some(x);
    }
    if let Some(n) = v.get("token_limit").and_then(|x| x.as_u64()) {
        a.token_limit = Some(n).filter(|n| *n > 0);
    }
    if let Some(x) = b("no_subagents") {
        a.no_subagents = x;
    }
    if let Some(x) = b("no_swarm") {
        a.no_swarm = x;
    }
    if let Some(x) = b("no_project_instructions") {
        a.project_instructions = !x;
    }
    if let Some(x) = b("verify") {
        a.verify = x;
    }
    if let Some(n) = v.get("shell_timeout").and_then(|x| x.as_u64()) {
        a.shell_timeout = n;
    }
    if let Some(x) = b("demo") {
        a.demo = x;
    }
    if let Some(x) = s("format") {
        a.set_format(&x);
    }
    if let Some(x) = b("dry_run") {
        a.dry_run = x;
    }
    if let Some(x) = s("mcp_config") {
        a.mcp_config = Some(x);
    }
    if let Some(list) = v.get("mcp").and_then(|x| x.as_array()) {
        for name in list.iter().filter_map(|x| x.as_str()) {
            a.mcp_enable.push(name.to_string());
        }
    }
    if let Some(x) = b("no_mcp") {
        a.no_mcp = x;
    }
    // `tools` als Text (`"none"`, `"read_file, grep"`) oder als Liste.
    match v.get("tools") {
        Some(serde_json::Value::String(t)) => a.tools = Some(t.clone()),
        Some(serde_json::Value::Array(xs)) => {
            let names: Vec<&str> = xs.iter().filter_map(|x| x.as_str()).collect();
            a.tools = Some(if names.is_empty() {
                "none".to_string()
            } else {
                names.join(",")
            });
        }
        _ => {}
    }
    if let Some(x) = s("schema") {
        a.schema = Some(x);
    }
    if let Some(x) = b("check") {
        a.check = x;
    }
    if let Some(x) = s("cache") {
        a.cache = Some(x);
    }
    if let Some(x) = s("model") {
        a.model = Some(x);
    }
    match v.get("timeout") {
        Some(serde_json::Value::Number(n)) => {
            a.timeout = n.as_f64().and_then(|f| parse_duration(&f.to_string()))
        }
        Some(serde_json::Value::String(t)) => a.timeout = parse_duration(t),
        _ => {}
    }
    if let Some(x) = s("session") {
        a.session = Some(x);
    }
    // `"ctx": false` im Profil schaltet das Kontext-Management für diese Stufe ab.
    if v.get("ctx") == Some(&serde_json::Value::Bool(false)) {
        a.no_ctx = true;
    }
    if let Some(x) = s("ctx") {
        a.ctx = Some(x);
    }
    if let Some(n) = v.get("ctx_budget").and_then(|x| x.as_u64()) {
        a.ctx_budget = n as u32;
    }
    // `"graph": false` im Profil schaltet das Gedächtnis für diese Stufe ab.
    if v.get("graph") == Some(&serde_json::Value::Bool(false)) {
        a.no_graph = true;
    }
    if let Some(x) = s("graph") {
        a.graph = Some(x);
    }
    if let Some(x) = b("graph_readonly") {
        a.graph_readonly = x;
    }
    // Wie `mcp`: Werte werden APPENDIERT, nicht ersetzt — Profil und ein
    // späteres `--allow-read` sollen sich addieren.
    // Leere Einträge werden verworfen wie beim CLI-Flag: ein leerer Pfad ist
    // Präfix von JEDEM Pfad und würde die Lese-Sandbox ganz aufheben.
    if let Some(list) = v.get("allow_read").and_then(|x| x.as_array()) {
        for dir in list.iter().filter_map(|x| x.as_str()) {
            if !dir.trim().is_empty() {
                a.allow_read.push(dir.to_string());
            }
        }
    }
}

/// Nimmt `--name WERT` bzw. `--name=WERT` aus `rest` heraus — für Optionen, die
/// nur ein Verb kennt und die der allgemeine Parser deshalb nicht sehen soll.
/// Hinter `--` steht Auftragstext, dort wird nicht gesucht.
pub(super) fn nimm_option(rest: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let ende = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
    let praefix = format!("{name}=");
    let Some(i) = rest[..ende]
        .iter()
        .position(|a| a == name || a.starts_with(&praefix))
    else {
        return Ok(None);
    };
    let arg = rest.remove(i);
    if let Some(wert) = arg.strip_prefix(&praefix) {
        return Ok(Some(wert.to_string()));
    }
    if i < ende - 1 {
        return Ok(Some(rest.remove(i)));
    }
    Err(format!("Option {name} braucht einen Wert."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::v;

    /// `--skills` ist mehrfach angebbar und verkettet dann mit `;`.
    #[test]
    fn mehrfaches_skills_flag_wird_verkettet() {
        let a = Args::parse(&v(&["--skills", "/a", "--skills", "/b", "frage"]));
        assert_eq!(a.skills.as_deref(), Some("/a;/b"));
    }

    /// Gegenüber einem Profil verhält sich `--skills` wie jedes andere Flag:
    /// es ERSETZT den Profilwert, es hängt nicht an. Sonst ließe sich ein im
    /// Profil gesetztes Skills-Verzeichnis über die Kommandozeile nicht mehr
    /// abwählen — entgegen der zugesicherten Reihenfolge (Flag schlägt Profil).
    #[test]
    fn skills_flag_ersetzt_profilwert_statt_anzuhaengen() {
        let dir = std::env::temp_dir().join(format!("agentkit_prof_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let profil = dir.join("p.json");
        std::fs::write(&profil, r#"{"skills": "/aus/dem/profil"}"#).unwrap();

        let nur_profil = Args::parse(&v(&["--profile", profil.to_str().unwrap(), "frage"]));
        assert_eq!(nur_profil.skills.as_deref(), Some("/aus/dem/profil"));

        let mit_flag = Args::parse(&v(&[
            "--profile",
            profil.to_str().unwrap(),
            "--skills",
            "/vom/flag",
            "frage",
        ]));
        assert_eq!(mit_flag.skills.as_deref(), Some("/vom/flag"));

        // Zwei Flags verketten weiterhin miteinander — aber nicht mit dem Profil.
        let zwei_flags = Args::parse(&v(&[
            "--profile",
            profil.to_str().unwrap(),
            "--skills",
            "/eins",
            "--skills",
            "/zwei",
            "frage",
        ]));
        assert_eq!(zwei_flags.skills.as_deref(), Some("/eins;/zwei"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--usage-file` nimmt einen Pfad, auch in der `--flag=wert`-Form.
    #[test]
    fn usage_file_flag_wird_gelesen() {
        assert!(Args::parse(&v(&["Auftrag"])).usage_file.is_none());
        assert_eq!(
            Args::parse(&v(&["-p", "--usage-file", "u.json", "Auftrag"])).usage_file,
            Some("u.json".to_string())
        );
        assert_eq!(
            Args::parse(&v(&["--usage-file=u.json", "Auftrag"])).usage_file,
            Some("u.json".to_string())
        );
    }

    /// Ein Trace entsteht NUR auf ausdrückliche Anforderung — er enthält
    /// unredigiert alles, was der Agent gelesen und geschrieben hat. Ohne
    /// `--trace` bleibt das Feld leer, und `main` legt gar keinen Schreiber an.
    #[test]
    fn ohne_trace_flag_wird_kein_trace_angefordert() {
        assert!(Args::parse(&v(&["Was ist 17 + 25?"])).trace.is_none());
        assert!(Args::parse(&v(&["--steps", "--graph", "g"]))
            .trace
            .is_none());
        assert_eq!(
            Args::parse(&v(&["--trace", ".agentkit/trace", "Auftrag"])).trace,
            Some(".agentkit/trace".to_string())
        );
        // `--flag=wert` greift (GNU/POSIX, siehe `normalize_args`).
        assert_eq!(
            Args::parse(&v(&["--trace=/tmp/t"])).trace,
            Some("/tmp/t".to_string())
        );
    }

    #[test]
    fn unix_werkzeug_flags_werden_gelesen() {
        let a = Args::parse(&v(&[
            "--tools",
            "read_file,grep",
            "--check",
            "--each",
            "-j",
            "4",
            "--patch",
            "--cache",
            "/tmp/c",
            "--timeout",
            "5m",
            "-f",
            "a.txt",
            "--file=b.txt",
            "-o",
            "out.json",
            "-q",
            "--format",
            "stream-json",
            "frage",
        ]));
        assert_eq!(a.tools.as_deref(), Some("read_file,grep"));
        assert!(a.check && a.each && a.patch && a.quiet);
        assert_eq!(a.jobs, 4);
        assert_eq!(a.cache.as_deref(), Some("/tmp/c"));
        assert_eq!(a.timeout, Some(std::time::Duration::from_secs(300)));
        assert_eq!(a.files, v(&["a.txt", "b.txt"]));
        assert_eq!(a.output.as_deref(), Some("out.json"));
        assert!(a.stream_json);
        assert_eq!(
            a.format,
            OutputFormat::Text,
            "stream-json ist kein JSON-Modus"
        );
        assert_eq!(a.prompt, "frage");
        // `-j8` ohne Leerzeichen wie bei make.
        assert_eq!(Args::parse(&v(&["-j8", "x"])).jobs, 8);
        assert_eq!(
            Args::parse(&v(&["-j", "0", "x"])).jobs,
            1,
            "mindestens einer"
        );
    }

    /// `--tools none` ist ein reiner Modell-Aufruf — ein ReAct-/Plan-Preamble
    /// würde von Werkzeugen reden, die es nicht gibt.
    #[test]
    fn tools_none_schaltet_auf_plain() {
        let a = Args::parse(&v(&["--tools", "none", "-s", "plan_execute", "x"]));
        assert!(a.tools_none());
        assert_eq!(a.strategy, Strategy::Plain);
        assert!(matches!(
            a.run_strategy,
            RunStrategy::Direct(Strategy::Plain)
        ));
        assert!(!Args::parse(&v(&["--tools", "read_file", "x"])).tools_none());
        assert!(!Args::parse(&v(&["x"])).tools_none());
    }

    #[test]
    fn parse_duration_versteht_einheiten() {
        use std::time::Duration;
        assert_eq!(parse_duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("0.5"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("0"), None);
        assert_eq!(parse_duration("bald"), None);
        assert_eq!(parse_duration(""), None);
    }

    #[test]
    fn normalize_splits_long_flag_equals() {
        assert_eq!(
            normalize_args(&v(&["--workspace=/tmp", "--format=json"])),
            v(&["--workspace", "/tmp", "--format", "json"])
        );
    }

    #[test]
    fn normalize_keeps_plain_flag_value_pairs() {
        assert_eq!(
            normalize_args(&v(&["--workspace", "/tmp", "-p"])),
            v(&["--workspace", "/tmp", "-p"])
        );
    }

    #[test]
    fn normalize_treats_everything_after_double_dash_as_literal() {
        // Nach `--` wird `--foo=bar` NICHT gespalten und `-p` bleibt wörtlich.
        assert_eq!(
            normalize_args(&v(&["-p", "--", "-p", "--foo=bar"])),
            v(&["-p", "--", "-p", "--foo=bar"])
        );
    }

    #[test]
    fn parse_flag_equals_is_applied() {
        let a = Args::parse(&v(&["--workspace=/tmp", "--format=json", "hallo"]));
        assert_eq!(a.workspace, "/tmp");
        assert_eq!(a.format, OutputFormat::Json);
        assert_eq!(a.prompt, "hallo");
    }

    #[test]
    fn parse_double_dash_prompt_starting_with_dash() {
        let a = Args::parse(&v(&["-p", "--", "-p", "als", "text"]));
        assert!(a.print_mode);
        assert_eq!(a.prompt, "-p als text");
    }

    #[test]
    fn find_flag_value_stops_at_double_dash() {
        let n = normalize_args(&v(&["--", "--profile", "x.json"]));
        assert_eq!(find_flag_value(&n, "--profile"), None);
        let n2 = normalize_args(&v(&["--profile", "x.json", "--", "rest"]));
        assert_eq!(
            find_flag_value(&n2, "--profile"),
            Some("x.json".to_string())
        );
    }

    /// `--mode` ist der eine Schalter für den Sitzungs-Modus: `plan` plant
    /// nur, `auto` entspricht `-y`, ein Tippfehler bricht ab statt still mit
    /// Rückfrage zu laufen.
    #[test]
    fn mode_option_setzt_plan_oder_freigabe() {
        let a = Args::try_parse_with(&v(&["--mode", "plan", "x"]), None).unwrap();
        assert!(matches!(a.run_strategy, RunStrategy::Planning(_)));
        assert!(!a.yes);
        let a = Args::try_parse_with(&v(&["--mode", "auto", "x"]), None).unwrap();
        assert!(a.yes);
        assert!(matches!(a.run_strategy, RunStrategy::Direct(_)));
        let e = parse_fehler(&["--mode", "planning"]);
        assert!(e.contains("unbekannt"), "{e}");
    }

    fn parse_fehler(xs: &[&str]) -> String {
        match Args::try_parse_with(&v(xs), None) {
            Ok(_) => panic!("{xs:?} hätte abgelehnt werden müssen"),
            Err(e) => e,
        }
    }

    /// Ein Tippfehler in einer Option bricht ab und nennt die gemeinte —
    /// sonst liefe `--dry-rnu` als Lauf OHNE Dry-Run durch.
    #[test]
    fn unbekannte_option_bricht_ab_mit_vorschlag() {
        let e = parse_fehler(&["--dry-rnu", "x"]);
        assert!(e.contains("Unbekannte Option --dry-rnu"), "{e}");
        assert!(e.contains("Meintest du --dry-run?"), "{e}");
        assert!(parse_fehler(&["--protect-path", "a", "x"]).contains("--protect-paths"));
        // Nichts Ähnliches: kein geratener Vorschlag.
        assert!(!parse_fehler(&["--voellig-anders", "x"]).contains("Meintest du"));
    }

    /// Hinter `--` und als einzelnes `-` ist ein Strich Auftragstext.
    #[test]
    fn striche_im_auftrag_bleiben_erlaubt() {
        let a = Args::parse(&v(&["-p", "--", "--dry-rnu", "-x"]));
        assert_eq!(a.prompt, "--dry-rnu -x");
        assert!(!a.dry_run);
        assert_eq!(Args::parse(&v(&["lies", "-"])).prompt, "lies -");
        assert_eq!(
            Args::parse(&v(&["rechne", "-5", "+", "3"])).prompt,
            "rechne -5 + 3"
        );
    }

    /// Fehlt der Wert einer Option, wird nicht mit einem leeren weitergemacht.
    #[test]
    fn fehlender_wert_bricht_ab() {
        assert!(parse_fehler(&["x", "-w"]).contains("-w braucht einen Wert"));
        assert!(parse_fehler(&["--max-steps"]).contains("braucht einen Wert"));
    }

    /// Ein nicht lesbarer Wert ist ein Fehler, kein stiller Default.
    #[test]
    fn ungueltige_werte_brechen_ab() {
        for flag in [
            "--max-steps",
            "--shell-timeout",
            "--max-context",
            "--json-retries",
            "--ctx-budget",
            "--token-limit",
            "-j",
            "--timeout",
        ] {
            let e = parse_fehler(&[flag, "abc", "x"]);
            assert!(e.contains(flag) && e.contains("abc"), "{flag}: {e}");
        }
        assert!(parse_fehler(&["--format", "xyz", "x"]).contains("stream-json"));
        // Gültiges bleibt gültig — auch in der `=`-Schreibweise.
        let a = Args::parse(&v(&["--max-steps=7", "--format=JSON", "-j", "0", "x"]));
        assert_eq!((a.max_steps, a.format, a.jobs), (7, OutputFormat::Json, 1));
    }

    /// Ein unbekannter Anbieter fällt nicht still auf `auto` zurück.
    #[test]
    fn unbekannter_provider_bricht_ab() {
        let e = parse_fehler(&["--provider", "opnai", "x"]);
        assert!(e.contains("opnai") && e.contains("anthropic"), "{e}");
        assert_eq!(
            Args::parse(&v(&["--provider", "Azure", "x"])).provider,
            "azure"
        );
    }

    /// Die Listen für Vorschlag und Meta-Erkennung dürfen dem Parser nicht
    /// davonlaufen: jede gelistete Option ist bekannt, und genau die mit Wert
    /// verlangen einen.
    #[test]
    fn optionslisten_passen_zum_parser() {
        for flag in OPTIONEN_MIT_WERT {
            let e = parse_fehler(&[flag]);
            assert!(e.contains("braucht einen Wert"), "{flag}: {e}");
        }
        for flag in OPTIONEN_OHNE_WERT {
            assert!(
                Args::try_parse_with(&v(&[flag]), None).is_ok(),
                "{flag} sollte ohne Wert gültig sein"
            );
        }
    }

    /// Die Optionen eines Verbs verschwinden aus der Liste, bevor der
    /// allgemeine Parser sie sieht — in beiden Schreibweisen, aber nie aus
    /// dem Auftragstext hinter `--`.
    #[test]
    fn nimm_option_holt_den_wert_heraus() {
        let mut rest = v(&["-y", "--listen", "127.0.0.1:7777", "-w", "x"]);
        assert_eq!(
            nimm_option(&mut rest, "--listen"),
            Ok(Some("127.0.0.1:7777".to_string()))
        );
        assert_eq!(rest, v(&["-y", "-w", "x"]));
        assert_eq!(nimm_option(&mut rest, "--listen"), Ok(None));

        let mut rest = v(&["--connect=host:1", "--dir"]);
        assert_eq!(
            nimm_option(&mut rest, "--connect"),
            Ok(Some("host:1".to_string()))
        );
        assert!(nimm_option(&mut rest, "--dir")
            .unwrap_err()
            .contains("braucht einen Wert"));

        let mut rest = v(&["--", "--listen", "x"]);
        assert_eq!(nimm_option(&mut rest, "--listen"), Ok(None));
        assert_eq!(rest.len(), 3);
        let mut rest = v(&["--dir", "--", "x"]);
        assert!(nimm_option(&mut rest, "--dir").is_err());
    }

    /// `-h`/`-V`/`--upgrade` gelten nur als Option — nicht hinter `--` und
    /// nicht als Wert einer anderen Option.
    #[test]
    fn meta_optionen_nur_als_option() {
        assert_eq!(
            meta_option_pos(&v(&["-p", "--upgrade"]), "--upgrade"),
            Some(1)
        );
        assert_eq!(
            meta_option_pos(&v(&["-p", "--", "--upgrade"]), "--upgrade"),
            None
        );
        assert_eq!(meta_option_pos(&v(&["--system", "-h", "x"]), "-h"), None);
        assert_eq!(meta_option_pos(&v(&["--system=a", "-h"]), "-h"), Some(1));
    }

    /// Der Inhalt eines Feldes als Debug-Text. `Args` hat kein `Debug`, und
    /// der Vertrag soll nicht an einer Ableitung im Produktivcode hängen.
    fn feld(a: &Args, name: &str) -> String {
        match name {
            "prompt" => format!("{:?}", a.prompt),
            "workspace" => format!("{:?}", a.workspace),
            "strategy" => format!("{:?}", a.strategy),
            "run_strategy" => match a.run_strategy {
                RunStrategy::Direct(s) => format!("Direct({s:?})"),
                RunStrategy::PlanExecute(_) => "PlanExecute".to_string(),
                RunStrategy::Planning(_) => "Planning".to_string(),
            },
            "agents" => format!("{:?}", a.agents),
            "agents_only" => format!("{:?}", a.agents_only),
            "sub_rules" => format!("{:?}", a.sub_rules),
            "verify" => format!("{:?}", a.verify),
            "shell_timeout" => format!("{:?}", a.shell_timeout),
            "demo" => format!("{:?}", a.demo),
            "no_subagents" => format!("{:?}", a.no_subagents),
            "no_swarm" => format!("{:?}", a.no_swarm),
            "project_instructions" => format!("{:?}", a.project_instructions),
            "yes" => format!("{:?}", a.yes),
            "steps" => format!("{:?}", a.steps),
            "no_color" => format!("{:?}", a.no_color),
            "print_mode" => format!("{:?}", a.print_mode),
            "tui" => format!("{:?}", a.tui),
            "repl" => format!("{:?}", a.repl),
            "dry_run" => format!("{:?}", a.dry_run),
            "max_context" => format!("{:?}", a.max_context),
            "json_retries" => format!("{:?}", a.json_retries),
            "mcp_config" => format!("{:?}", a.mcp_config),
            "mcp_enable" => format!("{:?}", a.mcp_enable),
            "no_mcp" => format!("{:?}", a.no_mcp),
            "system" => format!("{:?}", a.system),
            "session" => format!("{:?}", a.session),
            "continue_last" => format!("{:?}", a.continue_last),
            "notify" => format!("{:?}", a.notify),
            "reasoning_effort" => format!("{:?}", a.reasoning_effort),
            "resume" => format!("{:?}", a.resume),
            "ctx" => format!("{:?}", a.ctx),
            "no_ctx" => format!("{:?}", a.no_ctx),
            "ctx_budget" => format!("{:?}", a.ctx_budget),
            "ctx_policy" => format!("{:?}", a.ctx_policy),
            "ctx_compaction_model" => format!("{:?}", a.ctx_compaction_model),
            "graph" => format!("{:?}", a.graph),
            "graph_readonly" => format!("{:?}", a.graph_readonly),
            "consolidate" => format!("{:?}", a.consolidate),
            "no_graph" => format!("{:?}", a.no_graph),
            "graph_scope" => format!("{:?}", a.graph_scope),
            "protect_paths" => format!("{:?}", a.protect_paths),
            "allow_read" => format!("{:?}", a.allow_read),
            "add_dirs" => format!("{:?}", a.add_dirs),
            "token_limit" => format!("{:?}", a.token_limit),
            "hooks" => format!("{:?}", a.hooks),
            "schema" => format!("{:?}", a.schema),
            "jobs" => format!("{:?}", a.jobs),
            "output" => format!("{:?}", a.output),
            "quiet" => format!("{:?}", a.quiet),
            other => panic!("feld(): unbekanntes Feld {other}"),
        }
    }

    /// Feldname → erwarteter Debug-Text.
    type Felder = &'static [(&'static str, &'static str)];

    /// argv → erwartete Felder (Debug-Text). Je Option mindestens ein Fall;
    /// Optionen, deren Feld schon ein älterer Test prüft, stehen in
    /// `ANDERSWO_GEPRUEFT`.
    #[rustfmt::skip]
    const PARSER_FAELLE: &[(&[&str], Felder)] = &[
        (&["-w", "d", "x"], &[("workspace", r#""d""#), ("prompt", r#""x""#)]),
        // Die letzte Angabe gewinnt.
        (&["-w", "a", "--workspace", "b"], &[("workspace", r#""b""#)]),
        // Ein `--` direkt hinter einer Option mit Wert ist deren Wert, kein Trenner.
        (&["-w", "--", "x"], &[("workspace", r#""--""#), ("prompt", r#""x""#)]),
        (&["-y", "--mode", "nachfragen"], &[("yes", "false"), ("run_strategy", "Direct(React)")]),
        (&["-s", "plan_execute"], &[("strategy", "React"), ("run_strategy", "PlanExecute")]),
        (&["--strategy", "plain"], &[("strategy", "Plain"), ("run_strategy", "Direct(Plain)")]),
        (&["-s", "planning"], &[("strategy", "React"), ("run_strategy", "Planning")]),
        // Ein unbekannter Strategiewert fällt still auf ReAct zurück.
        (&["-s", "unsinn"], &[("strategy", "React"), ("run_strategy", "Direct(React)")]),
        (&["--plan"], &[("strategy", "Plan"), ("run_strategy", "Direct(Plan)")]),
        (&["--plain"], &[("strategy", "Plain"), ("run_strategy", "Direct(Plain)")]),
        (&["-s", "plan", "--react"], &[("strategy", "React"), ("run_strategy", "Direct(React)")]),
        (&["--agents", "a;b"], &[("agents", r#"Some("a;b")"#)]),
        (&["--agents-only"], &[("agents_only", "true")]),
        (&["--sub-rules", "Kurz fassen."], &[("sub_rules", r#"Some("Kurz fassen.")"#)]),
        (&["--verify"], &[("verify", "true")]),
        (&["--shell-timeout", "30"], &[("shell_timeout", "30")]),
        (&["--demo"], &[("demo", "true")]),
        // `=` an einer Option ohne Wert: der Wert wird Auftragstext.
        (&["--demo=ja"], &[("demo", "true"), ("prompt", r#""ja""#)]),
        (&["--no-subagents"], &[("no_subagents", "true")]),
        (&["--no-swarm"], &[("no_swarm", "true")]),
        (&["--no-project-instructions"], &[("project_instructions", "false")]),
        (&["-y"], &[("yes", "true")]),
        (&["--yes"], &[("yes", "true")]),
        (&["--steps"], &[("steps", "true")]),
        (&["--no-color"], &[("no_color", "true")]),
        (&["--print"], &[("print_mode", "true")]),
        (&["--tui"], &[("tui", "true")]),
        (&["--repl"], &[("repl", "true")]),
        (&["--dry-run"], &[("dry_run", "true")]),
        (&["--max-context", "5000"], &[("max_context", "5000")]),
        (&["--json-retries", "7"], &[("json_retries", "7")]),
        (&["--mcp-config", "m.json"], &[("mcp_config", r#"Some("m.json")"#)]),
        // Mehrfach angebbar; ein leerer Name zählt nicht.
        (&["--mcp", "a", "--mcp", "", "--mcp", "b"], &[("mcp_enable", r#"["a", "b"]"#)]),
        (&["--no-mcp"], &[("no_mcp", "true")]),
        (&["--session", "s.json"], &[("session", r#"Some("s.json")"#), ("resume", "false")]),
        (&["--reasoning-effort", " high "], &[("reasoning_effort", r#"Some("high")"#)]),
        (&["--notify"], &[("notify", "true")]),
        (&["--continue"], &[("continue_last", "true")]),
        (&["-c"], &[("continue_last", "true")]),
        // `--resume` nimmt optional einen Pfad — nur, wenn das nächste Token
        // nicht mit `-` beginnt.
        (&["--resume"], &[("resume", "true"), ("session", "None")]),
        (&["--resume", "s.json", "x"], &[("resume", "false"), ("session", r#"Some("s.json")"#), ("prompt", r#""x""#)]),
        (&["--resume=s.json"], &[("resume", "false"), ("session", r#"Some("s.json")"#)]),
        (&["--resume", "-p", "x"], &[("resume", "true"), ("print_mode", "true"), ("prompt", r#""x""#)]),
        (&["--resume", "--", "-x"], &[("resume", "true"), ("session", "None"), ("prompt", r#""-x""#)]),
        (&["--ctx", "c"], &[("ctx", r#"Some("c")"#)]),
        (&["--no-ctx"], &[("no_ctx", "true")]),
        (&["--ctx-budget", "5"], &[("ctx_budget", "5")]),
        (&["--ctx-policy", "p.json"], &[("ctx_policy", r#"Some("p.json")"#)]),
        (&["--ctx-compaction-model", "klein"], &[("ctx_compaction_model", r#"Some("klein")"#)]),
        (&["--graph", "g"], &[("graph", r#"Some("g")"#)]),
        (&["--graph-readonly"], &[("graph_readonly", "true")]),
        (&["--no-graph"], &[("no_graph", "true")]),
        (&["--consolidate"], &[("consolidate", "true")]),
        (&["--graph-scope", "S-1"], &[("graph_scope", r#"Some("S-1")"#)]),
        (&["--protect-paths", " a, ,b "], &[("protect_paths", r#"["a", "b"]"#)]),
        (&["--allow-read", "r1", "--allow-read", "", "--allow-read", "r2"], &[("allow_read", r#"["r1", "r2"]"#)]),
        (&["--add-dir", "a", "--add-dir", "b"], &[("add_dirs", r#"["a", "b"]"#)]),
        (&["--token-limit", "10"], &[("token_limit", "Some(10)")]),
        // 0 heißt „kein Limit".
        (&["--token-limit", "0"], &[("token_limit", "None")]),
        (&["--hooks", "h.json"], &[("hooks", r#"Some("h.json")"#)]),
        (&["--schema", "s.json"], &[("schema", r#"Some("s.json")"#)]),
        (&["--jobs", "3"], &[("jobs", "3")]),
        (&["-j0", "x"], &[("jobs", "1"), ("prompt", r#""x""#)]),
        (&["--output", "o.txt"], &[("output", r#"Some("o.txt")"#)]),
        (&["--quiet"], &[("quiet", "true")]),
        (&["--system", "Sei knapp."], &[("system", r#"Some("Sei knapp.")"#)]),
        // Eine nicht lesbare Datei ist nur eine Warnung auf stderr.
        (&["--system-file", "agentkit_vertrag_gibt_es_nicht.txt"], &[("system", "None")]),
        // Negative Zahlen sind Auftragstext, auch mit Nachkommastellen.
        (&["rechne", "-1.5", "mal", "2"], &[("prompt", r#""rechne -1.5 mal 2""#)]),
    ];

    /// Optionen, deren Feld ein älterer Test schon prüft (in Klammern der
    /// Test). Sie hier noch einmal aufzuführen, wäre ein Duplikat.
    const ANDERSWO_GEPRUEFT: &[&str] = &[
        "--workspace",  // parse_flag_equals_is_applied
        "--skills",     // mehrfaches_skills_flag_wird_verkettet
        "--memory",     // hilfe_bewirbt_memory_und_strategie_kurzformen_nicht
        "--provider",   // unbekannter_provider_bricht_ab
        "--max-steps",  // ungueltige_werte_brechen_ab
        "--format",     // ungueltige_werte_brechen_ab, unix_werkzeug_flags_werden_gelesen
        "--model",      // model_name_aus_der_config_setzt_anbieter_und_modell
        "--trace",      // ohne_trace_flag_wird_kein_trace_angefordert
        "--usage-file", // usage_file_flag_wird_gelesen
        "--tools",      // unix_werkzeug_flags_werden_gelesen
        "--check",
        "--each",
        "-j",
        "--patch",
        "--cache",
        "--timeout",
        "-f",
        "--file",
        "-o",
        "-q",
        "-p",        // parse_double_dash_prompt_starting_with_dash
        "--profile", // skills_flag_ersetzt_profilwert_statt_anzuhaengen
        "--ws",      // parser_vertrag_fehlermeldungen (nur der Fehlerfall: ein
                     // gespeicherter Workspace läge im echten Benutzerverzeichnis)
    ];

    #[test]
    fn parser_vertrag_felder() {
        for (argv, erwartet) in PARSER_FAELLE {
            let a = Args::try_parse_with(&v(argv), None)
                .unwrap_or_else(|e| panic!("{argv:?} abgelehnt: {e}"));
            for (name, soll) in *erwartet {
                assert_eq!(feld(&a, name), *soll, "{argv:?} → Feld {name}");
            }
        }
    }

    /// Jede Option des Parsers hat einen Fall — sonst wüchse der Parser
    /// unbemerkt am Vertrag vorbei.
    #[test]
    fn parser_vertrag_deckt_jede_option_ab() {
        let mit_fall: std::collections::BTreeSet<&str> = PARSER_FAELLE
            .iter()
            .flat_map(|(argv, _)| argv.iter())
            .map(|t| t.split('=').next().unwrap())
            .chain(ANDERSWO_GEPRUEFT.iter().copied())
            .collect();
        let ohne: Vec<&&str> = OPTIONEN_MIT_WERT
            .iter()
            .chain(OPTIONEN_OHNE_WERT)
            .filter(|o| !mit_fall.contains(**o))
            .collect();
        assert!(ohne.is_empty(), "ohne Vertragsfall: {ohne:?}");
    }

    /// Der Wortlaut der Fehler gehört zum Vertrag: `parse_with` gibt ihn mit
    /// Exit 3 auf stderr aus.
    #[test]
    fn parser_vertrag_fehlermeldungen() {
        const HINWEIS: &str = " (Gehört der Text zum Auftrag, ein `--` davor setzen.)";
        let faelle: &[(&[&str], String)] = &[
            (
                &["--dry-rnu", "x"],
                format!("Unbekannte Option --dry-rnu. Meintest du --dry-run?{HINWEIS}"),
            ),
            (
                &["--protect-path", "a"],
                format!("Unbekannte Option --protect-path. Meintest du --protect-paths?{HINWEIS}"),
            ),
            (
                &["--voellig-anders"],
                format!("Unbekannte Option --voellig-anders.{HINWEIS}"),
            ),
            (&["-x"], format!("Unbekannte Option -x.{HINWEIS}")),
            // `-j` mit angehängtem Wert gilt nur für eine nicht negative Zahl.
            (&["-j-1"], format!("Unbekannte Option -j-1.{HINWEIS}")),
            // Meta-Optionen fängt `main` vor dem Parser ab; hier sind sie fremd.
            (&["-h"], format!("Unbekannte Option -h.{HINWEIS}")),
            (&["x", "-w"], "Option -w braucht einen Wert.".into()),
            (&["--mode"], "Option --mode braucht einen Wert.".into()),
            (&["--ws"], "Option --ws braucht einen Wert.".into()),
            (
                &["--max-steps", "abc"],
                "--max-steps: »abc« ist keine gültige Zahl.".into(),
            ),
            (
                &["--max-steps", "-5"],
                "--max-steps: »-5« ist keine gültige Zahl.".into(),
            ),
            (&["-j", "abc"], "-j: »abc« ist keine gültige Zahl.".into()),
            (
                &["--jobs", "-2"],
                "--jobs: »-2« ist keine gültige Zahl.".into(),
            ),
            (
                &["--token-limit", "-1"],
                "--token-limit: »-1« ist keine gültige Zahl.".into(),
            ),
            (
                &["--timeout", "bald"],
                "--timeout: ungültige Dauer »bald« (z. B. 90, 30s, 5m, 1h).".into(),
            ),
            (
                &["--timeout", "0"],
                "--timeout: ungültige Dauer »0« (z. B. 90, 30s, 5m, 1h).".into(),
            ),
            (
                &["--format", "xml"],
                "--format: unbekanntes Format »xml« — gültig: text, json, stream-json.".into(),
            ),
            (
                &["--provider", "opnai"],
                "Unbekannter Anbieter »opnai« — gültig: auto, azure, openai, anthropic, demo."
                    .into(),
            ),
            (
                &["--mode", "planning"],
                "--mode 'planning' unbekannt (nachfragen | auto | plan).".into(),
            ),
            (
                &["--reasoning-effort", " "],
                "--reasoning-effort braucht eine Stufe".into(),
            ),
            (
                &["--ws", "a/b"],
                "--ws: Ungültiger Workspace-Name 'a/b' — erlaubt sind Buchstaben, Ziffern, \
                 '-', '_' und '.'."
                    .into(),
            ),
        ];
        for (argv, soll) in faelle {
            assert_eq!(&parse_fehler(argv), soll, "{argv:?}");
        }
    }

    /// `--system-file` liest den Prompt aus der Datei.
    #[test]
    fn parser_vertrag_system_file() {
        let dir = std::env::temp_dir().join(format!("agentkit_vertrag_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let datei = dir.join("system.txt");
        std::fs::write(&datei, "Aus der Datei.\n").unwrap();
        let a = Args::parse(&v(&[
            "--system",
            "T",
            "--system-file",
            datei.to_str().unwrap(),
        ]));
        assert_eq!(a.system.as_deref(), Some("Aus der Datei.\n"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
