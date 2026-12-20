//! Die Werkzeuge eines Schwarm-Mitglieds — der Teil des Mitgliederbaus, den
//! jeder Erbauer gleich machen muss.
//!
//! Mitglieder entstehen an zwei Stellen: im `swarm`-Tool
//! ([`crate::dynamic`]) und im Schwarm-Executor von agentkit-work (in
//! agentkit_app). Herkunft der Tool-Teilmenge, System-Prompt, Strategie und
//! Budgets unterscheiden sich dort bewusst. Gleich ist nur die Verdrahtung der
//! Registry — und an der hängt eine Regel, die man nicht vergessen darf:
//! **die Registry und der Run-Handle des Agenten gehören zusammen.** Die
//! Coding-Tools lesen den Stop-Knopf aus dem Handle, mit dem sie registriert
//! wurden; bekommt der Agent einen anderen, beendet das Ende des Schwarms einen
//! laufenden Shell-Befehl nicht (#143). Deshalb gibt es den Handle hier nur
//! zusammen mit der Registry und nur auf dem Weg in den Agent-Builder.

use agentkit::coding::CodingTools;
use agentkit::llm::Llm;
use agentkit::{is_likely_destructive, Agent, AgentBuilder, RunHandle, ToolRegistry};
use std::sync::Arc;

/// Die fertige Registry eines Mitglieds samt dem Run-Handle, mit dem ihre
/// Coding-Tools registriert wurden.
///
/// Die Registry ist offen, weil ein Aufrufer nach dem Dry-Run noch Werkzeuge
/// hinzufügen darf, die nie schreiben (das ctxman-Tool `expand_context_ref`).
/// Der Handle bleibt privat: er erreicht den Agenten nur über
/// [`into_builder`](Self::into_builder).
pub struct MemberTools {
    pub registry: ToolRegistry,
    run: RunHandle,
}

/// Baut die Registry eines Mitglieds von Grund auf, mit eigenem Run-Handle.
///
/// Reihenfolge: Coding-Tools (`tools`: Teilmenge nach Namen, `None` = alle) →
/// `extra` → bei `dry_run` [`ToolRegistry::dry_run_blocking`]. `extra` läuft
/// also VOR dem Dry-Run, damit `--dry-run` auch für die Werkzeuge des Aufrufers
/// gilt. Weil die Registry hier entsteht und nichts erbt, enthält sie
/// strukturell weder `swarm` noch `task`, es sei denn `extra` registriert sie.
///
/// Der Handle ist je Mitglied neu und nicht der des Erzeugers: den Stop-Knopf
/// darin setzt der Actor des Mitglieds, wenn der Schwarm endet. Ein Abbruch des
/// Erzeugers erreicht das Mitglied über den Abbruch des Schwarms.
pub fn build_member_tools(
    coding: &CodingTools,
    tools: Option<&[String]>,
    extra: impl FnOnce(&mut ToolRegistry),
    dry_run: bool,
) -> MemberTools {
    build_member_tools_for_run(coding, tools, |reg, _| extra(reg), dry_run)
}

/// Extra tools such as MCP must use the member's handle, not the caller's.
pub(crate) fn build_member_tools_for_run(
    coding: &CodingTools,
    tools: Option<&[String]>,
    extra: impl FnOnce(&mut ToolRegistry, &RunHandle),
    dry_run: bool,
) -> MemberTools {
    let run = RunHandle::new();
    let coding = coding.clone().with_run_handle(run.clone());
    let mut registry = ToolRegistry::new();
    match tools {
        None => coding.register(&mut registry, None),
        Some(names) => {
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            coding.register(&mut registry, Some(&refs));
        }
    }
    extra(&mut registry, &run);
    if dry_run {
        registry = registry.dry_run_blocking(is_likely_destructive);
    }
    MemberTools { registry, run }
}

impl MemberTools {
    /// Agent-Builder mit dieser Registry und ihrem Run-Handle; alles Übrige
    /// (System-Prompt, Strategie, Budgets) setzt der Aufrufer.
    pub fn into_builder(self, llm: Arc<dyn Llm>) -> AgentBuilder {
        Agent::builder(llm)
            .tools(self.registry)
            .run_handle(self.run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit::events::EventBus;
    use agentkit::llm::Chunk;
    use agentkit::testing::FakeLlm;
    use agentkit::Strategy;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    // `#[cfg(unix)]` wie die #143-Tests: `sleep` und das Beenden des
    // Prozessbaums sind nur unter Unix belegt.
    /// Ein Abbruch über den Lauf des gebauten Agenten erreicht den laufenden
    /// Shell-Befehl — das geht nur, wenn Registry und Agent denselben Handle
    /// teilen. Mit getrennten Handles liefe `sleep 30` bis zum Ende.
    #[test]
    #[cfg(unix)]
    fn registry_und_agent_teilen_den_run_handle() {
        let ws = std::env::temp_dir().join(format!(
            "agentkit_swarm_member_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        let coding =
            CodingTools::with_approve(ws.to_str().unwrap(), true, Arc::new(|_: &str| true), 120);
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(
                0,
                "c1",
                "run_shell",
                &serde_json::json!({"command": "sleep 30"}).to_string(),
            )],
            vec![Chunk::text("ausgeschlafen")],
        ]));
        let namen = vec!["run_shell".to_string()];
        let mut agent = build_member_tools(&coding, Some(&namen), |_| {}, false)
            .into_builder(llm)
            .strategy(Strategy::Plain)
            .retry_backoff_ms(0)
            .build();

        let cancel = agentkit::new_cancel();
        let flipper = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                cancel.store(true, Ordering::SeqCst);
            })
        };
        let bus = EventBus::new();
        let started = Instant::now();
        agent.run_on_bus("Los.", &bus, 0, Some(&cancel), "");
        let dauer = started.elapsed();
        flipper.join().unwrap();

        assert!(
            dauer < Duration::from_secs(15),
            "Abbruch wartete {dauer:?} auf den Shell-Befehl"
        );
        std::fs::remove_dir_all(&ws).ok();
    }
}
