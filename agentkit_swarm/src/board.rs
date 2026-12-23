//! The board: what the members of a swarm share beyond messages — who works
//! on which task, what was found, what is still open.
//!
//! It lives as long as the swarm. Lasting knowledge belongs in the knowledge
//! graph, and a member's own history stays private: the board only carries
//! short entries, so sharing them costs little and does not make the members
//! think alike.

use crate::message::AgentId;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Upper bound of entries; together with [`MAX_CLAIMS`] it also bounds how
/// often the runtime wakes members for tasks.
pub const MAX_ENTRIES: usize = 200;
/// Upper bound of one text, in characters.
pub const MAX_TEXT_CHARS: usize = 4_000;
/// A task given back this often counts as failed instead of open. Without it
/// a task nobody can do would keep the swarm busy forever.
pub const MAX_CLAIMS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Task,
    Finding,
    Question,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    Open,
    /// A task somebody works on (`BoardEntry::owner`).
    Taken,
    Done,
    /// A task given back [`MAX_CLAIMS`] times, or one nobody took.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BoardEntry {
    pub id: String,
    pub kind: EntryKind,
    pub author: AgentId,
    pub text: String,
    pub status: EntryStatus,
    pub owner: Option<AgentId>,
    /// The result of a task or the answer to a question.
    pub result: Option<String>,
    /// Who made the last change; empty for the runtime.
    pub changed_by: AgentId,
    #[serde(skip)]
    claims: u32,
    #[serde(skip)]
    revision: u64,
}

#[derive(Default)]
struct State {
    entries: Vec<BoardEntry>,
    revision: u64,
    progress: u64,
}

impl State {
    /// Marks entry `i` as changed by `who` and returns a copy.
    fn touch(&mut self, i: usize, who: &str) -> BoardEntry {
        self.revision += 1;
        let entry = &mut self.entries[i];
        entry.revision = self.revision;
        entry.changed_by = who.to_string();
        entry.clone()
    }

    /// A task without an owner: open again, or failed after too many claims.
    fn give_back(&mut self, i: usize, who: &str) -> BoardEntry {
        let entry = &mut self.entries[i];
        entry.owner = None;
        entry.status = if entry.claims >= MAX_CLAIMS {
            EntryStatus::Failed
        } else {
            EntryStatus::Open
        };
        self.touch(i, who)
    }

    fn give_back_where(&mut self, taken_by: impl Fn(&str) -> bool) -> Vec<BoardEntry> {
        (0..self.entries.len())
            .filter(|&i| {
                self.entries[i].status == EntryStatus::Taken
                    && self.entries[i].owner.as_deref().is_some_and(&taken_by)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|i| self.give_back(i, ""))
            .collect()
    }

    fn count(&self, status: &[EntryStatus]) -> usize {
        self.entries
            .iter()
            .filter(|e| e.kind == EntryKind::Task && status.contains(&e.status))
            .count()
    }
}

/// The board of one swarm. Every operation is atomic; errors are texts for
/// the model.
#[derive(Default)]
pub struct Board {
    state: Mutex<State>,
}

fn checked(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("the text is empty".to_string());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "the text is longer than {MAX_TEXT_CHARS} characters — post a summary"
        ));
    }
    Ok(text.to_string())
}

impl Board {
    pub fn add(&self, author: &str, kind: EntryKind, text: &str) -> Result<BoardEntry, String> {
        let text = checked(text)?;
        let mut state = self.state.lock().unwrap();
        if state.entries.len() >= MAX_ENTRIES {
            return Err(format!("the board is full ({MAX_ENTRIES} entries)"));
        }
        let i = state.entries.len();
        state.entries.push(BoardEntry {
            id: format!("b-{}", i + 1),
            kind,
            author: author.to_string(),
            text,
            status: EntryStatus::Open,
            owner: None,
            result: None,
            changed_by: String::new(),
            claims: 0,
            revision: 0,
        });
        if kind == EntryKind::Task {
            state.progress += 1;
        }
        Ok(state.touch(i, author))
    }

    /// Takes the open task `id`, or the oldest open one.
    pub fn claim(&self, who: &str, id: Option<&str>) -> Result<BoardEntry, String> {
        let mut state = self.state.lock().unwrap();
        let open = |e: &BoardEntry| e.kind == EntryKind::Task && e.status == EntryStatus::Open;
        let i = match id {
            Some(id) => {
                let i = position(&state, id)?;
                if !open(&state.entries[i]) {
                    return Err(format!("'{id}' is not an open task"));
                }
                i
            }
            None => state
                .entries
                .iter()
                .position(open)
                .ok_or("there is no open task")?,
        };
        let entry = &mut state.entries[i];
        entry.status = EntryStatus::Taken;
        entry.owner = Some(who.to_string());
        entry.claims += 1;
        state.progress += 1;
        Ok(state.touch(i, who))
    }

