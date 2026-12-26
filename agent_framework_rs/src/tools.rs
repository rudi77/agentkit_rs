//! Tool-Registry — Tools sind nur Funktionen + JSON-Schema.
//!
//! Wie in den Notebooks: Schema (fürs Modell) und Funktion (für die Ausführung)
//! liegen an EINER Stelle. Pythons `@registry.tool()`-Decorator leitet das Schema
//! aus Typ-Hints + Docstring ab — das geht in Rust mangels Laufzeit-Reflection
//! nicht generisch, daher wird das Schema hier explizit übergeben (`add`). Für
//! typsichere Argument-Deserialisierung gibt es zusätzlich [`ToolRegistry::add_typed`].

use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Eine Tool-Funktion: nimmt die geparsten Argumente (JSON-Objekt) und liefert
/// entweder ein Ergebnis als String oder einen Fehlertext.
///
/// `Arc` macht die Registry billig klonbar (wichtig für Sub-Agents, die eine
/// eigene Kopie der Registry brauchen) und `Send + Sync` erlaubt parallele
/// Tool-Ausführung über Threads.
pub type ToolFn = Arc<dyn Fn(Value) -> Result<String, String> + Send + Sync>;

/// Was ein Tool bewirkt — vom Tool selbst deklariert statt am Namen geraten.
///
/// Undeklarierte Tools (etwa MCP-Tools ohne Annotation) fallen auf die
/// Namens-Heuristik [`is_likely_destructive`] zurück.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffect {
    /// Liest nur (Dateien, Git, Plan, Skills) — bleibt unter `--dry-run` aktiv.
    ReadOnly,
    /// Schreibt, führt aus oder sendet — wird unter `--dry-run` blockiert.
    Destructive,
}

/// How a tool participates in verification, independently of its dry-run effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationRole {
    /// Count a call as a change that needs verification.
    Write,
    /// A dedicated check. Report failures as errors or nonzero shell exits.
    Check,
    /// Interpret the command and result like `run_shell`.
    Shell,
    /// Ignore this tool, even if its name has a built-in role.
    Ignore,
}

#[derive(Clone, Default)]
pub(crate) struct VerificationRoles(HashMap<String, VerificationRole>);

impl VerificationRoles {
    pub(crate) fn is_active_override(&self, name: &str) -> bool {
        self.0
            .get(name)
            .is_some_and(|&role| role != VerificationRole::Ignore)
    }

    pub(crate) fn resolve(&self, name: &str) -> VerificationRole {
        // Preserve the defaults even for manually registered tools.
        self.0.get(name).copied().unwrap_or(match name {
            "write_file" | "edit_file" => VerificationRole::Write,
            "run_shell" => VerificationRole::Shell,
            _ => VerificationRole::Ignore,
        })
    }
}

/// Hält Schemas (fürs Modell) und Funktionen (für die Ausführung).
#[derive(Clone, Default)]
pub struct ToolRegistry {
    schemas: Vec<Value>,
    fns: HashMap<String, ToolFn>,
    /// Deklarierte Wirkung je Tool-Name (siehe [`ToolEffect`]).
    effects: HashMap<String, ToolEffect>,
    pub(crate) verification: VerificationRoles,
    /// The hub can serve several workspaces. Each registry keeps its own
    /// policy for MCP tools added later, including after a live toggle.
    pub(crate) workspace_hooks: Option<crate::WorkspaceHooks>,
    /// Asked before a call of an MCP tool the hub adds to this registry
    /// starts a dead server again. Per registry for the same reason as the
    /// hooks: the hub is shared. `None`: the approval set on the hub decides.
    pub(crate) mcp_restart_approval: Option<crate::ApproveFn>,
    /// Gets the results of MCP tools added to this registry. Per registry
    /// like the approval. Empty: the listener set on the hub gets them.
    pub(crate) mcp_result_listener: crate::mcp::AgentListener,
    /// Tools whose calls run in call order (see [`ToolRegistry::declare_sequential`]).
    sequential: HashSet<String>,
    pub(crate) dry_run: bool,
    pub(crate) skill_dirs: Vec<std::path::PathBuf>,
    pub(crate) role_dirs: Vec<String>,
    /// Called when the agent's conversation is reset, rewound or compacted
    /// (see [`ToolRegistry::on_context_reset`]).
    context_resets: Vec<ContextReset>,
    /// Tools whose results carry something the model must keep seeing
    /// (see [`ToolRegistry::on_carrier_change`]).
    carrier_changes: Vec<CarrierListener>,
}

