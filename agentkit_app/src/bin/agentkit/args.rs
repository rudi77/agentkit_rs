//! Kommandozeile und Profil → [`Args`]: Optionstabelle, Normalisierung, Parser.

use agentkit::{
    run_strategy_from_str, strategy_from_str, ExitCode, OutputFormat, RunStrategy, Strategy,
};

use super::verben::PLUGIN_DIR_KEY;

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
    pub(super) provider: String,
    pub(super) demo: bool,
    pub(super) max_steps: usize,
    /// Selbstverifikation vor der finalen Antwort (`--verify`).
    pub(super) verify: bool,
    /// Timeout (Sekunden) für run_shell (`--shell-timeout`, Default 120).
    pub(super) shell_timeout: u64,
    pub(super) no_subagents: bool,
    /// Das `swarm`-Tool: `--swarm` schaltet es an, `--no-swarm` aus. `None`
    /// heißt „nicht gesagt" — dann entscheidet `"swarm"` in config.json,
    /// sonst ist es aus (siehe [`agentkit_app::swarm_enabled`]).
    pub(super) swarm: Option<bool>,
    /// Limits of the `swarm` tool from config.json, set once at startup by
    /// `start::resolve_swarm`. Building an agent only reads them.
    pub(super) swarm_limits: agentkit_swarm::SwarmLimits,
    /// `--swarm-spec FILE`: a part of every swarm's specification that the
    /// model cannot change. Also switches the tool on.
    pub(super) swarm_spec: Option<String>,
    /// What `swarm_spec` holds, read once by `start::resolve_swarm`.
    pub(super) swarm_preset: Option<agentkit_swarm::SwarmPreset>,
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
    /// `--wire-api chat|responses`: Leitungsformat des OpenAI-Pfads. Wird wie
    /// die Denktiefe auf die Umgebung abgebildet (`OPENAI_WIRE_API`).
    pub(super) wire_api: Option<String>,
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
    pub(super) images: Vec<String>,
    /// `-o DATEI`: das Resultat in diese Datei statt auf stdout.
    pub(super) output: Option<String>,
    /// `-q`: stderr komplett stumm (Exit-Code trägt die Information).
    pub(super) quiet: bool,
}

