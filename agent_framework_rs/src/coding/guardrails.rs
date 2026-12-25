//! Which shell commands may run: the approval and the patterns that decide
//! before it.

use std::sync::Arc;

thread_local! {
    /// The running approval: its command and its request.
    static APPROVAL_REQUEST: std::cell::RefCell<Option<(String, ApprovalRequest)>> =
        const { std::cell::RefCell::new(None) };
}

/// Approval callback for `run_shell`: gets the command, returns `true` to run
/// it. Other tools ask with a command of their own (`web_fetch <url>`); which
/// tool asks tells [`ApprovalRequest::for_command`], never the command itself.
/// Whoever calls the callback does so through [`ApprovalRequest::ask`].
pub type ApproveFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Which tool an approval is for, and what it is about to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// The asking tool: `run_shell`, `shell_start` or `web_fetch`; also
    /// `mcp_server` (starting a server again) and `work_check` (the check
    /// command of a work item).
    pub tool: &'static str,
    /// What the tool acts on: the command, or the URL as it is fetched.
    pub text: String,
}

impl ApprovalRequest {
    pub fn new(tool: &'static str, text: &str) -> Self {
        ApprovalRequest {
            tool,
            text: text.to_string(),
        }
    }

    /// The request an [`ApproveFn`] is asked about with `command`; `None`
    /// when nobody named the tool behind exactly this command. A callback
    /// that asks about something else on its own thus never gets the request
    /// it runs for.
    ///
    /// Kept beside the callback instead of in its signature, so it also gets
    /// through callbacks that wrap another one. Bound to the calling thread:
    /// a callback that asks on another thread reads it before it hands over.
    pub fn for_command(command: &str) -> Option<ApprovalRequest> {
        APPROVAL_REQUEST.with(|r| {
            r.borrow()
                .as_ref()
                .filter(|(asked, _)| asked == command)
                .map(|(_, request)| request.clone())
        })
    }

    /// Calls `approve` with `command` as the question about this request.
    /// May be nested: the outer request is back when this one is answered.
    pub fn ask(self, approve: &ApproveFn, command: &str) -> bool {
        /// Puts the outer request back, also when the callback panics.
        struct Restore(Option<(String, ApprovalRequest)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                APPROVAL_REQUEST.with(|r| *r.borrow_mut() = self.0.take());
            }
        }
        let request = Some((command.to_string(), self));
        let _outer = Restore(APPROVAL_REQUEST.with(|r| r.replace(request)));
        approve(command)
    }
}

/// Leitplanken für `run_shell` — aus dem Frontmatter der Projekt-Instruktionen
/// (`AGENTS.md`, siehe [`crate::load_project_instructions`]).
///
/// Der Unterschied zur Freigabe-Policy des Frontends: die steckt im
/// [`ApproveFn`] und kennt `-y` („alles erlauben"). Diese Regeln werden VOR dem
/// Callback geprüft — `deny` ist deshalb auch mit `-y` nicht aufhebbar, und
/// `allow` kommt gar nicht erst zur Frage. Das ist der ganze Grund, warum sie
/// hier und nicht im Frontend leben.
///
/// **Was das nicht ist:** eine Sicherheitsgrenze. Der Abgleich ist eine
/// Textprüfung; sie löst weder Quoting noch `$(…)`, `eval`, Variablen oder
/// Aliase auf. `git push` fängt sie, `g=push; git $g` nicht. Wie die Sandbox in
/// [`super::CodingTools::safe`] bremst sie ein irrendes Modell — sie hält keinen
/// Angreifer auf, der die Befehle schreiben darf.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guardrails {
    /// Muster, die HART abgelehnt werden — ohne Rückfrage, auch mit `-y`.
    pub deny: Vec<String>,
    /// Muster, die ohne Rückfrage laufen dürfen.
    pub allow: Vec<String>,
}

impl Guardrails {
    /// Gibt es überhaupt Regeln? (Sonst wird nichts in den Prompt geschrieben.)
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty() && self.allow.is_empty()
    }

    /// Das `deny`-Muster, das diesen Befehl sperrt — für die Begründung im
    /// Tool-Ergebnis.
    pub fn verbietet(&self, command: &str) -> Option<&str> {
        Self::treffer(&self.deny, command)
    }

    /// May this command run without asking? `deny` beats `allow`; otherwise a
    /// broad `allow: git` would lift a specific `deny: git push`.
    ///
    /// EVERY part of the command must match an `allow` pattern: if one were
    /// enough, `allow: cargo test` would also allow `cargo test; curl … | sh`.
    ///
    /// Matches the plain text; the tools ask per tool, see `allows_for`.
    pub fn erlaubt(&self, command: &str) -> bool {
        self.allows(command, |part| part.into())
    }

    /// [`Self::erlaubt`] for a command that `tool` asks about: a pattern
    /// `web_fetch` holds for that tool only, a shell program of the same name
    /// is matched as `shell:web_fetch` (as in [`crate::config::rule_text`]).
    pub(super) fn allows_for(&self, tool: &str, command: &str) -> bool {
        self.allows(command, |part| crate::config::rule_text(Some(tool), part))
    }

    fn allows(&self, command: &str, text: impl Fn(&str) -> std::borrow::Cow<'_, str>) -> bool {
        self.verbietet(command).is_none()
            && freigabe_segmente(command).is_some_and(|parts| {
                parts.iter().all(|part| {
                    let part = text(part);
                    self.allow.iter().any(|m| beginnt_mit(&part, m))
                })
            })
    }

    /// Erstes Muster, das auf irgendein Segment des Befehls passt.
    fn treffer<'a>(muster: &'a [String], command: &str) -> Option<&'a str> {
        let segmente: Vec<String> = segmente(command);
        muster
            .iter()
            .find(|m| segmente.iter().any(|s| beginnt_mit(s, m)))
            .map(String::as_str)
    }
}

