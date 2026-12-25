//! Autovervollständigung (`/` Befehle, `@` Dateien) sowie Workspace-/Git-Helfer.
//!
//! Beide Popups erscheinen schwebend direkt über dem Eingabefeld (wie in der
//! Google Antigravity CLI) und lassen sich mit `↑`/`↓`, `Tab`, `Enter` und `Esc`
//! bedienen. Die Dateisuche läuft lokal im Workspace ohne externe Tools.

use std::path::{Path, PathBuf};

use super::TuiCommand;
use crate::PromptCommand;

/// Beschreibung eines eingebauten Slash-Befehls für Autocomplete und `/help`.
#[derive(Clone, Copy)]
pub struct SlashSpec {
    pub name: &'static str,
    /// Optionaler Parameter-Hinweis für die Anzeige (z. B. `[pfad]`).
    pub args: &'static str,
    pub desc: &'static str,
    /// `true`: Enter im Popup übernimmt `/befehl ` zur Vervollständigung statt
    /// sofort auszuführen (für Befehle, die typischerweise ein Argument erwarten).
    pub needs_arg: bool,
}

/// Names `App::handle_slash` answers that [`BUILTIN_SLASH`] does not list.
pub const TUI_ALIASES: &[&str] = &["ctx", "keys", "quit", "perms"];

/// Alle eingebauten Slash-Befehle des TUI in geordneter Reihenfolge.
pub const BUILTIN_SLASH: &[SlashSpec] = &[
    SlashSpec {
        name: "help",
        args: "",
        desc: "Befehls- und Tastenkürzel-Übersicht anzeigen",
        needs_arg: false,
    },
    SlashSpec {
        name: "clear",
        args: "",
        desc: "Verlauf leeren und frisch starten (Alias: /new)",
        needs_arg: false,
    },
    SlashSpec {
        name: "new",
        args: "",
        desc: "Neue Unterhaltung beginnen (Alias für /clear)",
        needs_arg: false,
    },
    SlashSpec {
        name: "image",
        args: "PATH|clear",
        desc: "Attach an image to the next prompt or remove all attachments",
        needs_arg: true,
    },
    SlashSpec {
        name: "context",
        args: "[alles|<n>|<agent>]",
        desc: "Kontext-Belegung, Nachrichten und Sub-Agenten anzeigen",
        needs_arg: false,
    },
    SlashSpec {
        name: "compact",
        args: "[hinweis]",
        desc: "Kontext jetzt verdichten",
        needs_arg: false,
    },
    SlashSpec {
        name: "diff",
        args: "",
        desc: "Git-Diff-Ansicht öffnen (Ctrl+R)",
        needs_arg: false,
    },
    SlashSpec {
        name: "mcp",
        args: "[retry [name]]",
        desc: "Manage MCP servers and tools (F2); retry connects failed servers",
        needs_arg: false,
    },
    SlashSpec {
        name: "mode",
        args: "[nachfragen|auto|plan]",
        desc: "Ausführungsmodus anzeigen oder umschalten (Shift+Tab)",
        needs_arg: false,
    },
    SlashSpec {
        name: "plan",
        args: "[aufgabe]",
        desc: "In den Plan-Modus wechseln (optional direkt planen)",
        needs_arg: false,
    },
    SlashSpec {
        name: "tools",
        args: "",
        desc: "Alle registrierten Werkzeuge auflisten",
        needs_arg: false,
    },
    SlashSpec {
        name: "status",
        args: "",
        desc: "Sitzungs- und Umgebungsstatus anzeigen",
        needs_arg: false,
    },
    SlashSpec {
        name: "model",
        args: "[name]",
        desc: "Modell anzeigen oder auf eines aus config.json wechseln",
        needs_arg: false,
    },
    SlashSpec {
        name: "theme",
        args: "[antigravity|tokyo-night|ansi]",
        desc: "Farbschema anzeigen oder wechseln",
        needs_arg: false,
    },
    SlashSpec {
        name: "tips",
        args: "",
        desc: "Rotierende Tipps unter dem Spinner ein-/ausschalten",
        needs_arg: false,
    },
    SlashSpec {
        name: "keybindings",
        args: "",
        desc: "Interaktive Tastenkürzel-Übersicht öffnen (?)",
        needs_arg: false,
    },
    SlashSpec {
        name: "export",
        args: "[datei] [--json]",
        desc: "Verlauf als Markdown anzeigen oder in Datei schreiben",
        needs_arg: false,
    },
    SlashSpec {
        name: "add-dir",
        args: "<pfad>",
        desc: "Weiteres Arbeitsverzeichnis für die Sandbox freigeben",
        needs_arg: true,
    },
    SlashSpec {
        name: "workspace",
        args: "[save|list]",
        desc: "Arbeitsbereich anzeigen, speichern oder auflisten",
        needs_arg: false,
    },
    SlashSpec {
        name: "undo",
        args: "[all|list]",
        desc: "Undo the last file change (all: every one, list: show them)",
        needs_arg: false,
    },
    SlashSpec {
        name: "rewind",
        args: "[<n>]",
        desc: "List the turns; /rewind <n> goes back to before turn n",
        needs_arg: false,
    },
    SlashSpec {
        name: "fork",
        args: "[<n> [file]]",
        desc: "Like /rewind, but saves the current branch to a file first",
        needs_arg: false,
    },
    SlashSpec {
        name: "sessions",
        args: "",
        desc: "List the saved sessions of this project",
        needs_arg: false,
    },
    SlashSpec {
        name: "permissions",
        args: "",
        desc: "Show the approval mode and the persistent allow list",
        needs_arg: false,
    },
    SlashSpec {
        name: "init",
        args: "",
        desc: "Create a skeleton AGENTS.md (project instructions)",
        needs_arg: false,
    },
    SlashSpec {
        name: "reset",
        args: "",
        desc: "Unterhaltung beim Agenten zurücksetzen",
        needs_arg: false,
    },
    SlashSpec {
        name: "exit",
        args: "",
        desc: "TUI beenden (Alias: /quit, Ctrl+D Ctrl+D)",
        needs_arg: false,
    },
];