impl Args {
    /// Setzt BEIDE Strategie-Felder aus einem Konfigurationswert: das Preamble
    /// (`strategy`) und den Ausführungs-Treiber (`run_strategy`). Eine Stelle
    /// für Flag und Profil, damit die zwei Felder nicht auseinanderlaufen —
    /// e.g. an explicit `-s react` must fully override a profile's
    /// `"strategy": "plan_execute"`.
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
        Args::try_parse_with(argv, base).unwrap_or_else(|e| exit_usage_error(&e))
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
            // Default aus der Umgebung (gespeist u. a. aus `"provider"` in
            // `~/.agentkit/config.json`); `--provider` überschreibt ihn weiterhin.
            provider: std::env::var("AGENTKIT_PROVIDER").unwrap_or_else(|_| "auto".to_string()),
            demo: false,
            max_steps: 600,
            verify: false,
            shell_timeout: 120,
            no_subagents: false,
            swarm: None,
            swarm_limits: Default::default(),
            swarm_spec: None,
            swarm_preset: None,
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
            wire_api: None,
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
            images: Vec::new(),
            output: None,
            quiet: false,
            stream_json: false,
        };
        // `--flag=value` in zwei Tokens aufspalten und `--` als Ende-der-Optionen-Marker
        // respektieren (GNU/POSIX): so greifen `--workspace=/tmp` und Prompts, die mit
        // `-` beginnen (`agentkit -- "-n als Text"`).
        let norm = normalize_args(argv);
        // Apply profiles first. Validate their timeout only if no later value overrides it.
        let mut profile_timeout = None;
        if let Some(v) = base {
            agentkit_app::profile::check(v).map_err(|e| format!("Command file: {e}"))?;
            apply_profile_value(&mut a, v, &mut profile_timeout)
                .map_err(|e| format!("Command file: {e}"))?;
        }
        // Several profiles add up, a later one wins: ignoring one could drop the
        // protection it asks for.
        let mut options = norm.iter().take_while(|arg| *arg != "--");
        while let Some(arg) = options.next() {
            let Some(opt) = finde(arg).filter(|o| matches!(o.wert, Pflicht)) else {
                continue;
            };
            let value = options.next();
            if let (OptId::Profile, Some(path)) = (&opt.id, value) {
                apply_profile(&mut a, path, &mut profile_timeout)?;
            }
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
            let Some(opt) = finde(arg) else {
                if arg.starts_with("-j") && arg[2..].parse::<usize>().is_ok() {
                    // `-j8` wie bei make/xargs, ohne Leerzeichen.
                    a.jobs = parse_jobs(&arg[2..]);
                } else if is_unknown_option(arg) {
                    // Abbruch statt Warnung: wer `--dry-rnu` tippt, bekäme sonst
                    // einen Lauf OHNE den verlangten Schutz — und Exit 0. Ein
                    // einzelnes `-` und negative Zahlen (`rechne -5 + 3`) bleiben
                    // Auftragstext.
                    return Err(unbekannte_option(arg));
                } else {
                    prompt.push(arg.clone());
                }
                continue;
            };
            let wert = opt.take_value(&mut it);
            if matches!(opt.wert, Wert::Pflicht) && wert.is_none() {
                return Err(format!("Option {arg} braucht einen Wert."));
            }
            let hat_wert = wert.is_some();
            // Bei `Wert::Pflicht` ist `wert` immer gesetzt; `v` erspart das
            // Auspacken in jedem Arm.
            let v = wert.unwrap_or_default();
            match opt.id {
                OptId::Workspace => a.workspace = v,
                OptId::Strategy => a.set_strategy(&v),
                OptId::Skills => {
                    // Mehrfach angebbar: Werte intern mit `;` verketten (Skills::new
                    // erschließt mehrere Wurzelverzeichnisse getrennt durch `;`).
                    // Verkettet wird aber nur mit VORHERIGEN `--skills`-Flags — ein
                    // Profilwert wird von der ersten Angabe ersetzt.
                    a.skills = Some(match a.skills.take() {
                        Some(prev) if skills_von_flag => format!("{prev};{v}"),
                        _ => v,
                    });
                    skills_von_flag = true;
                }
                OptId::Agents => a.agents = Some(v),
                OptId::AgentsOnly => a.agents_only = true,
                OptId::Provider => a.provider = v,
                OptId::MaxSteps => a.max_steps = parse_zahl(arg, &v)?,
                OptId::Verify => a.verify = true,
                OptId::ShellTimeout => a.shell_timeout = parse_zahl(arg, &v)?,
                OptId::Mode => match agentkit::SessionMode::parse(&v) {
                    Some(agentkit::SessionMode::Plan) => a.set_strategy("planning"),
                    Some(agentkit::SessionMode::Auto) => a.yes = true,
                    Some(agentkit::SessionMode::Ask) => a.yes = false,
                    None => {
                        return Err(format!(
                            "--mode '{v}' unbekannt (nachfragen | auto | plan)."
                        ))
                    }
                },
                OptId::Demo => a.demo = true,
                OptId::NoSubagents => a.no_subagents = true,
                OptId::Swarm => a.swarm = Some(true),
                OptId::NoSwarm => a.swarm = Some(false),
                OptId::SwarmSpec => {
                    a.swarm = Some(true);
                    a.swarm_spec = Some(v);
                }
                OptId::NoProjectInstructions => a.project_instructions = false,
                OptId::Yes => a.yes = true,
                OptId::Steps => a.steps = true,
                OptId::NoColor => a.no_color = true,
                OptId::Print => a.print_mode = true,
                OptId::Tui => a.tui = true,
                OptId::Repl => a.repl = true, // REPL erzwingen (auch bei gepiptem stdin)
                OptId::Format => {
                    // `stream_json` gilt als Schreibweise von `stream-json`,
                    // die Meldung nennt nur die eine.
                    let normalized = v.trim().to_lowercase().replace('_', "-");
                    check_value(opt, &v, &normalized, "unbekanntes Format")?;
                    a.set_format(&v)
                }
                OptId::DryRun => a.dry_run = true,
                OptId::MaxContext => a.max_context = parse_zahl(arg, &v)?,
                OptId::JsonRetries => a.json_retries = parse_zahl(arg, &v)?,
                OptId::McpConfig => a.mcp_config = Some(v),
                OptId::Mcp => {
                    if !v.is_empty() {
                        a.mcp_enable.push(v);
                    }
                }
                OptId::NoMcp => a.no_mcp = true,
                OptId::Session => a.session = Some(v),
                OptId::Model => a.model = Some(v),
                OptId::ReasoningEffort => {
                    if v.trim().is_empty() {
                        return Err("--reasoning-effort braucht eine Stufe".into());
                    }
                    a.reasoning_effort = Some(v.trim().to_owned());
                }
                OptId::WireApi => {
                    let normalized = v.trim().to_lowercase();
                    check_value(opt, &v, &normalized, "unbekannter Wert")?;
                    a.wire_api = Some(normalized);
                }
                OptId::Notify => a.notify = true,
                OptId::Continue => a.continue_last = true,
                // `--resume <datei>` ist nichts anderes als `--session <datei>`;
                // ohne Pfad die Auswahlliste.
                OptId::Resume => {
                    if hat_wert {
                        a.session = Some(v);
                    } else {
                        a.resume = true;
                    }
                }
                OptId::Ctx => a.ctx = Some(v),
                OptId::NoCtx => a.no_ctx = true,
                OptId::CtxBudget => a.ctx_budget = parse_zahl(arg, &v)?,
                OptId::CtxPolicy => a.ctx_policy = Some(v),
                OptId::CtxCompactionModel => a.ctx_compaction_model = Some(v),
                OptId::Graph => a.graph = Some(v),
                OptId::GraphReadonly => a.graph_readonly = true,
                OptId::NoGraph => a.no_graph = true,
                OptId::Consolidate => a.consolidate = true,
                OptId::GraphScope => a.graph_scope = Some(v),
                OptId::ProtectPaths => a.protect_paths = parse_protect_paths(&v),
                OptId::AllowRead => {
                    if !v.is_empty() {
                        a.allow_read.push(v);
                    }
                }
                OptId::AddDir => a.add_dirs.push(v),
                OptId::Ws => a.ws_name = Some(v),
                OptId::Trace => a.trace = Some(v),
                OptId::UsageFile => a.usage_file = Some(v),
                OptId::TokenLimit => a.token_limit = Some(parse_zahl(arg, &v)?).filter(|n| *n > 0),
                OptId::Hooks => a.hooks = Some(v),
                OptId::Tools => a.tools = Some(v),
                OptId::Check => a.check = true,
                OptId::Schema => a.schema = Some(v),
                OptId::Each => a.each = true,
                OptId::Jobs => a.jobs = parse_zahl::<usize>(arg, &v)?.max(1),
                OptId::Patch => a.patch = true,
                OptId::Cache => a.cache = Some(v),
                OptId::Timeout => {
                    a.timeout = Some(parse_duration(&v).ok_or_else(|| {
                        format!("--timeout: ungültige Dauer »{v}« (z. B. 90, 30s, 5m, 1h).")
                    })?);
                }
                OptId::Image => a.images.push(v),
                OptId::File => {
                    if !v.is_empty() {
                        a.files.push(v);
                    }
                }
                OptId::Output => a.output = Some(v),
                OptId::Quiet => a.quiet = true,
                OptId::System => a.system = Some(v),
                OptId::SystemFile => load_system_file(&mut a.system, &v)?,
                // Bereits vor der Schleife angewandt — hier nur den Wert konsumieren.
                OptId::Profile => {}
            }
        }
        if let (None, Some(value)) = (a.timeout, profile_timeout) {
            a.timeout = Some(parse_duration(&value).ok_or_else(|| {
                format!("Invalid profile timeout '{value}'. Try 90, 30s, 5m or 1h.")
            })?);
        }
        if !a.images.is_empty() && (a.tui || a.repl) {
            return Err("--image is for one-shot prompts. In the TUI use /image PATH.".into());
        }
        a.prompt = prompt.join(" ");
        // Ohne Werkzeuge gibt es nichts zu planen und nichts zu begründen: ein
        // ReAct- oder Plan-Preamble würde von Tools reden, die es nicht gibt.
        if a.tools_none() {
            a.set_strategy("plain");
        }
        a.provider = agentkit::demo::parse_provider(&a.provider)?;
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

/// Ob einer Option ein Wert folgt.
enum Wert {
    Ohne,
    Pflicht,
    /// Nur, wenn das nächste Token nicht mit `-` beginnt (`--resume [DATEI]`).
    Optional,
}

