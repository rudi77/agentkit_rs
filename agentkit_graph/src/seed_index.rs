//! Inverted index for seed selection: from a word to the entities that use it.
//!
//! Part of every [`crate::GraphIndex`] snapshot and updated with it, so a
//! query touches only the entities that share a word with the question. The
//! scores are the ones a scan over all entities would give;
//! `tests/seed_index.rs` compares both.
//!
//! Every posting sits behind its own `Arc`. A commit that changes the text of
//! an entity copies the word tables plus the postings of its changed words,
//! not all postings.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::model::GraphEntity;
use crate::retrieval::{token_set, TokenSet};

/// Word -> ascending positions in `GraphIndex::entities`.
type Postings = HashMap<Arc<str>, Arc<Vec<u32>>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct SeedIndex {
    exact: Postings,
    stems: Postings,
    /// First word of each alias. An alias can only occur in a question that
    /// contains this word. The word tables above cannot stand in for it: they
    /// normalize an alias a second time, which splits a few of them
    /// differently (`İ` lowercases to `i` plus a combining dot).
    alias_starts: Postings,
}

/// What a question and one entity have in common.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SeedHit {
    pub exact: u32,
    pub stems: u32,
    /// The whole alias occurs in the question.
    pub alias: bool,
}

/// The words under which one entity is found.
#[derive(Default)]
struct Terms {
    text: TokenSet,
    alias_starts: HashSet<String>,
}

impl Terms {
    fn of(entity: &GraphEntity) -> Self {
        let mut text = format!("{} {}", entity.canonical_name, entity.entity_type);
        for part in entity.aliases.iter().chain(&entity.description) {
            text.push(' ');
            text.push_str(part);
        }
        let alias_starts = entity
            .aliases
            .iter()
            .filter_map(|alias| alias.split(' ').next())
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect();
        Terms {
            text: token_set(&text),
            alias_starts,
        }
    }
}

/// Whether a changed entity needs new postings at all. Most updates only touch
/// revisions or the scope, and those keep sharing the tables.
pub(crate) fn same_text(a: &GraphEntity, b: &GraphEntity) -> bool {
    a.canonical_name == b.canonical_name
        && a.entity_type == b.entity_type
        && a.aliases == b.aliases
        && a.description == b.description
}

impl SeedIndex {
    /// Replaces the postings of the entity at `pos`; `old` is `None` for a new one.
    pub(crate) fn update(&mut self, pos: usize, old: Option<&GraphEntity>, new: &GraphEntity) {
        let pos = u32::try_from(pos).expect("fewer than 2^32 entities");
        let old = old.map(Terms::of).unwrap_or_default();
        let new = Terms::of(new);
        replace(&mut self.exact, pos, &old.text.exact, &new.text.exact);
        replace(&mut self.stems, pos, &old.text.stems, &new.text.stems);
        replace(
            &mut self.alias_starts,
            pos,
            &old.alias_starts,
            &new.alias_starts,
        );
    }

    /// Overlap of `question` with every entity, by position. `needle` is the
    /// normalized question with a space at both ends, so that an alias only
    /// matches whole words.
    pub(crate) fn hits(
        &self,
        entities: &[Arc<GraphEntity>],
        question: &TokenSet,
        needle: &str,
    ) -> Vec<SeedHit> {
        let mut hits = vec![SeedHit::default(); entities.len()];
        for pos in positions(&self.exact, &question.exact) {
            hits[pos].exact += 1;
        }
        for pos in positions(&self.stems, &question.stems) {
            hits[pos].stems += 1;
        }
        for pos in positions(&self.alias_starts, &question.exact) {
            hits[pos].alias = hits[pos].alias
                || entities[pos]
                    .aliases
                    .iter()
                    .any(|alias| !alias.is_empty() && needle.contains(&format!(" {alias} ")));
        }
        hits
    }
}

fn positions<'a>(
    postings: &'a Postings,
    words: &'a HashSet<String>,
) -> impl Iterator<Item = usize> + 'a {
    words
        .iter()
        .filter_map(|word| postings.get(word.as_str()))
        .flat_map(|list| list.iter().map(|pos| *pos as usize))
}

fn replace(postings: &mut Postings, pos: u32, old: &HashSet<String>, new: &HashSet<String>) {
    for word in old.difference(new) {
        if let Some(list) = postings.get_mut(word.as_str()) {
            let list = Arc::make_mut(list);
            if let Ok(at) = list.binary_search(&pos) {
                list.remove(at);
            }
            if list.is_empty() {
                postings.remove(word.as_str());
            }
        }
    }
    for word in new.difference(old) {
        match postings.get_mut(word.as_str()) {
            Some(list) => {
                let list = Arc::make_mut(list);
                if let Err(at) = list.binary_search(&pos) {
                    list.insert(at, pos);
                }
            }
            None => {
                postings.insert(word.as_str().into(), Arc::new(vec![pos]));
            }
        }
    }
}
