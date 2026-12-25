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
/// an exact match wins, so `/review` calls `review.md` even when a file system
/// that tells case apart also holds `Review.md` (as `agentkit run review`
/// does). The arguments keep their line breaks.
pub fn find_prompt_command<'a, 'b>(
    commands: &'a [PromptCommand],
    input: &'b str,
) -> Option<(&'a PromptCommand, &'b str)> {
    let rest = input.trim_start().strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(i) => (&rest[..i], rest[i..].trim()),
        None => (rest, ""),
    };
    let lower = name.to_lowercase();
    commands
        .iter()
        .find(|c| c.name == name)
        .or_else(|| commands.iter().find(|c| c.name.to_lowercase() == lower))
        .map(|c| (c, args))
}

/// What a line means while a plan waits for approval. A custom command's
/// prompt never approves or discards the plan: its text comes from a file, so
/// a command whose prompt is `1` must not switch on automatic shell approval.
/// It counts as a remark on the plan, like any other typed text.
pub fn plan_reply_to(input: &str, from_command: bool) -> crate::PlanReply {
    if from_command {
        crate::PlanReply::Revise(input.trim().to_string())
    } else {
        crate::plan_reply(input)
    }
}

/// `text` as one printable line: control characters (line breaks, escape
/// sequences) become spaces. For text from a command file that reaches the
/// terminal, such as the `/help` line of a plugin command.
pub fn printable_line(text: &str) -> String {
    printable_text(text).replace(['\n', '\t'], " ")
}

/// `text` safe to print on a terminal: control characters other than newline
/// and tab become spaces, so an escape sequence in a tool result cannot clear
/// the screen, set the window title or hide lines.
pub fn printable_text(text: &str) -> String {
    text.replace(|c: char| c.is_control() && c != '\n' && c != '\t', " ")
}

/// [`printable_text`] for a text the user decides on, such as a command that
/// waits for approval: characters that are invisible or change the order of
/// the ones around them appear as `<U+202E>`. Elsewhere they are legitimate
/// (Arabic, Hebrew). What makes one emoji out of several signs stays.
pub fn visible_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut before = ' ';
    for c in printable_text(text).chars() {
        let emoji =
            matches!(before, '\u{2190}'..='\u{2bff}' | '\u{1f000}'..='\u{1faff}' | '\u{fe0f}');
        before = c;
        match c {
            '\u{200d}' | '\u{fe0f}' if emoji => out.push(c),
            '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e0fff}' => out.push_str(&format!("<U+{:04X}>", c as u32)),
            _ => out.push(c),
        }
    }
    out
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
                     (rename the command file {0}.md to use it).",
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
    fn an_exact_name_wins_over_a_case_insensitive_one() {
        let cmds = vec![cmd("Review", "upper"), cmd("review", "lower")];
        assert_eq!(
            find_prompt_command(&cmds, "/review").unwrap().0.template,
            "lower"
        );
        assert_eq!(
            find_prompt_command(&cmds, "/Review").unwrap().0.template,
            "upper"
        );
        assert_eq!(
            find_prompt_command(&cmds, "/REVIEW").unwrap().0.template,
            "upper"
        );
    }

    #[test]
    fn a_command_prompt_never_approves_a_plan() {
        use crate::PlanReply;
        assert_eq!(plan_reply_to("1", false), PlanReply::Execute { auto: true });
        assert_eq!(plan_reply_to(" 1 ", true), PlanReply::Revise("1".into()));
        assert_eq!(
            plan_reply_to("nein", true),
            PlanReply::Revise("nein".into())
        );
        assert_eq!(
            plan_reply_to("more tests", false),
            PlanReply::Revise("more tests".into())
        );
    }

    #[test]
    fn printable_line_drops_control_characters() {
        assert_eq!(printable_line("a\x1b]0;x\x07b\nc"), "a ]0;x b c");
        assert_eq!(printable_line("plain"), "plain");
    }

    #[test]
    fn printable_text_keeps_newline_and_tab() {
        assert_eq!(printable_text("a\tb\n\x1b[2Jc\r\u{9b}d"), "a\tb\n [2Jc  d");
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

    #[test]
    fn visible_text_shows_what_a_terminal_hides() {
        assert_eq!(
            visible_text("rm a.txt # \u{202e}txt.b\u{200b}\x1b[2J\n\u{e0041}"),
            "rm a.txt # <U+202E>txt.b<U+200B> [2J\n<U+E0041>"
        );
        // Two names that would look the same.
        assert_eq!(visible_text("a\u{34f} a\u{fe0f}"), "a<U+034F> a<U+FE0F>");
        let plain = "echo 'Größe 你好 שלום 😀 ⚠️ 👩‍💻' | tee x\ty";
        assert_eq!(visible_text(plain), plain);
    }
}