/// Each option needs both a declaration and a handler in [`Args::try_parse_with`].
/// Unused variants and missing match arms are compile errors.
#[deny(dead_code)]
enum OptId {
    Workspace,
    Strategy,
    Skills,
    Agents,
    AgentsOnly,
    Provider,
    MaxSteps,
    Verify,
    ShellTimeout,
    Mode,
    Demo,
    NoSubagents,
    Swarm,
    NoSwarm,
    SwarmSpec,
    NoProjectInstructions,
    Yes,
    Steps,
    NoColor,
    Print,
    Tui,
    Repl,
    Format,
    DryRun,
    MaxContext,
    JsonRetries,
    McpConfig,
    Mcp,
    NoMcp,
    Session,
    Model,
    ReasoningEffort,
    WireApi,
    Notify,
    Continue,
    Resume,
    Ctx,
    NoCtx,
    CtxBudget,
    CtxPolicy,
    CtxCompactionModel,
    Graph,
    GraphReadonly,
    NoGraph,
    Consolidate,
    GraphScope,
    ProtectPaths,
    AllowRead,
    AddDir,
    Ws,
    Trace,
    UsageFile,
    TokenLimit,
    Hooks,
    Tools,
    Check,
    Schema,
    Each,
    Jobs,
    Patch,
    Cache,
    Timeout,
    File,
    Image,
    Output,
    Quiet,
    System,
    SystemFile,
    Profile,
}

/// Eine Option des Hauptparsers.
pub(super) struct Opt {
    id: OptId,
    pub(super) namen: &'static [&'static str],
    wert: Wert,
    /// Die erlaubten Werte — nur dort gefüllt, wo der Parser gegen eine
    /// Liste prüft. Leer heißt: nicht geprüft (z. B. `-s`, das unbekannte
    /// Werte still als `react` nimmt).
    werte: &'static [&'static str],
}

impl Opt {
    /// Share arity and token consumption. The caller decides how to report
    /// missing values because the main CLI and work have different contracts.
    fn take_value(
        &self,
        it: &mut std::iter::Peekable<std::slice::Iter<'_, String>>,
    ) -> Option<String> {
        match self.wert {
            Wert::Ohne => None,
            Wert::Pflicht => it.next().cloned(),
            Wert::Optional => it.next_if(|s| !s.starts_with('-')).cloned(),
        }
    }
}

fn parse_protect_paths(value: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut class = false;
    for (i, c) in value.char_indices() {
        match c {
            // A comma in a class such as `[a,b]` belongs to the pattern.
            ',' if !class => {
                parts.push(String::new());
                continue;
            }
            '[' => class = value[i..].contains(']'),
            ']' => class = false,
            _ => {}
        }
        parts.last_mut().expect("never empty").push(c);
    }
    parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn load_system_file(system: &mut Option<String>, path: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("--system-file nicht lesbar ({path}): {e}"))?;
    *system = Some(text);
    Ok(())
}

use Wert::{Ohne, Optional, Pflicht};

