//! The MCP servers of a session, declared in `.mcp.json` and switched on and
//! off by the frontends (pipe, REPL, TUI).
//!
//! [`McpHub`] holds one entry per server with its session. The list is fixed
//! after the connect; what changes later sits behind atomics, locks and a
//! set-once cell: whether a server is on and wanted, its active tools, and the
//! session of a server that connected only on a retry. So the hub can be shared
//! through `Arc`: the `task` tool reads the servers active right now when it
//! starts a sub-agent. `register_enabled` puts the tools of the active servers into a
//! `ToolRegistry` as `mcp__<server>__<tool>`, for main and sub-agents alike.

#[cfg(feature = "mcp-http")]
use super::config::session_header_warnings;
use super::config::{merge_specs, same_file, shadow_warnings};
use super::session::{ask_to_start, Launch, MAX_RESTARTS};
use super::{discover_mcp_config, load_mcp_config, resource, tool_names_of, user_mcp_config};
use super::{MCPClient, McpServerSpec, RESOURCE_TOOL};
use crate::agent::{Agent, RunHandle};
use crate::coding::ApproveFn;
use crate::tools::ToolRegistry;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Ermittelt aus dem Tool-Angebot eines Servers und seiner Allowlist die aktiven
/// Tools sowie die Allowlist-Einträge, die der Server GAR NICHT anbietet.
///
/// Leere `allowlist` -> alle `angeboten` sind aktiv, keine unbekannten Einträge.
/// Sonst -> aktiv ist die Schnittmenge; der zweite Rückgabewert (sortiert, ohne
/// Duplikate) ist für eine Warnung im Frontend gedacht — ein Tippfehler in der
/// Allowlist soll ein Tool nicht stillschweigend verschlucken, sondern auffallen.
pub(super) fn aktive_tools(
    angeboten: &[String],
    allowlist: &[String],
) -> (BTreeSet<String>, Vec<String>) {
    if allowlist.is_empty() {
        return (angeboten.iter().cloned().collect(), Vec::new());
    }
    let angeboten_set: BTreeSet<&str> = angeboten.iter().map(String::as_str).collect();
    let mut aktiv = BTreeSet::new();
    let mut unbekannt = BTreeSet::new();
    for name in allowlist {
        if angeboten_set.contains(name.as_str()) {
            aktiv.insert(name.clone());
        } else {
            unbekannt.insert(name.clone());
        }
    }
    (aktiv, unbekannt.into_iter().collect())
}

/// Welche Einträge der `tools`-Allowlist der Server gar nicht anbietet (= Tippfehler).
/// Reine Funktion, damit beide Fälle ohne laufenden Server-Prozess testbar sind:
/// `verbunden == false` liefert IMMER eine leere Liste, weil ein nicht gestarteter
/// Server nichts anbietet und dann auch die vollständig korrekte Allowlist als
/// „unbekannt" gälte — die Warnung wäre schlicht falsch.
pub(super) fn unbekannte_tools(
    verbunden: bool,
    angeboten: &[String],
    allowlist: &[String],
) -> Vec<String> {
    if !verbunden {
        return Vec::new();
    }
    aktive_tools(angeboten, allowlist).1
}

/// Wie ein Frontend die Tool-Anzahl eines Servers benennt: `"{aktiv}/{angeboten}
/// Tools"`, sobald ein Tool-Filter greift, sonst nur `"{angeboten} Tools"`.
/// Bewusst hier und nicht im Frontend: REPL und TUI trafen dieselbe Entscheidung
/// vorher unabhängig voneinander und liefen bei der ersten Änderung auseinander.
pub fn tool_count_label(aktiv: usize, angeboten: usize) -> String {
    if aktiv < angeboten {
        format!("{aktiv}/{angeboten} Tools")
    } else {
        format!("{angeboten} Tools")
    }
}

/// Namens-Präfix für die Tools eines Servers: `mcp__<server>__<tool>` (wie Claude
/// Code) — verhindert Kollisionen mit lokalen Tools und zwischen Servern.
pub fn mcp_prefix(server: &str) -> String {
    format!("mcp__{server}__")
}

