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
    /// Tools whose calls run in call order (see [`ToolRegistry::declare_sequential`]).
    sequential: HashSet<String>,
    pub(crate) dry_run: bool,
    pub(crate) skill_dirs: Vec<std::path::PathBuf>,
    pub(crate) role_dirs: Vec<String>,
    /// Called when the agent's conversation is reset, rewound or compacted
    /// (see [`ToolRegistry::on_context_reset`]).
    context_resets: Vec<ContextReset>,
    /// Called when the context management drops single results
    /// (see [`ToolRegistry::on_results_left`]).
    results_left: Vec<ResultsLeft>,
}

/// A tool call as the model saw it: name, arguments and full result.
// Only the managed context (feature `ctxman`) drops single results.
#[cfg_attr(not(feature = "ctxman"), allow(dead_code))]
pub(crate) struct SeenResult {
    pub(crate) tool: String,
    pub(crate) args: Value,
    pub(crate) content: String,
}

/// A callback for [`ToolRegistry::on_results_left`].
pub(crate) type ResultsLeft = Arc<dyn Fn(&[SeenResult], &[SeenResult]) + Send + Sync>;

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

    /// Registers `f(gone, present)` to run when the context management drops
    /// single results on its own while the conversation goes on: `gone` left
    /// the context, `present` is what the model still sees in full.
    pub(crate) fn on_results_left(&mut self, f: ResultsLeft) {
        self.results_left.push(f);
    }

    /// Runs the callbacks of [`ToolRegistry::on_results_left`].
    pub(crate) fn results_left(&self, gone: &[SeenResult], present: &[SeenResult]) {
        for f in &self.results_left {
            f(gone, present);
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
            sequential: self.sequential.clone(),
            dry_run: true,
            skill_dirs: self.skill_dirs.clone(),
            role_dirs: self.role_dirs.clone(),
            context_resets: self.context_resets.clone(),
            results_left: self.results_left.clone(),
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