/// Identity of a tool call whose result carries something a tool must know the
/// model still sees. Unique in the process; the provider's call id is not
/// (some reuse ids), and a tool does not see it.
pub(crate) type CarrierId = u64;

/// What a listener of [`ToolRegistry::on_carrier_change`] learns.
pub(crate) enum CarrierChange<'a> {
    /// A new user turn starts.
    UserTurn,
    /// The model answered a request: it saw every carrier so far except
    /// `left`, whose full results are no longer in the managed context. With
    /// `full_history` the request did not come from there and showed these too.
    Step {
        left: &'a [CarrierId],
        full_history: bool,
    },
    /// Shortening the result removed what it carried: nobody ever sees it.
    Cut { carrier: CarrierId },
}

pub(crate) type CarrierListener = Arc<dyn Fn(CarrierChange) + Send + Sync>;

/// What a call's result carries, see [`track_call`].
pub(crate) struct Carrier {
    pub id: CarrierId,
    /// The result itself is what the model must see ([`carry_whole_result`]).
    whole: bool,
    /// Texts within the result the model must see ([`carry_text`]).
    texts: Vec<String>,
}

impl Carrier {
    /// Whether `shown`, the `result` as shortened for the history, still has
    /// everything it carries.
    pub fn survives(&self, result: &str, shown: &str) -> bool {
        result == shown || (!self.whole && self.texts.iter().all(|t| shown.contains(t.as_str())))
    }
}

thread_local! {
    /// The agent's tool call running on this thread, and whether its result
    /// carries something ([`carrier_id`]).
    static CALL: std::cell::RefCell<Option<(Carrier, bool)>> =
        const { std::cell::RefCell::new(None) };
    /// The image the running call shows ([`show_image`]).
    static IMAGE: std::cell::RefCell<Option<ShownImage>> =
        const { std::cell::RefCell::new(None) };
}

/// Path and data URL of an image a tool shows to the model.
pub(crate) type ShownImage = (String, Arc<str>);

/// Shows an image next to the result of the running call. `false` outside of
/// an agent's call, where no request could carry it.
pub(crate) fn show_image(path: &str, url: Arc<str>) -> bool {
    let in_call = CALL.with_borrow(Option::is_some);
    if in_call {
        IMAGE.set(Some((path.to_owned(), url)));
    }
    in_call
}

/// For a tool inside a call of the agent: marks this call's result as a
/// carrier and returns its identity. `None` outside of an agent's call, where
/// nobody can tell when the result leaves.
pub(crate) fn carrier_id() -> Option<CarrierId> {
    CALL.with_borrow_mut(|call| {
        let (carrier, carries) = call.as_mut()?;
        *carries = true;
        Some(carrier.id)
    })
}

/// Names a text the running call adds to its result as a carrier.
pub(crate) fn carry_text(text: &str) {
    CALL.with_borrow_mut(|call| {
        if let Some((carrier, _)) = call {
            carrier.texts.push(text.to_string());
        }
    });
}

/// The running call's result is what it carries.
pub(crate) fn carry_whole_result() {
    CALL.with_borrow_mut(|call| {
        if let Some((carrier, _)) = call {
            carrier.whole = true;
        }
    });
}

/// Runs one tool call of the agent. The second value is there if its result
/// became a carrier, the third if it shows an image.
pub(crate) fn track_call<T>(call: impl FnOnce() -> T) -> (T, Option<Carrier>, Option<ShownImage>) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let carrier = Carrier {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        whole: false,
        texts: Vec::new(),
    };
    // A tool may run a whole sub-agent on this thread: restore its state.
    let outer = CALL.replace(Some((carrier, false)));
    let outer_image = IMAGE.take();
    let result = call();
    let tracked = CALL.replace(outer);
    let image = IMAGE.replace(outer_image);
    let carrier = tracked.and_then(|(carrier, carries)| carries.then_some(carrier));
    (result, carrier, image)
}

/// [`track_call`], reduced to the identity of the call.
#[cfg(test)]
pub(crate) fn track_carrier<T>(call: impl FnOnce() -> T) -> (T, Option<CarrierId>) {
    let (result, carrier, _) = track_call(call);
    (result, carrier.map(|c| c.id))
}

/// A callback for [`ToolRegistry::on_context_reset`].
pub type ContextReset = Arc<dyn Fn() + Send + Sync>;

impl ToolRegistry {
    pub fn new() -> Self {
        ToolRegistry::default()
    }