/// One server in the [`McpHub`]: declaration, connected session (if any) and
/// enable flag.
pub struct McpServer {
    pub spec: McpServerSpec,
    /// `Some` when the handshake at start succeeded, otherwise its reason is in
    /// `error`. A later successful retry ([`McpHub::retry`]) does not change
    /// these two fields; [`McpServer::connection`] and
    /// [`McpServer::last_error`] give the current state.
    pub client: Option<MCPClient>,
    /// Atomic so the hub stays switchable through `&self` and shareable via `Arc`.
    pub enabled: AtomicBool,
    /// Why the connect at start failed; see `client`.
    pub error: Option<String>,
    /// Aktuell aktive Tools dieses Servers (Schnittmenge aus Angebot und
    /// `spec.tools`, siehe [`aktive_tools`]). `Mutex` statt `AtomicBool`, weil es
    /// eine Menge ist, kein Flag — gesperrt wird nur beim Umschalten
    /// ([`McpHub::set_tool_enabled`]) und beim Neuaufbau der Registry
    /// ([`McpHub::register_enabled`]), also kein heißer Pfad: ein Tool-*Call*
    /// nimmt diesen Lock nicht.
    active_tools: Mutex<BTreeSet<String>>,
    /// All tool names the server offered at start, sorted, computed ONCE. The
    /// TUI reads them per frame and per key press; without the cache every
    /// read would allocate and sort the list again. A server connected by a
    /// retry keeps its names in `late`.
    tool_names: Vec<String>,
    /// Whether this server should be on: the start configuration's choice,
    /// until the user switches it ([`McpHub::set_enabled`]). A retry that
    /// connects it switches it on only then, and the retry before a run
    /// skips it otherwise. Atomic like `enabled`.
    wanted: AtomicBool,
    /// The session of a retry that connected the server after a failed start.
    /// Set at most once, so readers get plain references like for `client`.
    late: OnceLock<LateConnect>,
    pub(super) retry: Mutex<RetryState>,
}

/// A server that connected on a retry, with its sorted tool names.
struct LateConnect {
    client: MCPClient,
    tool_names: Vec<String>,
}

/// Connect retries of one server that failed at start.
#[derive(Default)]
pub(super) struct RetryState {
    /// Attempts started so far, bounded by [`MAX_CONNECT_RETRIES`].
    attempts: u32,
    /// The retry before a run ([`McpHub::retry_before_run`]) was used.
    before_run_used: bool,
    /// A retry is connecting right now; a second one is refused, not queued.
    running: bool,
    /// Why the latest retry failed.
    error: Option<String>,
}

/// How often a server that failed at start is tried again per session, the
/// explicit retries and the one before a run together. Bounds a server that
/// never comes up, like [`MAX_RESTARTS`] bounds one that keeps crashing.
pub(super) const MAX_CONNECT_RETRIES: u32 = MAX_RESTARTS;

/// The result of one connect retry ([`McpHub::retry`],
/// [`McpHub::retry_before_run`]).
#[derive(Debug, Clone, PartialEq)]
pub struct McpRetry {
    pub server: String,
    /// `Ok(on)`: connected; `on` tells whether it is switched on for the agent.
    pub outcome: Result<bool, String>,
    /// From [`McpHub::retry_before_run`]: its tools are there for the run
    /// that starts now, not only from the next turn.
    pub before_run: bool,
    /// Available tools after filtering, including the shared [`RESOURCE_TOOL`]
    /// when this server contributes resources. Zero unless connected and on.
    pub tools: usize,
}

impl McpRetry {
    /// Whether the server is connected now.
    pub fn connected(&self) -> bool {
        self.outcome.is_ok()
    }

    /// The line a frontend shows for this retry.
    pub fn message(&self) -> String {
        let name = &self.server;
        match &self.outcome {
            Ok(true) if self.tools == 0 => format!(
                "MCP server '{name}' connected on retry, but none of its tools is active \
                 (tool allowlist or tool filter)."
            ),
            Ok(true) if self.before_run => format!(
                "MCP server '{name}' connected on retry; its tools are available in this run."
            ),
            Ok(true) => format!(
                "MCP server '{name}' connected on retry; its tools are available from the \
                 next turn."
            ),
            Ok(false) => format!(
                "MCP server '{name}' connected on retry; it is switched off, switch it on to \
                 use its tools."
            ),
            Err(e) => format!("MCP server '{name}' is still not connected: {e}"),
        }
    }
}