/// Ein einzelner Eintrag im schwebenden Autocomplete-Popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupItem {
    /// Anzeige-Kopf (z. B. `/context` oder `src/tui/mod.rs`).
    pub label: String,
    /// Optionaler Argument-Hinweis oder Datei-Typ-Tag.
    pub hint: String,
    /// Beschreibung rechts daneben.
    pub desc: String,
    /// Text, der bei Auswahl in den Eingabepuffer übernommen wird.
    pub insert: String,
    /// Bei Slash-Befehlen: ob `Enter` sofort ausführt (`false`) oder erst
    /// vervollständigt (`true`).
    pub complete_only: bool,
}

/// Art des aktiven Autocomplete-Popups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupKind {
    Slash,
    Mention,
}

/// Zustand des schwebenden Autocomplete-Popups über dem Eingabefeld.
#[derive(Debug, Clone)]
pub struct AutocompletePopup {
    pub kind: PopupKind,
    /// Start-Zeichenindex im [`InputBuffer`], ab dem ersetzt wird (inkl. `/` bzw. `@`).
    pub start: usize,
    /// Aktuelle Filter-Zeichenfolge hinter `/` bzw. `@`.
    pub query: String,
    pub items: Vec<PopupItem>,
    pub selected: usize,
}

impl AutocompletePopup {
    pub fn move_sel(&mut self, delta: i32) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        if delta < 0 {
            let step = delta.unsigned_abs() as usize;
            if self.selected >= step {
                self.selected -= step;
            } else {
                self.selected = len - 1; // Umlauf nach unten wie in agy
            }
        } else {
            self.selected = (self.selected + delta as usize) % len;
        }
    }

    pub fn current(&self) -> Option<&PopupItem> {
        self.items.get(self.selected)
    }
}

/// Erkennt anhand des Texts vor dem Cursor, ob ein `/`- oder `@`-Popup aktiv
/// sein sollte, und liefert die gefilterten Vorschläge.
pub fn compute_popup(
    before_cursor: &str,
    extra_commands: &[TuiCommand],
    prompt_commands: &[PromptCommand],
    workspace_files: &[String],
) -> Option<AutocompletePopup> {
    // 1) Slash-Befehl: nur wenn die gesamte Eingabe mit `/` beginnt und noch
    // kein Leerzeichen oder Zeilenumbruch folgt.
    if let Some(rest) = before_cursor.strip_prefix('/') {
        if !rest.contains(char::is_whitespace) {
            let query = rest.to_ascii_lowercase();
            let items = filter_slash(&query, extra_commands, prompt_commands);
            if !items.is_empty() {
                return Some(AutocompletePopup {
                    kind: PopupKind::Slash,
                    start: 0,
                    query,
                    items,
                    selected: 0,
                });
            }
        }
        return None;
    }

    // 2) `@`-Datei-Erwähnung: letztes Token vor dem Cursor beginnt mit `@`
    // (entweder am Textanfang oder direkt nach Whitespace).
    let chars: Vec<char> = before_cursor.chars().collect();
    let mut tok_start = chars.len();
    while tok_start > 0 && !chars[tok_start - 1].is_whitespace() {
        tok_start -= 1;
    }
    if chars.get(tok_start) == Some(&'@') {
        let query: String = chars[tok_start + 1..].iter().collect();
        let items = filter_files(&query, workspace_files);
        if !items.is_empty() {
            return Some(AutocompletePopup {
                kind: PopupKind::Mention,
                start: tok_start,
                query,
                items,
                selected: 0,
            });
        }
    }
    None
}