    /// Closes an entry (`done`) or gives a task back. A task belongs to its
    /// owner, an open one to its author; a question anyone may answer.
    pub fn update(
        &self,
        who: &str,
        id: &str,
        done: bool,
        result: Option<&str>,
    ) -> Result<BoardEntry, String> {
        let result = result.map(checked).transpose()?;
        let mut state = self.state.lock().unwrap();
        let i = position(&state, id)?;
        let entry = &mut state.entries[i];
        let allowed = match (entry.kind, entry.status) {
            (EntryKind::Task, EntryStatus::Taken) => entry.owner.as_deref() == Some(who),
            (EntryKind::Task, EntryStatus::Open) => done && entry.author == who,
            (EntryKind::Question, EntryStatus::Open) => done,
            _ => false,
        };
        if !allowed {
            return Err(format!(
                "you cannot change '{id}' this way: claim a task before you finish it, and only \
                 its owner may finish it or give it back"
            ));
        }
        if result.is_some() {
            entry.result = result;
        }
        if !done {
            return Ok(state.give_back(i, who));
        }
        entry.status = EntryStatus::Done;
        state.progress += 1;
        Ok(state.touch(i, who))
    }

    /// Gives back what `who` still holds, e.g. after a failed turn.
    pub(crate) fn release(&self, who: &str) -> Vec<BoardEntry> {
        self.state.lock().unwrap().give_back_where(|o| o == who)
    }

    /// Gives back every taken task: for when no member works any more.
    pub(crate) fn release_all(&self) -> Vec<BoardEntry> {
        self.state.lock().unwrap().give_back_where(|_| true)
    }

    /// Marks the open tasks as failed: for when no member takes them.
    pub(crate) fn fail_open(&self) -> Vec<BoardEntry> {
        let mut state = self.state.lock().unwrap();
        (0..state.entries.len())
            .filter_map(|i| {
                let entry = &mut state.entries[i];
                if entry.kind != EntryKind::Task || entry.status != EntryStatus::Open {
                    return None;
                }
                entry.status = EntryStatus::Failed;
                Some(state.touch(i, ""))
            })
            .collect()
    }

    pub fn entries(&self) -> Vec<BoardEntry> {
        self.state.lock().unwrap().entries.clone()
    }

    pub(crate) fn open_tasks(&self) -> usize {
        self.state.lock().unwrap().count(&[EntryStatus::Open])
    }

    pub(crate) fn unfinished_tasks(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .count(&[EntryStatus::Open, EntryStatus::Taken])
    }

    /// Grows with every new, taken or finished task. Bounded, because entries
    /// and claims are: waking members only after progress therefore ends.
    pub(crate) fn progress(&self) -> u64 {
        self.state.lock().unwrap().progress
    }

    /// What others changed after revision `since`, and the current revision.
    pub(crate) fn changes(&self, who: &str, since: u64) -> (Vec<BoardEntry>, u64) {
        let state = self.state.lock().unwrap();
        let changed = state
            .entries
            .iter()
            .filter(|e| e.revision > since && e.changed_by != who)
            .cloned()
            .collect();
        (changed, state.revision)
    }
}

fn position(state: &State, id: &str) -> Result<usize, String> {
    state
        .entries
        .iter()
        .position(|e| e.id == id.trim())
        .ok_or_else(|| format!("there is no entry '{id}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_is_claimed_once_even_by_many_members_at_once() {
        let board = Board::default();
        for i in 0..20 {
            board
                .add("lead", EntryKind::Task, &format!("task {i}"))
                .unwrap();
        }
        let claimed: Vec<String> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|w| {
                    let board = &board;
                    scope.spawn(move || {
                        std::iter::from_fn(|| board.claim(&format!("w{w}"), None).ok())
                            .map(|e| e.id)
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        let unique: std::collections::HashSet<_> = claimed.iter().collect();
        assert_eq!((claimed.len(), unique.len()), (20, 20));
    }

    #[test]
    fn concurrent_posts_lose_nothing() {
        let board = Board::default();
        std::thread::scope(|scope| {
            for w in 0..4 {
                let board = &board;
                scope.spawn(move || {
                    for i in 0..25 {
                        board
                            .add(&format!("w{w}"), EntryKind::Finding, &format!("{w}/{i}"))
                            .unwrap();
                    }
                });
            }
        });
        let texts: std::collections::HashSet<_> =
            board.entries().into_iter().map(|e| e.text).collect();
        assert_eq!(texts.len(), 100);
    }

    #[test]
    fn a_task_given_back_too_often_fails() {
        let board = Board::default();
        board.add("lead", EntryKind::Task, "impossible").unwrap();
        for _ in 1..MAX_CLAIMS {
            board.claim("w", None).unwrap();
            assert_eq!(board.release("w")[0].status, EntryStatus::Open);
        }
        board.claim("w", None).unwrap();
        assert_eq!(board.release("w")[0].status, EntryStatus::Failed);
        assert!(board.claim("w", None).is_err());
    }

    #[test]
    fn only_the_owner_finishes_a_task_but_anyone_answers_a_question() {
        let board = Board::default();
        board.add("lead", EntryKind::Task, "build").unwrap();
        board.add("lead", EntryKind::Question, "why?").unwrap();
        board.claim("w", Some("b-1")).unwrap();
        assert!(board.update("other", "b-1", true, Some("done")).is_err());
        assert!(board.update("w", "b-1", true, Some("done")).is_ok());
        let answered = board.update("other", "b-2", true, Some("because")).unwrap();
        assert_eq!(answered.result.as_deref(), Some("because"));
    }

    #[test]
    fn limits_are_errors_for_the_model() {
        let board = Board::default();
        assert!(board
            .add("a", EntryKind::Finding, &"x".repeat(MAX_TEXT_CHARS + 1))
            .is_err());
        for i in 0..MAX_ENTRIES {
            board.add("a", EntryKind::Finding, &i.to_string()).unwrap();
        }
        assert!(board.add("a", EntryKind::Finding, "one more").is_err());
    }
}