impl McpServer {
    pub fn name(&self) -> &str {
        &self.spec.name
    }
    /// The session to the server: from the start, or from a retry that
    /// connected it later. `None` while it is not connected.
    pub fn connection(&self) -> Option<&MCPClient> {
        self.client
            .as_ref()
            .or_else(|| self.late.get().map(|l| &l.client))
    }
    /// Why the server is not connected: the latest retry's error, else the
    /// one from the start. `None` once it is connected.
    pub fn last_error(&self) -> Option<String> {
        if self.is_connected() {
            return None;
        }
        let retry = self.retry.lock().unwrap().error.clone();
        retry.or_else(|| self.error.clone())
    }
    /// Number of offered tools (0 when not connected).
    pub fn tool_count(&self) -> usize {
        self.connection().map_or(0, |c| c.tools.len())
    }
    #[cfg(all(test, feature = "tui"))]
    pub(crate) fn set_tool_names(&mut self, names: Vec<String>) {
        self.tool_names = names;
    }
    /// All tool names the server offers, sorted (empty when not connected).
    pub fn tool_names(&self) -> &[String] {
        self.late.get().map_or(&self.tool_names, |l| &l.tool_names)
    }
    /// Einträge der `tools`-Allowlist, die der Server gar nicht anbietet — ein
    /// Tippfehler, vor dem das Frontend warnen soll. **Nur bei verbundenem
    /// Server aussagekräftig**: ein Server, der nicht startet, bietet gar nichts
    /// an, und die vollständige (korrekte!) Allowlist sähe dann wie ein einziger
    /// Tippfehler aus. Deshalb hier leer, solange nicht verbunden — der Grund
    /// steht dann ohnehin in `error`.
    pub fn unknown_tools(&self) -> Vec<String> {
        unbekannte_tools(self.is_connected(), self.tool_names(), &self.spec.tools)
    }
    pub fn is_connected(&self) -> bool {
        self.connection().is_some()
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
    /// Ist `tool` in der aktiven Menge dieses Servers?
    pub fn is_tool_enabled(&self, tool: &str) -> bool {
        self.active_tools.lock().unwrap().contains(tool)
    }
    /// Anzahl aktuell aktiver Tools (0, falls nicht verbunden oder die Allowlist
    /// nichts trifft).
    pub fn active_tool_count(&self) -> usize {
        self.active_tools.lock().unwrap().len()
    }

    fn available_tool_count(&self, filter: Option<&ToolFilter>) -> usize {
        let allowed = |name: &str| filter.map_or(true, |keep| keep(name));
        let prefix = mcp_prefix(self.name());
        let active = self.active_tools.lock().unwrap().clone();
        let tools = active
            .iter()
            .filter(|t| allowed(&format!("{prefix}{t}")))
            .count();
        tools
            + usize::from(
                allowed(RESOURCE_TOOL)
                    && self.connection().is_some_and(MCPClient::offers_resources),
            )
    }

    fn set(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Whether [`McpHub::retry_before_run`] would try this server: failed at
    /// start, not connected, wanted on, not tried before a run yet, below the
    /// bound and no retry running.
    fn due_before_run(&self) -> bool {
        let retry = self.retry.lock().unwrap();
        self.due_before_run_locked(&retry)
    }

    fn due_before_run_locked(&self, retry: &RetryState) -> bool {
        self.error.is_some()
            && !self.is_connected()
            && self.wanted.load(Ordering::Relaxed)
            && !retry.before_run_used
            && !retry.running
            && retry.attempts < MAX_CONNECT_RETRIES
    }

    /// Checks [`McpServer::due_before_run`] and marks the retry before a run
    /// used under one lock, so two callers never both take it.
    fn take_before_run(&self) -> bool {
        let mut retry = self.retry.lock().unwrap();
        let due = self.due_before_run_locked(&retry);
        if due {
            retry.before_run_used = true;
        }
        due
    }

    /// Takes the next retry slot. `Err` when the server is connected, a retry
    /// is running or the bound is reached.
    pub(super) fn claim_retry(&self) -> Result<(), String> {
        let mut retry = self.retry.lock().unwrap();
        if self.is_connected() {
            return Err(format!("MCP server '{}' is connected", self.name()));
        }
        if retry.running {
            return Err(format!(
                "a retry of MCP server '{}' is already running",
                self.name()
            ));
        }
        if retry.attempts >= MAX_CONNECT_RETRIES {
            return Err(format!(
                "MCP server '{}' was already tried again {MAX_CONNECT_RETRIES} times; it \
                 stays down for this session",
                self.name()
            ));
        }
        retry.attempts += 1;
        retry.running = true;
        Ok(())
    }

    /// Connects again after a claimed slot ([`McpServer::claim_retry`]) and
    /// stores the result. On success the server joins with the same rules as
    /// at start: active set from the allowlist, on only when it was wanted.
    ///
    /// `approval` is the hub's restart approval. It is read only after the
    /// handshake and held while the client is stored, so a
    /// [`McpHub::set_restart_approval`] during the handshake either is seen
    /// here or finds the client already stored. Lock order: approval, then
    /// `retry`.
    fn reconnect(&self, approval: &Mutex<Option<ApproveFn>>) -> Result<bool, String> {
        let result = MCPClient::connect_spec(&self.spec);
        let approve = approval.lock().unwrap();
        let mut retry = self.retry.lock().unwrap();
        retry.running = false;
        let client = match result {
            Ok(client) => client,
            Err(e) => {
                let left = MAX_CONNECT_RETRIES.saturating_sub(retry.attempts);
                let e = if left == 0 {
                    format!("{e}; it stays down for this session")
                } else {
                    format!(
                        "{e} ({left} retr{} left)",
                        if left == 1 { "y" } else { "ies" }
                    )
                };
                retry.error = Some(e.clone());
                return Err(e);
            }
        };
        if let Some(approve) = approve.as_ref() {
            client.set_restart_approval(approve.clone());
        }
        let tool_names = tool_names_of(&client.tools);
        let (aktiv, _) = aktive_tools(&tool_names, &self.spec.tools);
        *self.active_tools.lock().unwrap() = aktiv;
        retry.error = None;
        // Only one retry runs at a time (`running`), so the cell is empty here.
        let _ = self.late.set(LateConnect { client, tool_names });
        let on = self.wanted.load(Ordering::Relaxed);
        self.set(on);
        Ok(on)
    }

    /// A retry's handshake panicked: frees the slot it claimed.
    pub(super) fn retry_crashed(&self) -> String {
        let e = "connect crashed (panic in the handshake)".to_string();
        let mut retry = self.retry.lock().unwrap_or_else(|p| p.into_inner());
        retry.running = false;
        retry.error = Some(e.clone());
        e
    }
}

/// The MCP servers of a session. Shared via `Arc` between the frontend (which
/// switches them) and the `task` tool (which reads the active servers when it
/// spawns a sub-agent). After `connect` a client never changes; the `enabled`
/// flags change, and a server that failed at start can connect later through
/// [`McpHub::retry`] or [`McpHub::retry_before_run`].
#[derive(Default)]
pub struct McpHub {
    pub servers: Vec<McpServer>,
    /// Finished warning lines about the configuration: user-wide servers that
    /// the project level replaced under the same name with a DIFFERENT command
    /// (see [`shadow_warnings`]), and configured headers that the HTTP
    /// transport sets itself. The hub only carries them; the frontend prints
    /// them, like every other message here.
    pub shadow_warnings: Vec<String>,
    /// Siehe [`McpHub::on_tool_result`].
    result_listener: Mutex<Option<ToolResultListener>>,
    /// Siehe [`McpHub::enable_dry_run`].
    dry_run: AtomicBool,
    /// Siehe [`McpHub::retain_tools`].
    tool_filter: Mutex<Option<ToolFilter>>,
    /// See [`McpHub::set_restart_approval`]; kept for servers that connect
    /// on a retry, and asked before [`McpHub::retry_before_run`].
    restart_approval: Mutex<Option<ApproveFn>>,
}

/// Entscheidet je Tool-Name, ob das Tool bleibt (siehe [`McpHub::retain_tools`]).
pub(super) type ToolFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Gets the name and the result of every successful MCP tool call.
pub type ToolResultListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The listener of one agent and its delegates, see
/// [`crate::CodingTools::on_mcp_tool_result`]. Shared, because the frontend
/// sets it after the first registries are built.
pub(crate) type AgentListener = Arc<Mutex<Option<ToolResultListener>>>;

/// Hängt `listener` an jedes Tool in `reg`, das in `vorher` noch nicht stand.
pub(super) fn listen_to_new_tools(
    reg: &mut ToolRegistry,
    vorher: &[String],
    listener: &ToolResultListener,
) {
    for name in reg.names().into_iter().filter(|n| !vorher.contains(n)) {
        let (listener, tool) = (listener.clone(), name.clone());
        reg.wrap(&name, move |inner| {
            Arc::new(move |args| {
                let result = inner(args);
                if let Ok(text) = &result {
                    listener(&tool, text);
                }
                result
            })
        });
    }
}

impl McpHub {
    /// Ein leerer Hub (kein MCP) — der Default für Aufrufer ohne MCP-Wunsch.
    pub fn empty() -> Self {
        McpHub::default()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Verbindet die deklarierten Server. `want_enabled(name)` legt den Startzustand
    /// fest. Mit `connect_all` werden auch (zunächst) deaktivierte Server schon
    /// verbunden — so sind sie später per Toggle **ohne Reconnect** zuschaltbar
    /// (interaktiv: REPL/TUI). Verbindungsfehler werden je Server gemerkt, nicht
    /// propagiert (ein kaputter Server legt nicht den ganzen Agenten lahm).
    pub fn connect(
        specs: Vec<McpServerSpec>,
        want_enabled: impl Fn(&str) -> bool,
        connect_all: bool,
    ) -> Self {
        // Die Handshakes laufen PARALLEL, einer je Thread: jeder wartet fast nur
        // auf einen fremden Prozess (`npx`/`uvx` im Kaltstart brauchen
        // Sekunden). Nacheinander summierten sich diese Wartezeiten zur
        // Startzeit des Agenten; so bestimmt sie der langsamste Server allein.
        #[cfg(feature = "mcp-http")]
        let shadow_warnings = session_header_warnings(&specs);
        #[cfg(not(feature = "mcp-http"))]
        let shadow_warnings = Vec::new();
        let wanted: Vec<bool> = specs.iter().map(|s| want_enabled(&s.name)).collect();
        let verbunden: Vec<Option<Result<MCPClient, String>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = specs
                .iter()
                .zip(&wanted)
                .map(|(spec, want)| {
                    (*want || connect_all).then(|| scope.spawn(|| MCPClient::connect_spec(spec)))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err("Verbindungsaufbau abgestürzt (Panik im Handshake)".to_string())
                        })
                    })
                })
                .collect()
        });
        let mut servers = Vec::new();
        for ((spec, want), ergebnis) in specs.into_iter().zip(wanted).zip(verbunden) {
            let (client, error) = match ergebnis {
                Some(Ok(c)) => (Some(c), None),
                Some(Err(e)) => (None, Some(e)),
                None => (None, None),
            };
            // Nicht verbundene Server können nicht aktiv sein.
            let enabled = want && client.is_some();
            // Nicht verbunden -> kein Angebot -> leere aktive Menge (siehe
            // `aktive_tools`-Doku). Verbunden -> Schnittmenge aus Angebot und
            // `spec.tools`-Allowlist (leere Allowlist = alle Tools aktiv).
            let angeboten = client
                .as_ref()
                .map(|c| tool_names_of(&c.tools))
                .unwrap_or_default();
            let (aktiv, _unbekannt) = aktive_tools(&angeboten, &spec.tools);
            servers.push(McpServer {
                spec,
                client,
                enabled: AtomicBool::new(enabled),
                error,
                active_tools: Mutex::new(aktiv),
                tool_names: angeboten,
                wanted: AtomicBool::new(want),
                late: OnceLock::new(),
                retry: Mutex::new(RetryState::default()),
            });
        }
        McpHub {
            servers,
            shadow_warnings,
            ..McpHub::default()
        }
    }

    /// Komfort fürs Frontend: lädt die MCP-Config aus ZWEI Ebenen und merged sie
    /// (siehe [`merge_specs`]) — benutzerweit ([`user_mcp_config`],
    /// `<config_dir>/.mcp.json`) und projekt-/explizit (`config_path`, sonst
    /// Auto-Discovery im `workspace`/CWD via [`discover_mcp_config`]). Bei
    /// Namenskollision gewinnt die Projekt-/explizite Ebene. Die benutzerweite
    /// Ebene ist immer dabei, auch wenn `config_path` explizit gesetzt ist — nur
    /// `--no-mcp` im Frontend schaltet MCP komplett ab (indem `from_config` dann
    /// gar nicht erst gerufen wird). Zeigen beide Ebenen auf dieselbe Datei (z. B.
    /// `AGENTKIT_HOME` == CWD), wird sie nur einmal geladen. Bestimmt danach den
    /// Startzustand (Allowlist `enable` ODER alle nicht-`disabled`) und verbindet.
    /// Fehlen beide Ebenen, ist das Ergebnis ein leerer Hub (kein Fehler); ein
    /// Parse-/IO-Fehler in einer der beiden Configs wird als `Err` gemeldet.
    /// Logging macht der Aufrufer.
    pub fn from_config(
        workspace: &str,
        config_path: Option<&str>,
        enable: &[String],
        connect_all: bool,
    ) -> Result<McpHub, String> {
        let project_path = match config_path {
            Some(p) => Some(p.to_string()),
            None => discover_mcp_config(workspace),
        };
        // Die benutzerweite Ebene ist per Definition IMMER dabei (auch wenn
        // config_path explizit gesetzt ist) — nur `--no-mcp` im Frontend schaltet
        // MCP komplett ab, indem `from_config` dann gar nicht erst gerufen wird.
        let mut user_path = user_mcp_config();
        // Dedupe über den Pfad: zeigen beide Ebenen auf dieselbe Datei (z. B.
        // AGENTKIT_HOME == CWD), wird sie nur einmal geladen.
        if let (Some(u), Some(p)) = (&user_path, &project_path) {
            if same_file(u, p) {
                user_path = None;
            }
        }

        // Eine fehlende Ebene ist kein Fehler, ein Parse-/IO-Fehler der vorhandenen
        // schon (`?`) — deshalb `transpose`: Option<Result<…>> -> Result<Option<…>>.
        let load = |p: &Option<String>| -> Result<Vec<McpServerSpec>, String> {
            Ok(p.as_deref()
                .map(load_mcp_config)
                .transpose()?
                .unwrap_or_default())
        };
        let (user_specs, project_specs) = (load(&user_path)?, load(&project_path)?);
        Ok(McpHub::connect_levels(
            user_specs,
            project_specs,
            enable,
            connect_all,
        ))
    }

    /// Merges the loaded levels and connects them, see [`McpHub::from_config`].
    pub(super) fn connect_levels(
        user_specs: Vec<McpServerSpec>,
        project_specs: Vec<McpServerSpec>,
        enable: &[String],
        connect_all: bool,
    ) -> McpHub {
        let mut warnings = shadow_warnings(&user_specs, &project_specs);
        let specs = merge_specs(user_specs, project_specs);
        if specs.is_empty() {
            return McpHub::empty();
        }
        let enable_set: Vec<String> = if enable.is_empty() {
            specs
                .iter()
                .filter(|s| !s.disabled)
                .map(|s| s.name.clone())
                .collect()
        } else {
            enable.to_vec()
        };
        let mut hub = McpHub::connect(
            specs,
            move |name| enable_set.iter().any(|n| n == name),
            connect_all,
        );
        // A replaced server identity comes first: it matters most.
        warnings.append(&mut hub.shadow_warnings);
        hub.shadow_warnings = warnings;
        hub
    }

    /// Registers enabled server tools as `mcp__<server>__<tool>` and one
    /// shared [`RESOURCE_TOOL`] if any enabled server offers resources.
    pub fn register_enabled(&self, reg: &mut ToolRegistry) {
        self.register_enabled_for_run(reg, None);
    }

    /// Register the enabled tools with the handle of the agent that will run
    /// them. Its active cancellation flag interrupts the wait for a reply, on
    /// stdio and over HTTP.
    /// The hub filter also applies to newly built delegate registries.
    /// [`RESOURCE_TOOL`] is independent of each server's `tools` allowlist.
    pub fn register_enabled_for_run(&self, reg: &mut ToolRegistry, run: Option<&RunHandle>) {
        let vorher = reg.names();
        let filter = self.tool_filter.lock().unwrap().clone();
        let approve = reg.mcp_restart_approval.clone();
        let allow_resources =
            !reg.has(RESOURCE_TOOL) && filter.as_ref().map_or(true, |keep| keep(RESOURCE_TOOL));
        let mut with_resources = Vec::new();
        for s in &self.servers {
            if s.is_enabled() {
                if let Some(c) = s.connection() {
                    // A host-supplied filter may itself query the active tools.
                    let active = s.active_tools.lock().unwrap().clone();
                    c.register_for_run(
                        reg,
                        &mcp_prefix(&s.spec.name),
                        &active,
                        filter.as_ref(),
                        run,
                        approve.as_ref(),
                    );
                    if allow_resources && c.offers_resources() {
                        with_resources.push((s.spec.name.clone(), c.link.clone()));
                    }
                }
            }
        }
        resource::register(reg, with_resources, run);
        let own = reg.mcp_result_listener.lock().unwrap().clone();
        let listener = own.or_else(|| self.result_listener.lock().unwrap().clone());
        if let Some(listener) = listener {
            listen_to_new_tools(reg, &vorher, &listener);
        }
        // Around the listener: a call that a pre-hook blocks has no result
        // to report, and the listener sees what the server answered.
        if let Some(hooks) = reg.workspace_hooks.clone() {
            hooks.wrap_new(reg, &vorher, &run.cloned().unwrap_or_default());
        }
    }

    /// Also reports every successful MCP tool result to `listener`.
    ///
    /// MCP tools join a registry AFTER the frontend's tools (see
    /// [`McpHub::apply`]) and again on every toggle, so a frontend cannot wrap
    /// them in the registry itself. Affects registries the hub fills AFTER
    /// this call. The latest call wins for the whole hub, and only for
    /// registries without a listener of their own: a frontend whose agents
    /// share a hub uses [`crate::CodingTools::on_mcp_tool_result`].
    pub fn on_tool_result(&self, listener: ToolResultListener) {
        *self.result_listener.lock().unwrap() = Some(listener);
    }

    /// Klinkt die aktiven MCP-Tools in einen frisch gebauten Agenten ein und gibt seine
    /// MCP-freie **Basis-Registry** zurück (Snapshot VOR dem Einklinken). Frontends heben
    /// die Basis auf und verdrahten damit beim Live-Umschalten neu (siehe [`rewire`]).
    pub fn apply(&self, agent: &mut Agent) -> ToolRegistry {
        let base = agent.tools.clone();
        let run = agent.run_handle();
        self.register_enabled_for_run(&mut agent.tools, Some(&run));
        base
    }

    /// Verdrahtet `agent.tools` aus seiner MCP-freien `base` neu mit den GERADE aktiven
    /// Server-Tools — die kanonische Toggle-Operation für REPL/TUI.
    pub fn rewire(&self, agent: &mut Agent, base: &ToolRegistry) {
        let mut reg = base.clone();
        if let Some(keep) = self.tool_filter.lock().unwrap().clone() {
            reg.retain(|n| keep(n));
        }
        self.register_enabled_for_run(&mut reg, Some(&agent.run_handle()));
        // Die Basis ist schon gesperrt, die eben eingeklinkten MCP-Tools nicht.
        // Erneutes Sperren ändert an bereits gesperrten Tools nichts.
        if self.dry_run.load(Ordering::Relaxed) {
            reg = reg.dry_run_blocking(crate::is_likely_destructive);
        }
        agent.tools = reg;
    }

    /// Sets the restart approval of every connected server (see
    /// [`MCPClient::set_restart_approval`]) and of [`McpHub::retry_before_run`];
    /// the latest call wins. It decides for calls that bring no approval of
    /// their own. [`crate::build_coding_agent`] passes its `run_shell`
    /// approval, and also binds it to its agent and the agent's delegates, so
    /// agents sharing one hub each decide about the restarts their own calls
    /// need.
    pub fn set_restart_approval(&self, approve: ApproveFn) {
        // Held while the clients get it, see `McpServer::reconnect`.
        let mut current = self.restart_approval.lock().unwrap();
        for client in self.servers.iter().filter_map(McpServer::connection) {
            client.set_restart_approval(approve.clone());
        }
        *current = Some(approve);
    }

    /// Tries again to connect the server `name`, or with `None` every server
    /// that failed at start and is not connected, in parallel like
    /// [`McpHub::connect`]. A server the start did not try (not wanted and
    /// `connect_all` off) is not a retry and is left alone. For the
    /// explicit `/mcp retry` of REPL and TUI: the user's command is the
    /// approval, as the start of agentkit is for the first connect. At most
    /// [`MAX_CONNECT_RETRIES`] attempts per server and session; a running
    /// call is never replayed, there is none. The frontend rewires its agent
    /// afterwards ([`McpHub::rewire`]) between turns, so a run never sees its
    /// tool list change.
    pub fn retry(&self, name: Option<&str>) -> Result<Vec<McpRetry>, String> {
        let servers: Vec<&McpServer> = match name {
            Some(name) => {
                let s = self
                    .find(name)
                    .ok_or_else(|| format!("unknown MCP server '{name}'"))?;
                if s.is_connected() {
                    return Err(format!("MCP server '{name}' is already connected"));
                }
                if s.error.is_none() {
                    return Err(format!(
                        "MCP server '{name}' was not started in this session; nothing to retry"
                    ));
                }
                vec![s]
            }
            None => self
                .servers
                .iter()
                .filter(|s| s.error.is_some() && !s.is_connected())
                .collect(),
        };
        Ok(self.reconnect_all(&servers, false))
    }

    /// Whether [`McpHub::retry_before_run`] has a server to try. Cheap; lets
    /// a frontend skip starting a thread for nothing.
    pub fn retry_before_run_due(&self) -> bool {
        self.restart_approval.lock().unwrap().is_some()
            && self.servers.iter().any(McpServer::due_before_run)
    }

    /// The automatic retry at the start of a run, before the agent's tool
    /// list is built for it: once per session for each server that failed at
    /// start and that the start configuration wanted on. Starting a server's
    /// command again needs the restart approval ([`McpHub::set_restart_approval`],
    /// asked with the command line); without one nothing is tried. A URL
    /// server starts no local code and is not asked for. The frontend rewires
    /// its agent when a result is connected.
    pub fn retry_before_run(&self) -> Vec<McpRetry> {
        let Some(approve) = self.restart_approval.lock().unwrap().clone() else {
            return Vec::new();
        };
        let mut approved = Vec::new();
        let mut results = Vec::new();
        for s in self.servers.iter().filter(|s| s.take_before_run()) {
            let line = s
                .spec
                .url()
                .is_none()
                .then(|| Launch::of(&s.spec).command_line());
            match line {
                Some(line) if !ask_to_start(&approve, &line) => results.push(McpRetry {
                    server: s.name().to_string(),
                    outcome: Err(format!("retry not approved: {line}")),
                    before_run: true,
                    tools: 0,
                }),
                _ => approved.push(s),
            }
        }
        results.extend(self.reconnect_all(&approved, true));
        results
    }

    /// Runs one retry per server in parallel, results in server order.
    fn reconnect_all(&self, servers: &[&McpServer], before_run: bool) -> Vec<McpRetry> {
        let approval = &self.restart_approval;
        let results: Vec<(&McpServer, Result<bool, String>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = servers
                .iter()
                // Claimed here, so only a claimed slot can reach the panic
                // path below.
                .map(|s| {
                    s.claim_retry()
                        .map(|()| scope.spawn(move || s.reconnect(approval)))
                })
                .collect();
            servers
                .iter()
                .zip(handles)
                .map(|(s, handle)| {
                    let outcome =
                        handle.and_then(|h| h.join().unwrap_or_else(|_| Err(s.retry_crashed())));
                    (*s, outcome)
                })
                .collect()
        });
        let filter = self.tool_filter.lock().unwrap().clone();
        results
            .into_iter()
            .map(|(s, outcome)| McpRetry {
                server: s.name().to_string(),
                tools: match outcome {
                    Ok(true) => s.available_tool_count(filter.as_ref()),
                    _ => 0,
                },
                outcome,
                before_run,
            })
            .collect()
    }

    /// Lässt jedes künftige [`rewire`] die zerstörerischen Tools sperren wie
    /// `--dry-run` beim Start ([`crate::build_coding_agent`] ruft das). Hier
    /// statt in REPL und TUI, damit kein Frontend beim Umschalten daran denken
    /// muss. Einmal an, bleibt an: teilen sich Agenten mit und ohne Dry-Run
    /// einen Hub, soll im Zweifel gesperrt werden, nicht ausgeführt.
    pub fn enable_dry_run(&self) {
        self.dry_run.store(true, Ordering::Relaxed);
    }

    /// Apply the frontend's `--tools` selection to future MCP registrations,
    /// including delegated agents. [`Self::rewire`] also filters the base registry.
    pub fn retain_tools(&self, keep: impl Fn(&str) -> bool + Send + Sync + 'static) {
        *self.tool_filter.lock().unwrap() = Some(Arc::new(keep));
    }

    pub fn find(&self, name: &str) -> Option<&McpServer> {
        self.servers.iter().find(|s| s.spec.name == name)
    }

    /// Schaltet einen Server um. Fehler, wenn unbekannt oder (beim Einschalten) nicht
    /// verbunden. Wirkt sofort auf neu gespawnte Sub-Agenten; den Haupt-Agenten muss
    /// das Frontend danach neu verdrahten (`register_enabled` auf die Basis-Registry).
    pub fn set_enabled(&self, name: &str, on: bool) -> Result<bool, String> {
        let s = self
            .find(name)
            .ok_or_else(|| format!("unbekannter MCP-Server '{name}'"))?;
        if on && !s.is_connected() {
            let why = s.last_error().map(|e| format!(": {e}")).unwrap_or_default();
            return Err(format!("'{name}' ist nicht verbunden{why}"));
        }
        s.set(on);
        // The user's choice now decides whether a retry switches it on.
        s.wanted.store(on, Ordering::Relaxed);
        Ok(on)
    }

    /// Schaltet EIN Tool eines Servers um (der Tool-Filter, analog [`set_enabled`]
    /// auf Server-Ebene). Wirkt sofort auf neu gespawnte Sub-Agenten; den
    /// Haupt-Agenten muss das Frontend danach neu verdrahten (`register_enabled`
    /// auf die Basis-Registry, siehe [`rewire`]).
    ///
    /// Fehler (deutsch), wenn der Server unbekannt ist, nicht verbunden ist, oder
    /// das Tool gar nicht angeboten wird — ein Tippfehler in `tool` soll nicht
    /// stillschweigend ins Leere laufen.
    pub fn set_tool_enabled(&self, server: &str, tool: &str, on: bool) -> Result<(), String> {
        let s = self
            .find(server)
            .ok_or_else(|| format!("unbekannter MCP-Server '{server}'"))?;
        if !s.is_connected() {
            return Err(format!("'{server}' ist nicht verbunden"));
        }
        if !s.tool_names().iter().any(|n| n == tool) {
            return Err(format!("Server '{server}' bietet kein Tool '{tool}' an"));
        }
        let mut aktiv = s.active_tools.lock().unwrap();
        if on {
            aktiv.insert(tool.to_string());
        } else {
            aktiv.remove(tool);
        }
        Ok(())
    }
}