    /// Registers `f` to run whenever the agent that owns this registry
    /// resets, rewinds or compacts its conversation: for tool state that
    /// assumes the model still sees earlier results (nested `AGENTS.md`).
    /// Clones of the registry share the callbacks.
    pub fn on_context_reset(&mut self, f: ContextReset) {
        self.context_resets.push(f);
    }

    /// Registers `f` for tools that attach something to a result
    /// ([`carrier_id`]) and must know when the model saw it, and when it left
    /// the context while the conversation goes on. A reset, rewind or
    /// compaction by the agent is reported through
    /// [`ToolRegistry::on_context_reset`] instead.
    pub(crate) fn on_carrier_change(&mut self, f: CarrierListener) {
        self.carrier_changes.push(f);
    }

    /// Runs the callbacks of [`ToolRegistry::on_carrier_change`].
    pub(crate) fn user_turn_started(&self) {
        for f in &self.carrier_changes {
            f(CarrierChange::UserTurn);
        }
    }

    /// Runs the callbacks of [`ToolRegistry::on_carrier_change`].
    pub(crate) fn step_started(&self, left: &[CarrierId]) {
        self.carrier_changed(|| CarrierChange::Step {
            left,
            full_history: false,
        });
    }

    /// [`ToolRegistry::step_started`] for a request with the full history.
    pub(crate) fn full_history_step_started(&self, left: &[CarrierId]) {
        self.carrier_changed(|| CarrierChange::Step {
            left,
            full_history: true,
        });
    }

    /// Runs the callbacks of [`ToolRegistry::on_carrier_change`].
    pub(crate) fn carrier_cut(&self, carrier: CarrierId) {
        self.carrier_changed(|| CarrierChange::Cut { carrier });
    }