/// Filters built-in, frontend and custom slash commands: prefix matches first,
/// then substring matches.
fn filter_slash(
    query: &str,
    extra_commands: &[TuiCommand],
    prompt_commands: &[PromptCommand],
) -> Vec<PopupItem> {
    // A typed alias (`/quit`) is a complete command: no popup, so Enter sends
    // it as typed and no custom command (`/quit-now`) takes its place.
    if TUI_ALIASES.contains(&query) {
        return Vec::new();
    }
    let mut prefix: Vec<PopupItem> = Vec::new();
    let mut contains: Vec<PopupItem> = Vec::new();

    for spec in BUILTIN_SLASH {
        let name = spec.name;
        if query.is_empty() || name.starts_with(query) {
            prefix.push(PopupItem {
                label: format!("/{name}"),
                hint: spec.args.to_string(),
                desc: spec.desc.to_string(),
                insert: if spec.needs_arg {
                    format!("/{name} ")
                } else {
                    format!("/{name}")
                },
                complete_only: spec.needs_arg,
            });
        } else if name.contains(query) || spec.desc.to_ascii_lowercase().contains(query) {
            contains.push(PopupItem {
                label: format!("/{name}"),
                hint: spec.args.to_string(),
                desc: spec.desc.to_string(),
                insert: if spec.needs_arg {
                    format!("/{name} ")
                } else {
                    format!("/{name}")
                },
                complete_only: spec.needs_arg,
            });
        }
    }

    for cmd in extra_commands {
        let lower = cmd.name.to_ascii_lowercase();
        let item = PopupItem {
            label: format!("/{}", cmd.name),
            hint: String::new(),
            desc: cmd.help.clone(),
            insert: format!("/{}", cmd.name),
            complete_only: false,
        };
        if query.is_empty() || lower.starts_with(query) {
            prefix.push(item);
        } else if lower.contains(query) || cmd.help.to_ascii_lowercase().contains(query) {
            contains.push(item);
        }
    }

    // A command whose template takes arguments completes to `/name ` and waits
    // for them, like a built-in with `needs_arg`.
    for cmd in prompt_commands {
        let lower = cmd.name.to_ascii_lowercase();
        let takes_args = cmd.takes_arguments();
        let item = PopupItem {
            label: format!("/{}", cmd.name),
            hint: if takes_args { "<args>" } else { "" }.to_string(),
            desc: cmd.help.clone(),
            insert: if takes_args {
                format!("/{} ", cmd.name)
            } else {
                format!("/{}", cmd.name)
            },
            complete_only: takes_args,
        };
        if query.is_empty() || lower.starts_with(query) {
            prefix.push(item);
        } else if lower.contains(query) || cmd.help.to_ascii_lowercase().contains(query) {
            contains.push(item);
        }
    }

    prefix.extend(contains);
    // The command named exactly comes first: Enter on `/un` runs a custom
    // `/un`, not the built-in `/undo` it is a prefix of.
    if let Some(i) = prefix
        .iter()
        .position(|item| item.label[1..].eq_ignore_ascii_case(query))
    {
        let exact = prefix.remove(i);
        prefix.insert(0, exact);
    }
    prefix
}

/// Filtert Workspace-Dateien für `@`-Erwähnungen (Dateiname-Präfix > Pfad-Präfix > Substring).
fn filter_files(query: &str, files: &[String]) -> Vec<PopupItem> {
    let q = query.to_ascii_lowercase();
    let mut scored: Vec<(u8, &String)> = Vec::new();
    for path in files {
        let lower = path.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        let rank = if q.is_empty() {
            1
        } else if base.starts_with(&q) {
            0
        } else if lower.starts_with(&q) {
            1
        } else if lower.contains(&q) {
            2
        } else {
            continue;
        };
        scored.push((rank, path));
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(12)
        .map(|(_, path)| {
            let is_dir = path.ends_with('/');
            PopupItem {
                label: format!("@{path}"),
                hint: if is_dir { "Ordner" } else { "Datei" }.to_string(),
                desc: String::new(),
                insert: format!("{path} "),
                complete_only: true,
            }
        })
        .collect()
}

/// Verzeichnisse, die beim `@`-Scan immer übersprungen werden (Rauschen & Größe).
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".codegraph",
    ".venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
];

/// Obergrenze für gesammelte Einträge beim `@`-Scan, damit große Repos sofort reagieren.
const MAX_SCAN_ENTRIES: usize = 600;