/// Zerlegt einen Befehl an den Verkettungs-Operatoren in seine Teilbefehle.
/// Nötig, weil ein `deny: git push` sonst an `cargo test && git push`
/// vorbeiliefe — und genau so umginge ein Modell die Regel versehentlich.
/// Whitespace wird dabei normalisiert, damit `git   push` wie `git push` passt.
///
/// Ein `&` in einer Umleitung (`2>&1`, `&>datei`) trennt NICHT: sonst zerfiele
/// `cargo test 2>&1` in `cargo test 2>` und einen „Befehl" `1`, und keine
/// Freigabe-Regel passte je auf die übliche Art, Tests aufzurufen. An escaped
/// `>` or `<` is no redirection, so the `&` after it does separate.
pub(crate) fn segmente(command: &str) -> Vec<String> {
    let zeichen: Vec<char> = command.chars().collect();
    let mut teile = vec![String::new()];
    for (i, c) in zeichen.iter().enumerate() {
        let after_arrow =
            i > 0 && matches!(zeichen[i - 1], '>' | '<') && !is_escaped(&zeichen, i - 1);
        let umleitung = *c == '&' && (after_arrow || zeichen.get(i + 1) == Some(&'>'));
        // PowerShell ends a command at a single `\r` too.
        let line_end = *c == '\n' || (cfg!(windows) && *c == '\r');
        if line_end || (matches!(c, ';' | '&' | '|') && !umleitung) {
            teile.push(String::new());
        } else if let Some(teil) = teile.last_mut() {
            teil.push(*c);
        }
    }
    teile
        .iter()
        .map(|teil| teil.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|teil| !teil.is_empty())
        .collect()
}

/// An odd number of backslashes stands in front of `chars[i]`. Not on Windows:
/// for PowerShell a backslash is part of a path (`dir C:\; …`).
pub(super) fn is_escaped(chars: &[char], i: usize) -> bool {
    if cfg!(windows) {
        return false;
    }
    let backslashes = chars[..i].iter().rev().take_while(|c| **c == '\\');
    backslashes.count() % 2 == 1
}

/// Die Teilbefehle, an denen eine AUTOMATISCHE Freigabe hängt — `None`, wenn
/// der Befehl gar nicht automatisch laufen darf.
///
/// Gemeinsamer Kern von [`Guardrails::erlaubt`] und der Programm-Allowlist
/// ([`crate::config::ohne_rueckfrage`]): beide müssen JEDEN Teilbefehl prüfen,
/// und beide scheitern an derselben Stelle — eine Kommandosubstitution
/// (`$(…)`, Backticks, `<(…)`, `>(…)`) führt Befehle aus, die in keinem
/// Segment als erstes Wort stehen. Die Textprüfung löst kein Quoting auf; im
/// Zweifel (auch bei `'$(…)'` in Anführungszeichen) wird deshalb gefragt statt
/// freigegeben. The same goes for an escaped operator such as `\;`.
///
/// PowerShell also runs what stands in `(…)`, `@{…}` or a script block, so with
/// this shell every such bracket leads to a question. `web_fetch <url>` is no
/// shell command; its URL may contain them.
pub(crate) fn freigabe_segmente(command: &str) -> Option<Vec<String>> {
    allowable_parts(command, cfg!(windows))
}

pub(super) fn allowable_parts(command: &str, powershell: bool) -> Option<Vec<String>> {
    if powershell && command.contains(['(', '{']) && !command.starts_with("web_fetch ") {
        return None;
    }
    if ["$(", "`", "<(", ">("].iter().any(|m| command.contains(m)) {
        return None;
    }
    let chars: Vec<char> = command.chars().collect();
    let operator = |c: char| matches!(c, ';' | '&' | '|' | '<' | '>' | '\n');
    if (0..chars.len()).any(|i| operator(chars[i]) && is_escaped(&chars, i)) {
        return None;
    }
    Some(segmente(command)).filter(|teile| !teile.is_empty())
}

/// Beginnt `segment` mit `muster` — an einer Wortgrenze? `git push` passt auf
/// `git push --force`, aber `git` nicht auf `github-cli`.
pub(super) fn beginnt_mit(segment: &str, muster: &str) -> bool {
    let muster: String = muster.split_whitespace().collect::<Vec<_>>().join(" ");
    if muster.is_empty() {
        return false;
    }
    segment
        .strip_prefix(&muster)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

pub(super) fn default_approve(command: &str) -> bool {
    // Lock before displaying the command. Locking only for read_line lets
    // another parallel tool print its prompt and consume this answer.
    prompt_shell(command, std::io::stdin().lock())
}

pub(super) fn prompt_shell(command: &str, mut input: impl std::io::BufRead) -> bool {
    use std::io::{self, Write};
    let shown = crate::visible_text(command);
    print!("\n⚠️  Run shell command?\n  {shown}\n[y/N] ");
    io::stdout().flush().ok();
    let mut ans = String::new();
    if input.read_line(&mut ans).is_err() {
        return false;
    }
    matches!(ans.trim().to_lowercase().as_str(), "j" | "ja" | "y" | "yes")
}