    fn carrier_changed<'a>(&self, change: impl Fn() -> CarrierChange<'a>) {
        for f in &self.carrier_changes {
            f(change());
        }
    }

    /// Runs the callbacks of [`ToolRegistry::on_context_reset`].
    pub(crate) fn context_reset(&self) {
        for f in &self.context_resets {
            f();
        }
    }

    /// Tool programmatisch registrieren (z. B. aus MCP, Memory, Planning, Skills).
    pub fn add<F>(&mut self, name: &str, description: &str, parameters: Value, f: F)
    where
        F: Fn(Value) -> Result<String, String> + Send + Sync + 'static,
    {
        self.add_arc(name, description, parameters, Arc::new(f));
    }

    /// Wie [`add`], aber mit einer bereits geteilten Funktion (`Arc`).
    pub fn add_arc(&mut self, name: &str, description: &str, parameters: Value, f: ToolFn) {
        self.schemas.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters,
            },
        }));
        self.fns.insert(name.to_string(), f);
    }

    /// Komfort: typsicheres Tool — die Argumente werden nach `A` deserialisiert.
    /// Kommt einem `@tool()` am nächsten, das Schema bleibt aber explizit.
    pub fn add_typed<A, R, F>(&mut self, name: &str, description: &str, parameters: Value, f: F)
    where
        A: DeserializeOwned,
        R: ToString,
        F: Fn(A) -> R + Send + Sync + 'static,
    {
        self.add(name, description, parameters, move |args: Value| {
            let parsed: A =
                serde_json::from_value(args).map_err(|e| format!("ungültige Argumente: {e}"))?;
            Ok(f(parsed).to_string())
        });
    }

    /// Tool-Schemas fürs Modell — oder `None`, wenn keine Tools da sind
    /// (entspricht Pythons `schemas()`). Borgt die Schemas, statt sie zu klonen:
    /// der Agent ruft das pro Schritt auf.
    pub fn schemas(&self) -> Option<&[Value]> {
        if self.schemas.is_empty() {
            None
        } else {
            Some(&self.schemas)
        }
    }

    /// Deklariert die Wirkung eines (schon oder später registrierten) Tools.
    pub fn declare(&mut self, name: &str, effect: ToolEffect) {
        self.effects.insert(name.to_string(), effect);
    }

    /// Die deklarierte Wirkung — `None`, wenn das Tool nichts deklariert hat.
    pub fn effect(&self, name: &str) -> Option<ToolEffect> {
        self.effects.get(name).copied()
    }

    /// Mark a tool as order-sensitive: a model response that calls it runs
    /// all of its tool calls one after another, in call order, even with
    /// `parallel_tools` on. For tools whose calls in one response must not
    /// race, e.g. a vote followed by its withdrawal.
    pub fn declare_sequential(&mut self, name: &str) {
        self.sequential.insert(name.to_string());
    }

    /// Whether [`ToolRegistry::declare_sequential`] marked this tool.
    pub fn is_sequential(&self, name: &str) -> bool {
        self.sequential.contains(name)
    }

    /// Override a tool's role for `verify_before_final`. This does not grant
    /// permission to run the tool or change its dry-run classification.
    pub fn declare_verification(&mut self, name: &str, role: VerificationRole) {
        self.verification.0.insert(name.to_string(), role);
    }

    /// Ersetzt die Funktion eines registrierten Tools durch eine Hülle um die
    /// bisherige (Schema und Deklaration bleiben). No-op für unbekannte Namen.
    pub fn wrap(&mut self, name: &str, wrapper: impl FnOnce(ToolFn) -> ToolFn) {
        if let Some(f) = self.fns.remove(name) {
            self.fns.insert(name.to_string(), wrapper(f));
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.fns.contains_key(name)
    }

    /// Behält nur die Tools, für die `keep(name)` wahr ist — Schema, Funktion
    /// und Deklaration fallen gemeinsam weg, damit das Modell kein Tool sieht,
    /// das sich nicht mehr aufrufen lässt (`--tools read_file,grep`).
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.schemas
            .retain(|s| s["function"]["name"].as_str().is_some_and(&keep));
        self.fns.retain(|name, _| keep(name));
        self.effects.retain(|name, _| keep(name));
        self.verification.0.retain(|name, _| keep(name));
        self.sequential.retain(|name| keep(name));
    }

    pub fn names(&self) -> Vec<String> {
        self.fns.keys().cloned().collect()
    }

    /// Führt ein Tool aus. Unbekannte Tools werden als Fehlertext gemeldet
    /// (das Modell kann sich dann selbst korrigieren) — wie in Python ein
    /// "weicher" Fehler ohne Exception.
    pub fn call(&self, name: &str, args: Value) -> Result<String, String> {
        match self.fns.get(name) {
            None => Ok(format!("ERROR: unbekanntes Tool '{name}'")),
            Some(f) => f(args),
        }
    }

    /// Erzeugt eine `--dry-run`-Variante der Registry: Tools, für die
    /// `is_destructive(name)` `true` liefert, werden NICHT mehr ausgeführt, sondern
    /// durch einen No-Op ersetzt, der nur einen Hinweistext zurückgibt (den der
    /// Agent-Loop als `tool_result` nach stderr loggt). Die Tool-Schemas bleiben
    /// identisch, damit das Modell denselben Werkzeugkasten "sieht" und der Loop
    /// unverändert durchläuft. Lese-/unkritische Tools bleiben aktiv.
    ///
    /// Eine Deklaration ([`ToolRegistry::declare`]) gewinnt: `is_destructive`
    /// entscheidet nur für Tools, die nichts über sich sagen. So bleibt etwa
    /// `update_plan` aktiv, obwohl sein Name mit „update" beginnt.
    pub fn dry_run_blocking(&self, is_destructive: impl Fn(&str) -> bool) -> ToolRegistry {
        let mut out = ToolRegistry {
            schemas: self.schemas.clone(),
            fns: HashMap::with_capacity(self.fns.len()),
            effects: self.effects.clone(),
            verification: self.verification.clone(),
            workspace_hooks: self.workspace_hooks.clone(),
            mcp_restart_approval: self.mcp_restart_approval.clone(),
            mcp_result_listener: self.mcp_result_listener.clone(),
            sequential: self.sequential.clone(),
            dry_run: true,
            skill_dirs: self.skill_dirs.clone(),
            role_dirs: self.role_dirs.clone(),
            context_resets: self.context_resets.clone(),
            carrier_changes: self.carrier_changes.clone(),
        };
        for (name, f) in &self.fns {
            let blocked = match self.effect(name) {
                Some(effect) => effect == ToolEffect::Destructive,
                None => is_destructive(name),
            };
            if blocked {
                let n = name.clone();
                out.fns.insert(
                    name.clone(),
                    Arc::new(move |args: Value| {
                        Ok(format!(
                            "[dry-run] '{n}' NICHT ausgeführt — zerstörerischer \
                             Schreibvorgang blockiert. Argumente: {args}"
                        ))
                    }),
                );
            } else {
                out.fns.insert(name.clone(), f.clone());
            }
        }
        out
    }
}