/// Sammelt relative Pfade im Workspace (Breitensuche, sortiert, begrenzt).
pub fn scan_workspace_files(workspace: &str) -> Vec<String> {
    let root = PathBuf::from(workspace);
    if !root.is_dir() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.clone(), String::new(), 0usize));

    while let Some((dir, rel, depth)) = queue.pop_front() {
        if out.len() >= MAX_SCAN_ENTRIES || depth > 5 {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= MAX_SCAN_ENTRIES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let is_dir = path.is_dir();
            if is_dir && SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let rel_path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if is_dir {
                out.push(format!("{rel_path}/"));
                queue.push_back((path, rel_path, depth + 1));
            } else {
                out.push(rel_path);
            }
        }
    }
    out
}

/// Liest den aktuellen Git-Branch direkt aus `.git/HEAD` (kein Subprozess,
/// funktioniert auch in Git-Worktrees, offline und in jeder Sandbox).
pub fn detect_git_branch(workspace: &str) -> Option<String> {
    let mut cur = PathBuf::from(workspace)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(workspace));
    for _ in 0..8 {
        let dot_git = cur.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            // Git-Worktree: `.git` enthält `gitdir: <pfad>`
            std::fs::read_to_string(&dot_git).ok().and_then(|s| {
                let target = s.trim().strip_prefix("gitdir:")?.trim();
                let p = Path::new(target);
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cur.join(p)
                };
                Some(resolved.join("HEAD"))
            })
        } else {
            None
        };
        if let Some(hp) = head_path {
            if let Ok(content) = std::fs::read_to_string(hp) {
                let line = content.trim();
                if let Some(branch) = line.strip_prefix("ref: refs/heads/") {
                    return Some(branch.to_string());
                }
                // Only a commit ID; the file may hold anything.
                let commit = line.bytes().all(|b| b.is_ascii_hexdigit());
                if let Some(short) = line.get(..7).filter(|_| commit) {
                    return Some(format!("detached@{short}"));
                }
            }
            return None;
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

/// Kompakter Anzeigename für das Arbeitsverzeichnis (ersetzt `$HOME`/`%USERPROFILE%`
/// durch `~` und kürzt tiefe Pfade auf die letzten zwei Segmente).
pub fn shorten_workspace(workspace: &str) -> String {
    let canon = PathBuf::from(workspace)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(workspace));
    let mut s = canon.to_string_lossy().into_owned();
    // Windows-Extended-Prefix `\\?\` entfernen, damit der Pfad lesbar bleibt.
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        if let Some(rest) = s.strip_prefix(&home) {
            if rest.is_empty() {
                return "~".to_string();
            }
            let clean = rest.replace('\\', "/");
            let parts: Vec<&str> = clean.split('/').filter(|p| !p.is_empty()).collect();
            if parts.len() <= 2 {
                return format!("~/{}", parts.join("/"));
            }
            return format!("~/…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        }
    }
    let clean = s.replace('\\', "/");
    let parts: Vec<&str> = clean.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        clean
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

/// Lädt den aktuellen `git diff` (Working Tree + Staged + Status-Übersicht)
/// für das `/diff` / `Ctrl+R` Review-Overlay.
///
/// Without `tools` (demo mode) new ones for `workspace` do, but not for a
/// directory that does not exist: they would create it.
pub fn collect_git_diff(tools: Option<&crate::CodingTools>, workspace: &str) -> (String, usize) {
    let changes = match tools {
        Some(tools) => tools.git_changes(),
        None if !Path::new(workspace).is_dir() => Err(format!("{workspace} does not exist.")),
        None => crate::CodingTools::new(workspace, false).git_changes(),
    };
    let [status, staged, unstaged] = match changes {
        Ok(changes) => changes,
        Err(e) => {
            let text = format!("Kein Git-Repository oder `git` nicht verfügbar.\n\n{e}");
            return (text, 0);
        }
    };
    let changed_files = status.lines().filter(|l| !l.trim().is_empty()).count();

    if changed_files == 0 && unstaged.trim().is_empty() && staged.trim().is_empty() {
        return (
            "Arbeitsverzeichnis ist sauber — keine ausstehenden Änderungen.".to_string(),
            0,
        );
    }

    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str("# Geänderte Dateien\n");
        out.push_str(status.trim_end());
        out.push_str("\n\n");
    }
    if !staged.trim().is_empty() {
        out.push_str("# Vorgemerkte Änderungen (staged)\n");
        out.push_str(staged.trim_end());
        out.push_str("\n\n");
    }
    if !unstaged.trim().is_empty() {
        out.push_str("# Ungesicherte Änderungen (working tree)\n");
        out.push_str(unstaged.trim_end());
        out.push('\n');
    }
    (out, changed_files)
}