/// Main options listed in the full CLI help.
#[rustfmt::skip]
pub(super) const OPTIONEN: &[Opt] = &[
    Opt { id: OptId::Workspace, namen: &["-w", "--workspace"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Strategy, namen: &["-s", "--strategy"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Skills, namen: &["--skills"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Agents, namen: &["--agents"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::AgentsOnly, namen: &["--agents-only"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Provider, namen: &["--provider"], wert: Pflicht, werte: &agentkit::demo::PROVIDERS },
    Opt { id: OptId::MaxSteps, namen: &["--max-steps"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Verify, namen: &["--verify"], wert: Ohne, werte: &[] },
    Opt { id: OptId::ShellTimeout, namen: &["--shell-timeout"], wert: Pflicht, werte: &[] },
    // Die Werte prüft `agentkit::SessionMode::parse` (es kennt auch `ask`).
    Opt { id: OptId::Mode, namen: &["--mode"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Demo, namen: &["--demo"], wert: Ohne, werte: &[] },
    Opt { id: OptId::NoSubagents, namen: &["--no-subagents"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Swarm, namen: &["--swarm"], wert: Ohne, werte: &[] },
    Opt { id: OptId::NoSwarm, namen: &["--no-swarm"], wert: Ohne, werte: &[] },
    Opt { id: OptId::SwarmSpec, namen: &["--swarm-spec"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::NoProjectInstructions, namen: &["--no-project-instructions"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Yes, namen: &["-y", "--yes"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Steps, namen: &["--steps"], wert: Ohne, werte: &[] },
    Opt { id: OptId::NoColor, namen: &["--no-color"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Print, namen: &["-p", "--print"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Tui, namen: &["--tui"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Repl, namen: &["--repl"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Format, namen: &["--format"], wert: Pflicht, werte: &["text", "json", "stream-json"] },
    Opt { id: OptId::DryRun, namen: &["--dry-run"], wert: Ohne, werte: &[] },
    Opt { id: OptId::MaxContext, namen: &["--max-context"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::JsonRetries, namen: &["--json-retries"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::McpConfig, namen: &["--mcp-config"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Mcp, namen: &["--mcp"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::NoMcp, namen: &["--no-mcp"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Session, namen: &["--session"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Model, namen: &["--model"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::ReasoningEffort, namen: &["--reasoning-effort"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::WireApi, namen: &["--wire-api"], wert: Pflicht, werte: &["chat", "responses"] },
    Opt { id: OptId::Notify, namen: &["--notify"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Continue, namen: &["--continue", "-c"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Resume, namen: &["--resume"], wert: Optional, werte: &[] },
    Opt { id: OptId::Ctx, namen: &["--ctx"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::NoCtx, namen: &["--no-ctx"], wert: Ohne, werte: &[] },
    Opt { id: OptId::CtxBudget, namen: &["--ctx-budget"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::CtxPolicy, namen: &["--ctx-policy"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::CtxCompactionModel, namen: &["--ctx-compaction-model"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Graph, namen: &["--graph"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::GraphReadonly, namen: &["--graph-readonly"], wert: Ohne, werte: &[] },
    Opt { id: OptId::NoGraph, namen: &["--no-graph"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Consolidate, namen: &["--consolidate"], wert: Ohne, werte: &[] },
    Opt { id: OptId::GraphScope, namen: &["--graph-scope"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::ProtectPaths, namen: &["--protect-paths"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::AllowRead, namen: &["--allow-read"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::AddDir, namen: &["--add-dir"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Ws, namen: &["--ws"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Trace, namen: &["--trace"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::UsageFile, namen: &["--usage-file"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::TokenLimit, namen: &["--token-limit"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Hooks, namen: &["--hooks"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Tools, namen: &["--tools"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Check, namen: &["--check"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Schema, namen: &["--schema"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Each, namen: &["--each"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Jobs, namen: &["-j", "--jobs"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Patch, namen: &["--patch"], wert: Ohne, werte: &[] },
    Opt { id: OptId::Cache, namen: &["--cache"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Timeout, namen: &["--timeout"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::File, namen: &["-f", "--file"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Output, namen: &["-o", "--output"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Quiet, namen: &["-q", "--quiet"], wert: Ohne, werte: &[] },
    Opt { id: OptId::System, namen: &["--system"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::SystemFile, namen: &["--system-file"], wert: Pflicht, werte: &[] },
    Opt { id: OptId::Profile, namen: &["--profile"], wert: Pflicht, werte: &[] },
];

/// Prüft den normalisierten Wert `normalized` gegen `opt.werte`; die Meldung nennt
/// den Wert, wie er eingegeben wurde (`raw`), und alle gültigen.
fn check_value(opt: &Opt, raw: &str, normalized: &str, what: &str) -> Result<(), String> {
    if opt.werte.contains(&normalized) {
        return Ok(());
    }
    Err(format!(
        "{}: {what} »{raw}« — gültig: {}.",
        opt.namen[0],
        opt.werte.join(", ")
    ))
}

/// [`OPTIONEN`] plus `--image`. All parser passes must consume its path, even
/// if it looks like a command such as `--upgrade`.
fn parser_options() -> impl Iterator<Item = &'static Opt> {
    const IMAGE_OPTION: Opt = Opt {
        id: OptId::Image,
        namen: &["--image"],
        wert: Pflicht,
        werte: &[],
    };
    OPTIONEN.iter().chain([&IMAGE_OPTION])
}

fn finde(name: &str) -> Option<&'static Opt> {
    parser_options().find(|o| o.namen.contains(&name))
}

/// Options consumed by the executable before dispatch to `agentkit_work`.
#[cfg(feature = "work")]
#[derive(Default)]
pub(super) struct WorkFrontendFlags {
    pub(super) rest: Vec<String>,
    /// Only explicit `--no-swarm` also disables the item-level swarm executor.
    pub(super) swarm: Option<bool>,
    pub(super) swarm_spec: Option<String>,
    pub(super) graph_dir: Option<String>,
    pub(super) graph_readonly: bool,
    pub(super) no_graph: bool,
    pub(super) no_ctx: bool,
    pub(super) trace_dir: Option<String>,
    pub(super) system: Option<String>,
    pub(super) ctx: Option<String>,
    pub(super) ctx_budget: Option<u32>,
    pub(super) graph_scope: Option<String>,
    /// Applied to every fresh agent built for an item attempt.
    pub(super) protect_paths: Vec<String>,
    /// The caller must refuse the call: an option has no value, or another
    /// option in its place (which may be `--dry-run`), or its value cannot be
    /// read.
    pub(super) error: Option<String>,
}

/// Extract frontend flags from work arguments. Only the selected options
/// consume values here. Keep everything else in order and as written for the
/// work parser, including options it will reject: the value of a work option
/// and the text after `--` may read like a frontend flag (`--title=--no-graph`).
#[cfg(feature = "work")]
pub(super) fn extract_frontend_flags(argv: &[String]) -> WorkFrontendFlags {
    let mut flags = WorkFrontendFlags {
        rest: Vec::with_capacity(argv.len()),
        ..Default::default()
    };
    let mut it = argv.iter().peekable();
    while let Some(arg) = it.next() {
        if arg == "--" {
            flags.rest.push(arg.clone());
            flags.rest.extend(it.cloned());
            break;
        }
        if agentkit_work::cli::takes_value(arg) {
            flags.rest.push(arg.clone());
            flags.rest.extend(it.next().cloned());
            continue;
        }
        let (name, attached) = match arg.split_once('=') {
            Some((name, v)) if name.starts_with("--") => (name, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        // The work parser refuses a frontend flag with attached text
        // (`--no-graph=x`): it is unknown there.
        let known = finde(name).filter(|o| attached.is_none() || matches!(o.wert, Pflicht));
        let Some(opt) = known else {
            flags.rest.push(arg.clone());
            continue;
        };
        let mut missing = false;
        let mut value = || {
            let next = it.next_if(|next| attached.is_none() && !next.starts_with('-'));
            // Empty is not a value either, as for the options of `work` itself.
            let value = attached.clone().or(next.cloned());
            let value = value.filter(|value| !value.trim().is_empty());
            missing = value.is_none();
            value
        };
        match opt.id {
            OptId::Swarm => flags.swarm = Some(true),
            OptId::NoSwarm => flags.swarm = Some(false),
            OptId::SwarmSpec => {
                flags.swarm = Some(true);
                flags.swarm_spec = value();
            }
            OptId::Graph => flags.graph_dir = value(),
            OptId::GraphReadonly => flags.graph_readonly = true,
            OptId::NoGraph => flags.no_graph = true,
            OptId::NoCtx => flags.no_ctx = true,
            OptId::GraphScope => flags.graph_scope = value(),
            OptId::ProtectPaths => {
                flags.protect_paths = parse_protect_paths(&value().unwrap_or_default())
            }
            OptId::Trace => flags.trace_dir = value(),
            OptId::Ctx => flags.ctx = value(),
            OptId::CtxBudget => match value().map(|v| parse_zahl(name, &v)).transpose() {
                Ok(budget) => flags.ctx_budget = budget,
                Err(e) => flags.error = Some(e),
            },
            // Free text, and as in the main CLI it may start with a dash.
            OptId::System => {
                flags.system = attached.clone().or_else(|| opt.take_value(&mut it));
                missing = flags.system.is_none();
            }
            OptId::SystemFile => {
                if let Some(path) = value() {
                    flags.error = load_system_file(&mut flags.system, &path).err();
                }
            }
            _ => flags.rest.push(arg.clone()),
        }
        if missing {
            flags.error = Some(format!(
                "Missing value for '{name}' in 'agentkit work'. A value that starts with \
                 '-' needs the form '{name}=VALUE'."
            ));
        }
        if flags.error.is_some() {
            break;
        }
    }
    flags
}

/// Prozess-Kommandos, die `main` vor dem Parsen abfängt.
pub(super) const META_OPTIONEN: &[&str] = &["-h", "--help", "-V", "--version", "--upgrade"];

/// Die Meldung zu einer unbekannten Option — mit der nächstliegenden
/// bekannten, wenn der Abstand nach einem Tippfehler aussieht. An option
/// without a value that got one (`--yes=false`) is named as such.
fn unbekannte_option(option: &str) -> String {
    let bekannte: Vec<&[&str]> = parser_options()
        .map(|o| o.namen)
        .chain([META_OPTIONEN])
        .collect();
    let meldung = match option.split_once('=') {
        Some((name, _)) if finde(name).is_some_and(|o| matches!(o.wert, Ohne)) => {
            format!("Option {name} nimmt keinen Wert.")
        }
        _ => agentkit_app::optionen::unbekannte_option(option, &bekannte),
    };
    format!("{meldung} (Gehört der Text zum Auftrag, ein `--` davor setzen.)")
}

/// Print a command-line error and exit with 3, the parser's exit code.
pub(super) fn exit_usage_error(e: &str) -> ! {
    eprintln!("[ERROR] {e}\n        Alle Optionen: agentkit --help");
    std::process::exit(ExitCode::ContextError.code());
}

/// Check the option names of a raw `argv` the way [`Args::try_parse_with`]
/// does: every option before `--` must be known, and an option that needs a
/// value must get one. Process commands that run before the parser
/// (`--upgrade`) call this first, so a bad command line fails with the
/// parser's error instead of running them (`--memory --upgrade` once made
/// `--upgrade` a file name; after #125 it would have started an update).
pub(super) fn check_option_names(argv: &[String]) -> Result<(), String> {
    let argv = normalize_args(argv);
    let mut it = argv.iter().take_while(|a| *a != "--").peekable();
    while let Some(arg) = it.next() {
        if META_OPTIONEN.contains(&arg.as_str()) {
            continue;
        }
        match finde(arg) {
            Some(opt) if matches!(opt.wert, Pflicht) => {
                if it.next().is_none() {
                    return Err(format!("Option {arg} braucht einen Wert."));
                }
            }
            Some(opt) if matches!(opt.wert, Optional) => {
                it.next_if(|s| !s.starts_with('-'));
            }
            Some(_) => {}
            None if is_unknown_option(arg) => return Err(unbekannte_option(arg)),
            None => {}
        }
    }
    Ok(())
}

/// A token that looks like an option but is none — the same rule as in
/// [`Args::try_parse_with`]: `-j8`, a lone `-` and negative numbers are not.
fn is_unknown_option(arg: &str) -> bool {
    let jobs = arg.starts_with("-j") && arg[2..].parse::<usize>().is_ok();
    !jobs && arg.starts_with('-') && arg.len() > 1 && arg.parse::<f64>().is_err()
}

/// Where does `flag` stand as an OPTION in the raw `argv`, i.e. before `--`
/// and not as the value of another option? (`agentkit -- "--upgrade"` is a
/// task.) After the verb `work` the options of the work CLI count too.
pub(super) fn meta_option_pos(argv: &[String], flag: &str) -> Option<usize> {
    let mut i = 0;
    while i < argv.len() && argv[i] != "--" {
        if argv[i] == flag {
            return Some(i);
        }
        // `--flag=value` carries its value in the same token; only the
        // separate form uses up the next one.
        if finde(&argv[i]).is_some_and(|o| matches!(o.wert, Pflicht))
            || (argv[0] == "work" && is_work_value_option(&argv[i]))
        {
            i += 1;
        }
        i += 1;
    }
    None
}

#[cfg(feature = "work")]
fn is_work_value_option(name: &str) -> bool {
    agentkit_work::cli::takes_value(name)
}

#[cfg(not(feature = "work"))]
fn is_work_value_option(_name: &str) -> bool {
    false
}

/// Zahlenwert einer Option — ein Tippfehler ist ein Fehler, kein Default.
pub(super) fn parse_zahl<T: std::str::FromStr>(option: &str, wert: &str) -> Result<T, String> {
    wert.trim()
        .parse()
        .map_err(|_| format!("{option}: »{wert}« ist keine gültige Zahl."))
}

/// `-j N` → mindestens 1.
fn parse_jobs(s: &str) -> usize {
    s.trim().parse::<usize>().unwrap_or(1).max(1)
}

/// Parse a timeout in seconds (including fractions), minutes or hours.
/// Reject values outside the range of nonzero durations after rounding.
pub(super) fn parse_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    let (zahl, faktor) = match s.char_indices().last()? {
        (i, 's') => (&s[..i], 1.0),
        (i, 'm') => (&s[..i], 60.0),
        (i, 'h') => (&s[..i], 3600.0),
        _ => (s, 1.0),
    };
    let secs = zahl.trim().parse::<f64>().ok()? * faktor;
    std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|duration| !duration.is_zero())
}

/// `--format`-Wert -> [`OutputFormat`] (unbekannt => Text).
fn parse_format(s: &str) -> OutputFormat {
    match s.trim().to_lowercase().as_str() {
        "json" => OutputFormat::Json,
        _ => OutputFormat::Text,
    }
}

/// Early profile loading must skip option values just like the main parser.
/// The caller has already normalized `--flag=value` pairs.
#[cfg_attr(not(feature = "viz"), allow(dead_code))]
pub(super) fn find_flag_value(argv: &[String], flag: &str) -> Option<String> {
    meta_option_pos(argv, flag).and_then(|i| argv.get(i + 1).cloned())
}

/// Split long options at `=`, leaving required values and literal text after
/// `--` intact. Splitting a value could turn part of it into another option.
pub(super) fn normalize_args(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            out.push(a.clone());
            out.extend(it.cloned());
            break;
        }
        if a.starts_with("--") && a.len() > 2 {
            if let Some((k, v)) = a.split_once('=') {
                // An option without a value stays in one piece, which the
                // parser refuses: `--yes=false` must not say yes. The value of
                // `--resume` must never become an option or the end of them.
                let whole = match finde(k).map(|o| &o.wert) {
                    Some(Ohne) => true,
                    Some(Optional) => v.starts_with('-'),
                    Some(Pflicht) => false,
                    None => META_OPTIONEN.contains(&k),
                };
                if whole {
                    out.push(a.clone());
                    continue;
                }
                out.push(k.to_string());
                out.push(v.to_string());
                continue;
            }
        }
        out.push(a.clone());
        if finde(a).is_some_and(|o| matches!(o.wert, Pflicht)) {
            out.extend(it.next().cloned());
        }
    }
    out
}

/// Apply a JSON or Markdown profile before processing explicit CLI flags.
/// As in `agentkit run NAME`, Markdown front matter supplies the settings
/// and the body supplies the system prompt.
///
/// Optional fields include `system` (text), `system_file` (path), `workspace`,
/// `skills`, `agents`, `provider`, `strategy` (react|plan|plain|planning|plan_execute),
/// `max_steps`, `no_subagents`, `no_project_instructions`, `demo`, `format` (text|json),
/// `dry_run`, `mcp_config`, `mcp` (list), `no_mcp`, `tools`, `schema`, `check`, `timeout`,
/// `cache` and `model`. For `plan_execute`, `strategy_params` accepts `max_plan_steps`,
/// `plan_max_steps`, `step_max_steps`, `reflect`, `max_rework_per_step` and `max_replans`.
///
/// An unknown setting or a value of the wrong type is an error, like an unknown
/// option on the command line (`agentkit_app::profile`).
fn apply_profile(a: &mut Args, path: &str, timeout: &mut Option<String>) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("--profile nicht lesbar ({path}): {e}"))?;
    let datei = std::path::Path::new(path);
    let ist_befehl = datei
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    let v: serde_json::Value = if ist_befehl {
        let base = datei.parent().unwrap_or(std::path::Path::new("."));
        super::verben::check_settings_closed(&text)
            .map_err(|e| format!("--profile {path}: {e}"))?;
        super::verben::command_profile(&text, base)
    } else {
        serde_json::from_str(&text)
            .map_err(|e| format!("--profile kein gültiges JSON ({path}): {e}"))?
    };
    agentkit_app::profile::check(&v)
        .and_then(|()| apply_profile_value(a, &v, timeout))
        .map_err(|e| format!("--profile {path}: {e}"))
}

/// Apply settings from a custom command or `--profile FILE`. Keep the raw
/// timeout separately so a later profile or CLI flag can override it. Fails
/// if `system_file` cannot be read.
fn apply_profile_value(
    a: &mut Args,
    v: &serde_json::Value,
    timeout: &mut Option<String>,
) -> Result<(), String> {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool());

    if let Some(sys) = s("system") {
        a.system = Some(sys);
    }
    if let Some(file) = s("system_file") {
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("system_file nicht lesbar ({file}): {e}"))?;
        a.system = Some(text);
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
    if let Some(x) = b("swarm") {
        a.swarm = Some(x);
    }
    // Nur `true` wirkt: `"no_swarm": false` heißt „nicht abschalten", nicht
    // „zuschalten" — sonst könnte ein Plugin-Befehl, der nur `no_swarm`
    // setzen darf (`packages::COMMAND_KEYS`), das Opt-in-Tool einschalten.
    if b("no_swarm") == Some(true) {
        a.swarm = Some(false);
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
        Some(serde_json::Value::Number(n)) => *timeout = Some(n.to_string()),
        Some(serde_json::Value::String(t)) => *timeout = Some(t.clone()),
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
    Ok(())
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

    /// `--profile` nimmt auch eine Befehlsdatei (`.md`): Frontmatter sind die
    /// Einstellungen, der Text ist der System-Prompt — dieselbe Datei wie für
    /// `agentkit run NAME`. Ein Flag schlägt auch dieses Profil.
    #[test]
    fn profile_nimmt_eine_befehlsdatei() {
        let dir = std::env::temp_dir().join(format!("agentkit_prof_md_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let profil = dir.join("stufe.md");
        std::fs::write(
            &profil,
            "---\nmax_steps: 7\nno_subagents: true\n---\nDu bist die Prüf-Stufe.\n",
        )
        .unwrap();

        let a = Args::parse(&v(&["--profile", profil.to_str().unwrap(), "frage"]));
        assert_eq!(a.system.as_deref(), Some("Du bist die Prüf-Stufe."));
        assert_eq!(a.max_steps, 7);
        assert!(a.no_subagents);

        let mit_flag = Args::parse(&v(&[
            "--profile",
            profil.to_str().unwrap(),
            "--max-steps",
            "3",
            "frage",
        ]));
        assert_eq!(mit_flag.max_steps, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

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

    /// The options removed in #125/#126 are ordinary unknown options now: no
    /// transition message, the same error as any typo (exit 3 via `parse_with`).
    #[test]
    fn removed_options_are_unknown() {
        for option in ["--memory", "--react", "--plan", "--plain"] {
            let e = parse_fehler(&[option, "x"]);
            assert!(
                e.starts_with(&format!("Unbekannte Option {option}")),
                "{option}: {e}"
            );
        }
    }

    /// Das `swarm`-Tool ist Opt-in. Ein Befehl oder Profil darf es mit
    /// `"swarm": true` zuschalten und mit `"no_swarm": true` abschalten —
    /// `"no_swarm": false` schaltet NICHT zu: diesen Schlüssel darf auch ein
    /// Plugin-Befehl setzen, `swarm` nicht.
    #[test]
    fn profil_schluessel_no_swarm_schaltet_nur_ab() {
        let mit = |profil: serde_json::Value, argv: &[&str]| {
            Args::try_parse_with(&v(argv), Some(&profil)).unwrap().swarm
        };
        assert_eq!(mit(serde_json::json!({"no_swarm": false}), &["x"]), None);
        assert_eq!(
            mit(serde_json::json!({"no_swarm": true}), &["x"]),
            Some(false)
        );
        assert_eq!(mit(serde_json::json!({"swarm": true}), &["x"]), Some(true));
        // Ein ausdrückliches Flag gewinnt über das Profil.
        assert_eq!(
            mit(serde_json::json!({"swarm": true}), &["--no-swarm", "x"]),
            Some(false)
        );
        assert_eq!(
            mit(serde_json::json!({"no_swarm": true}), &["--swarm", "x"]),
            Some(true)
        );
    }

    #[test]
    fn timeout_must_fit_a_nonzero_duration() {
        for value in ["1e30", "1e16h", "1e-12", "NaN", "inf", "-1"] {
            let error = parse_fehler(&["--timeout", value, "task"]);
            assert!(
                error.contains("--timeout") && error.contains(value),
                "{error}"
            );
        }
        let args = Args::parse(&v(&["--timeout=1e-9", "task"]));
        assert_eq!(args.timeout, Some(std::time::Duration::from_nanos(1)));
    }

    /// A setting that cannot take effect must not pass in silence: the run
    /// would go on without the protection the profile asks for.
    #[test]
    fn a_profile_with_a_wrong_setting_is_refused() {
        let dir = std::env::temp_dir().join(format!("agentkit_prof_bad_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text, key) in [
            ("a.md", "---\ndry_run: yes\n---\nYou.\n", "dry_run"),
            ("b.json", r#"{"dry_run": "true"}"#, "dry_run"),
            ("c.json", r#"{"protect_paths": ["a"]}"#, "protect_paths"),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            let argv = v(&["--profile", path.to_str().unwrap(), "task"]);
            let error = Args::try_parse_with(&argv, None).err().unwrap();
            assert!(error.contains(key) && error.contains(name), "{error}");
        }
        let _ = std::fs::remove_dir_all(&dir);

        let command = super::super::verben::command_profile("---\nmax_steps: many\n---\n", &dir);
        let error = Args::try_parse_with(&[], Some(&command)).err().unwrap();
        assert!(error.contains("max_steps"), "{error}");
    }

    /// A stage of a pipeline must not run without the settings it was given.
    #[test]
    fn an_unreadable_settings_file_stops_the_run() {
        let dir = std::env::temp_dir().join(format!("agentkit_prof_gone_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let (gone, broken) = (path("gone.txt"), path("broken.json"));
        std::fs::write(&broken, "{broken").unwrap();
        let inner = serde_json::json!({"system": "You.", "system_file": gone});
        let outer = path("outer.json");
        std::fs::write(&outer, inner.to_string()).unwrap();

        for (option, file) in [
            ("--profile", &gone),
            ("--profile", &broken),
            ("--profile", &outer),
            ("--system-file", &gone),
        ] {
            let error = parse_fehler(&[option, file, "task"]);
            assert!(error.contains(option) && error.contains(file), "{error}");
        }
        assert!(parse_fehler(&["--profile", &outer]).contains(&gone));
        // The settings of this file are not closed, so none of them would count.
        let open = path("open.md");
        std::fs::write(&open, "---\ntools: none\ndry_run: true\n").unwrap();
        assert!(parse_fehler(&["--profile", &open]).contains("open.md"));
        // A word of the task between the profiles that is also a verb.
        let good = path("good.json");
        std::fs::write(&good, "{}").unwrap();
        for option in [&["-p"][..], &["--yes"], &[]] {
            let argv = [&["--profile", &good, "work"], option, &["--profile", &gone]].concat();
            assert!(parse_fehler(&argv).contains(&gone), "{argv:?}");
        }
        // The same setting in the file of an own command.
        let error = Args::try_parse_with(&[], Some(&inner)).err().unwrap();
        assert!(error.contains(&gone), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn several_profiles_add_up_and_the_later_one_wins() {
        let dir = std::env::temp_dir().join(format!("agentkit_prof_two_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let defaults = write("defaults.json", r#"{"model": "m", "max_steps": 3}"#);
        let safe = write("safe.json", r#"{"dry_run": true, "max_steps": 5}"#);
        let wrong = write("wrong.json", r#"{"dry_run": null}"#);

        let argv = v(&["--profile", &defaults, "--profile", &safe, "task"]);
        let a = Args::try_parse_with(&argv, None).unwrap();
        assert!(a.dry_run);
        assert_eq!((a.model.as_deref(), a.max_steps), (Some("m"), 5));
        assert_eq!(a.prompt, "task");
        let argv = v(&["--profile", &defaults, "--profile", &wrong, "task"]);
        let error = Args::try_parse_with(&argv, None).err().unwrap();
        assert!(error.contains("dry_run"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_only_the_effective_profile_timeout() {
        let valid = serde_json::json!({"timeout": 1.5});
        let args = Args::try_parse_with(&[], Some(&valid)).unwrap();
        assert_eq!(args.timeout, Some(std::time::Duration::from_millis(1500)));

        for value in [serde_json::json!(1e30), serde_json::json!("1e-12")] {
            let profile = serde_json::json!({"timeout": value});
            let error = Args::try_parse_with(&[], Some(&profile)).err().unwrap();
            assert!(error.contains("timeout"), "{error}");

            let args = Args::try_parse_with(&v(&["--timeout", "2s"]), Some(&profile)).unwrap();
            assert_eq!(args.timeout, Some(std::time::Duration::from_secs(2)));
        }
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

    /// Ein Tippfehler im Leitungsformat fällt nicht still auf `chat` zurück.
    #[test]
    fn unknown_wire_api_is_rejected() {
        let e = parse_fehler(&["--wire-api", "response", "x"]);
        assert_eq!(
            e,
            "--wire-api: unbekannter Wert »response« — gültig: chat, responses."
        );
    }

    /// Die Tabelle darf dem Parser nicht davonlaufen: jeder Name ist bekannt
    /// und steht nur einmal da, genau die mit Pflichtwert verlangen einen,
    /// eine Option ohne Wert lässt das nächste Token als Auftrag stehen, und
    /// `Wert::Optional` nimmt es. Zeile ohne `match`-Arm und Arm ohne Zeile
    /// fängt schon der Compiler ab (siehe `OptId`).
    #[test]
    fn optionslisten_passen_zum_parser() {
        let mut gesehen = std::collections::BTreeSet::new();
        for opt in OPTIONEN {
            for flag in opt.namen {
                assert!(gesehen.insert(*flag), "{flag} steht zweimal in OPTIONEN");
                assert!(!META_OPTIONEN.contains(flag), "{flag} ist auch Meta-Option");
                // Nur für Optionen ohne Pflichtwert: `--ws x` läse sonst im
                // echten Benutzerverzeichnis.
                let danach = || Args::try_parse_with(&v(&[flag, "x"]), None).map(|a| a.prompt);
                match opt.wert {
                    Wert::Pflicht => {
                        let e = parse_fehler(&[flag]);
                        assert!(e.contains("braucht einen Wert"), "{flag}: {e}");
                    }
                    Wert::Ohne => assert_eq!(
                        danach().as_deref(),
                        Ok("x"),
                        "{flag} sollte ohne Wert gültig sein"
                    ),
                    Wert::Optional => {
                        assert!(Args::try_parse_with(&v(&[flag]), None).is_ok(), "{flag}");
                        assert_eq!(danach().as_deref(), Ok(""), "{flag}");
                    }
                }
            }
        }
        let ids: std::collections::HashSet<_> = OPTIONEN
            .iter()
            .map(|o| std::mem::discriminant(&o.id))
            .collect();
        assert_eq!(ids.len(), OPTIONEN.len(), "eine OptId steht in zwei Zeilen");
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

    /// A command line the parser rejects never reaches `--upgrade`: the
    /// parser's error wins. `--upgrade [VERSION]` alone stays valid.
    #[test]
    fn upgrade_needs_a_valid_command_line() {
        let ok = |xs: &[&str]| check_option_names(&v(xs));
        assert!(ok(&["--upgrade"]).is_ok());
        assert!(ok(&["--upgrade", "0.34.0"]).is_ok());
        assert!(ok(&[
            "--upgrade",
            "v0.34.0",
            "--demo",
            "-j8",
            "--workspace=d",
            "--",
            "--bogus"
        ])
        .is_ok());
        assert!(ok(&["--resume", "--upgrade"]).is_ok());
        let e = ok(&["--memory", "--upgrade", "--demo"]).unwrap_err();
        assert!(e.starts_with("Unbekannte Option --memory"), "{e}");
        assert!(ok(&["--upgrade", "--dry-rnu"]).is_err());
        assert!(ok(&["--upgrade", "-w"]).is_err());
    }

    /// `--flag=value` never turns into two options or into text for the task.
    #[test]
    fn an_attached_value_that_does_not_fit_stops_everything() {
        for wrong in [
            "--yes=false",
            "--version=false",
            "--resume=--",
            "--resume=-y",
        ] {
            let argv = v(&["--yes", wrong, "--upgrade"]);
            assert!(check_option_names(&argv).is_err(), "{wrong}");
            let error = parse_fehler(&["--yes", wrong, "--yes=false", "x"]);
            assert!(error.contains(wrong.split('=').next().unwrap()), "{error}");
        }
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

    #[test]
    fn image_requires_a_path_and_consumes_option_like_values() {
        assert!(parse_fehler(&["--image"]).contains("braucht einen Wert"));
        let argv = v(&["--image", "--upgrade", "--", "--image"]);
        assert_eq!(meta_option_pos(&argv, "--upgrade"), None);
        check_option_names(&argv).unwrap();
        let args = Args::try_parse_with(&argv, None).unwrap();
        assert_eq!(args.images, ["--upgrade"]);
        assert_eq!(args.prompt, "--image");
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
            "verify" => format!("{:?}", a.verify),
            "shell_timeout" => format!("{:?}", a.shell_timeout),
            "demo" => format!("{:?}", a.demo),
            "no_subagents" => format!("{:?}", a.no_subagents),
            "swarm" => format!("{:?}", a.swarm),
            "swarm_spec" => format!("{:?}", a.swarm_spec),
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
            "wire_api" => format!("{:?}", a.wire_api),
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
        // `plan` is no longer advertised, but still parsed.
        (&["-s", "plan"], &[("strategy", "Plan"), ("run_strategy", "Direct(Plan)")]),
        // The last strategy wins, preamble and driver alike.
        (&["-s", "plan", "-s", "react"], &[("strategy", "React"), ("run_strategy", "Direct(React)")]),
        (&["--agents", "a;b"], &[("agents", r#"Some("a;b")"#)]),
        (&["--agents-only"], &[("agents_only", "true")]),
        (&["--verify"], &[("verify", "true")]),
        (&["--shell-timeout", "30"], &[("shell_timeout", "30")]),
        (&["--demo"], &[("demo", "true")]),
        (&["--no-subagents"], &[("no_subagents", "true")]),
        (&["--swarm"], &[("swarm", "Some(true)")]),
        (&["--no-swarm"], &[("swarm", "Some(false)")]),
        (&["--swarm", "--no-swarm"], &[("swarm", "Some(false)")]),
        (&["--swarm-spec", "s.json"], &[("swarm", "Some(true)"), ("swarm_spec", r#"Some("s.json")"#)]),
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
        (&["--wire-api", " Responses "], &[("wire_api", r#"Some("responses")"#)]),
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
        // Negative Zahlen sind Auftragstext, auch mit Nachkommastellen.
        (&["rechne", "-1.5", "mal", "2"], &[("prompt", r#""rechne -1.5 mal 2""#)]),
    ];

    /// Optionen, deren Feld ein älterer Test schon prüft (in Klammern der
    /// Test). Sie hier noch einmal aufzuführen, wäre ein Duplikat.
    const ANDERSWO_GEPRUEFT: &[&str] = &[
        "--workspace",  // parse_flag_equals_is_applied
        "--skills",     // mehrfaches_skills_flag_wird_verkettet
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
        "-p",            // parse_double_dash_prompt_starting_with_dash
        "--system-file", // parser_vertrag_system_file, an_unreadable_settings_file_…
        "--profile",     // skills_flag_ersetzt_profilwert_statt_anzuhaengen
        "--ws",          // parser_vertrag_fehlermeldungen (nur der Fehlerfall: ein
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
        let ohne: Vec<&&str> = OPTIONEN
            .iter()
            .flat_map(|o| o.namen)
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
            // A value on an option without one: `--yes=false` must not say yes.
            (
                &["--demo=ja"],
                format!("Option --demo nimmt keinen Wert.{HINWEIS}"),
            ),
            (
                &["--yes=false", "x"],
                format!("Option --yes nimmt keinen Wert.{HINWEIS}"),
            ),
            (
                &["--no-graph="],
                format!("Option --no-graph nimmt keinen Wert.{HINWEIS}"),
            ),
            (
                &["--dry-run=--yes"],
                format!("Option --dry-run nimmt keinen Wert.{HINWEIS}"),
            ),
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
                "Unbekannter Anbieter »opnai« — gültig: auto, azure, openai, openai/responses, anthropic, demo."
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

    #[test]
    fn protected_paths_are_split_outside_of_a_class() {
        for (value, parts) in [
            ("a, b/*.py ,", &["a", "b/*.py"][..]),
            ("src/[a,b,c].py,x", &["src/[a,b,c].py", "x"]),
            ("a[1,b", &["a[1", "b"]),
        ] {
            assert_eq!(parse_protect_paths(value), parts);
        }
    }
}