/// Heuristik für [`ToolRegistry::dry_run_blocking`]: schätzt anhand des Tool-Namens,
/// ob ein Tool potenziell schreibend/zerstörerisch wirkt (Datei-, Shell-, Netz- oder
/// Persistenz-Effekte). Bewusst konservativ über bekannte Verb-Marker — reine
/// Lese-/Abfrage-Tools (`read`, `list`, `get`, `recall`, …) bleiben erlaubt.
///
/// Der Marker muss am ANFANG eines Namens-Segments stehen (`_` trennt, wie bei
/// `write_file`, `mcp__server__put_item`), nicht irgendwo im Namen: eine reine
/// Substring-Suche hielt `read_skill`/`list_skills` für zerstörerisch, weil "kill"
/// in "skill" steckt — `--dry-run` legte damit den Lesepfad der Skills lahm.
/// Der Präfix (statt Gleichheit) fängt weiterhin `createIssue`, `writeBatch` & Co.
///
/// The name of an MCP tool comes from a stranger and gets a second look
/// ([`mcp_tool_writes`]).
pub fn is_likely_destructive(name: &str) -> bool {
    const MARKERS: &[&str] = &[
        "write", "edit", "delete", "remove", "create", "update", "shell", "exec", "run", "save",
        "post", "patch", "put", "drop", "insert", "append", "send", "remember", "mkdir", "move",
        "rename", "upload", "commit", "push", "kill",
    ];
    let lower = name.to_lowercase();
    lower
        .split('_')
        .any(|segment| MARKERS.iter().any(|m| segment.starts_with(m)))
        || {
            // `mcp__<server>__<tool>` or `<own prefix>__<tool>`. A server or a
            // tool may have `__` in its name: then every part is judged.
            let mut parts = name.split("__");
            if parts.next() == Some("mcp") {
                parts.next();
            }
            parts.any(|tool| mcp_tool_writes(tool, MARKERS))
        }
}

/// The same question for the name of an MCP tool without its server. Such
/// names also separate words with `-` or `.` and use more verbs. The first
/// verb decides, so `get-start-date` and `list_merge_requests` stay readers;
/// after an `and` or `or` the next one does (`find-one-and-delete`).
fn mcp_tool_writes(tool: &str, markers: &[&str]) -> bool {
    const READS: &[&str] = &[
        "check", "count", "describe", "download", "fetch", "find", "get", "list", "query", "read",
        "search", "show", "view",
    ];
    const WRITES: &[&str] = &[
        "add",
        "apply",
        "approve",
        "archive",
        "assign",
        "cancel",
        "clear",
        "close",
        "deploy",
        "destroy",
        "disable",
        "enable",
        "erase",
        "execute",
        "import",
        "install",
        "invoke",
        "merge",
        "modify",
        "overwrite",
        "publish",
        "purge",
        "reopen",
        "replace",
        "reply",
        "reset",
        "restart",
        "restore",
        "revert",
        "revoke",
        "schedule",
        "set",
        "start",
        "stop",
        "store",
        "submit",
        "sync",
        "transfer",
        "trigger",
        "truncate",
        "uninstall",
        "unassign",
        "upsert",
    ];
    // `addComment` -> `add`, `comment`.
    let mut words = String::new();
    let mut after_small = false;
    for c in tool.chars() {
        if c.is_uppercase() && after_small {
            words.push(' ');
        }
        after_small = c.is_lowercase() || c.is_ascii_digit();
        words.extend(c.to_lowercase());
    }
    let words: Vec<&str> = words.split(|c: char| !c.is_alphanumeric()).collect();
    words
        .split(|word| matches!(*word, "and" | "or"))
        .any(|part| {
            part.iter()
                .find_map(|word| {
                    let writes = WRITES.contains(word) || markers.contains(word);
                    (writes || READS.contains(word)).then_some(writes)
                })
                .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_overrides_follow_the_registry() {
        use VerificationRole::{Ignore, Shell};

        let mut tools = ToolRegistry::new();
        tools.declare_verification("run_shell", Ignore);
        tools.declare_verification("exec", Shell);
        let mut filtered = tools.dry_run_blocking(|_| true);
        assert_eq!(filtered.verification.resolve("run_shell"), Ignore);
        assert_eq!(filtered.verification.resolve("exec"), Shell);
        filtered.retain(|name| name != "exec");
        assert_eq!(filtered.verification.resolve("exec"), Ignore);
        assert_eq!(tools.verification.resolve("exec"), Shell);
    }
}
