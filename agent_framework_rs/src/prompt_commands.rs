//! Prompt commands: slash commands in the REPL and TUI that turn into a task
//! for the agent (`/review src/lib.rs`).
//!
//! The frontend loads them (the executable reads `<config_dir>/commands/*.md`
//! and the commands of enabled plugins); this crate knows no files. What lives
//! here are the rules both frontends share: which command a typed line calls,
//! how the arguments fill the template, and that a built-in name wins.

/// A slash command that supplies a prompt template and nothing else.
///
/// Settings of the command file (`model`, `tools`, …) are deliberately not
/// applied: a session keeps its model, tools and approvals, so a command can
/// never widen them halfway through. They only count for `agentkit run NAME`.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptCommand {
    /// Without the leading slash, e.g. `review`.
    pub name: String,
    /// One line for `/help` and completion.
    pub help: String,
    /// The prompt; [`ARGUMENTS`] is replaced by the text after the name.
    pub template: String,
    /// Settings the command file names that a session ignores (for the notice).
    pub ignored_settings: Vec<String>,
}

/// Placeholder for the arguments, the same one skills use.
pub const ARGUMENTS: &str = "$ARGUMENTS";

impl PromptCommand {
    /// The task for `/name args`. Without the placeholder, non-empty arguments
    /// are appended after a blank line — typed text is never dropped silently.
    pub fn prompt(&self, args: &str) -> String {
        if self.template.contains(ARGUMENTS) {
            self.template.replace(ARGUMENTS, args)
        } else if args.is_empty() {
            self.template.clone()
        } else {
            format!("{}\n\n{args}", self.template)
        }
    }

    /// Whether the template expects arguments (completion inserts `/name `).
    pub fn takes_arguments(&self) -> bool {
        self.template.contains(ARGUMENTS)
    }

    /// One line telling which settings of the command file a session ignores;
    /// `None` when it names none.
    pub fn settings_notice(&self) -> Option<String> {
        if self.ignored_settings.is_empty() {
            return None;
        }
        Some(format!(
            "/{} sends only its prompt; its settings ({}) apply with `agentkit run {}`.",
            self.name,
            self.ignored_settings.join(", "),
            self.name
        ))
    }
}

/// The command a typed line calls, with the trimmed arguments. The name ends at
/// the first whitespace and matches case-insensitively, like the built-ins;
/// the arguments keep their line breaks.
pub fn find_prompt_command<'a, 'b>(
    commands: &'a [PromptCommand],
    input: &'b str,
) -> Option<(&'a PromptCommand, &'b str)> {
    let rest = input.trim_start().strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    let name = name.to_lowercase();
    commands
        .iter()
        .find(|c| c.name.to_lowercase() == name)
        .map(|c| (c, args))
}

/// Removes the commands a built-in slash command shadows and returns one
/// warning per removed command. The built-in wins: a file must not change what
/// `/exit` or `/undo` does. Warned here, once, because the frontend calls this
/// once at start.
pub fn drop_shadowed(
    commands: Vec<PromptCommand>,
    is_builtin: impl Fn(&str) -> bool,
) -> (Vec<PromptCommand>, Vec<String>) {
    let mut warnings = Vec::new();
    let kept = commands
        .into_iter()
        .filter(|c| {
            let shadowed = is_builtin(&c.name.to_lowercase());
            if shadowed {
                warnings.push(format!(
                    "Custom command /{0} is hidden: the built-in /{0} takes precedence \
                     (rename commands/{0}.md to use it).",
                    c.name
                ));
            }
            !shadowed
        })
        .collect();
    (kept, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, template: &str) -> PromptCommand {
        PromptCommand {
            name: name.into(),
            help: String::new(),
            template: template.into(),
            ignored_settings: Vec::new(),
        }
    }

    #[test]
    fn arguments_fill_the_placeholder() {
        let c = cmd("review", "Review $ARGUMENTS for bugs.");
        assert_eq!(c.prompt("src/lib.rs"), "Review src/lib.rs for bugs.");
        assert_eq!(c.prompt(""), "Review  for bugs.");
        assert!(c.takes_arguments());
    }

    #[test]
    fn arguments_without_placeholder_are_appended() {
        let c = cmd("explain", "Explain the code.");
        assert_eq!(c.prompt(""), "Explain the code.");
        assert_eq!(
            c.prompt("only main.rs"),
            "Explain the code.\n\nonly main.rs"
        );
        assert!(!c.takes_arguments());
    }

    #[test]
    fn a_line_finds_its_command_with_trimmed_arguments() {
        let cmds = vec![cmd("review", "x"), cmd("Explain", "y")];
        let (c, args) = find_prompt_command(&cmds, "/review  a b\nc ").unwrap();
        assert_eq!(c.name, "review");
        assert_eq!(args, "a b\nc");
        assert_eq!(find_prompt_command(&cmds, "/REVIEW").unwrap().1, "");
        assert_eq!(
            find_prompt_command(&cmds, "/explain").unwrap().0.name,
            "Explain"
        );
        assert!(find_prompt_command(&cmds, "/reviewer").is_none());
        assert!(find_prompt_command(&cmds, "review").is_none());
    }

    #[test]
    fn a_builtin_name_wins_and_warns_once_per_command() {
        let cmds = vec![cmd("help", "x"), cmd("review", "y"), cmd("Exit", "z")];
        let (kept, warnings) = drop_shadowed(cmds, |n| n == "help" || n == "exit");
        assert_eq!(kept, vec![cmd("review", "y")]);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("/help"), "{warnings:?}");
        assert!(warnings[1].contains("/Exit"), "{warnings:?}");
    }

    #[test]
    fn notice_names_the_ignored_settings() {
        let mut c = cmd("review", "x");
        assert_eq!(c.settings_notice(), None);
        c.ignored_settings = vec!["model".into(), "tools".into()];
        let notice = c.settings_notice().unwrap();
        assert!(notice.contains("model, tools"), "{notice}");
        assert!(notice.contains("agentkit run review"), "{notice}");
    }
}
