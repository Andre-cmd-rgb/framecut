//! Undo and redo inside one text field, apart from the project's.
//!
//! A step holds only what changed, not the whole text. Typing groups into words (with the
//! space after each) and a run of Backspace or Delete into one step; a paste, a cut, and what
//! an input method composed are steps of their own. Moving the caret ends a group.

use std::collections::VecDeque;
use std::ops::Range;

/// Steps kept at most, undone ones included. The oldest go first.
const MAX_STEPS: usize = 200;
/// Text kept at most over all steps, in bytes. The newest step stays whatever its size; the
/// field's own length bounds it.
const MAX_BYTES: usize = 256 * 1024;

/// The selection, and which end of it the caret is at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub range: Range<usize>,
    pub reversed: bool,
}

/// How a change was made, which decides what it groups with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One typed character.
    Typed,
    /// One character removed with Backspace or Delete.
    Erased,
    /// Anything else: a paste, a cut, a composed word.
    Whole,
}

/// `removed` at byte `at` became `inserted`.
#[derive(Debug, Clone)]
pub struct Step {
    pub at: usize,
    pub removed: String,
    pub inserted: String,
    pub before: Selection,
    pub after: Selection,
    pub kind: Kind,
}

impl Step {
    /// The step from `old` to `new`, without what both start and end with. `None` when they
    /// are the same.
    pub fn between(old: &str, new: &str, before: Selection, after: Selection) -> Option<Step> {
        if old == new {
            return None;
        }
        let start: usize = old
            .chars()
            .zip(new.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        let end: usize = old[start..]
            .chars()
            .rev()
            .zip(new[start..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        Some(Step {
            at: start,
            removed: old[start..old.len() - end].to_string(),
            inserted: new[start..new.len() - end].to_string(),
            before,
            after,
            kind: Kind::Whole,
        })
    }

    fn bytes(&self) -> usize {
        self.removed.len() + self.inserted.len()
    }

    /// Takes `next` into this step when both belong to one run of typing or erasing; gives it
    /// back otherwise.
    fn merge(&mut self, next: Step) -> Option<Step> {
        match (self.kind, next.kind) {
            (Kind::Typed, Kind::Typed)
                if next.removed.is_empty()
                    && next.at == self.at + self.inserted.len()
                    && !starts_word(&self.inserted, &next.inserted) =>
            {
                self.inserted.push_str(&next.inserted);
            }
            // Backspace, then Delete.
            (Kind::Erased, Kind::Erased) if next.at + next.removed.len() == self.at => {
                self.at = next.at;
                self.removed.insert_str(0, &next.removed);
            }
            (Kind::Erased, Kind::Erased) if next.at == self.at => {
                self.removed.push_str(&next.removed);
            }
            _ => return Some(next),
        }
        self.after = next.after;
        None
    }
}

/// Whether `next` starts a word after the space `typed` ends with.
fn starts_word(typed: &str, next: &str) -> bool {
    typed.ends_with(char::is_whitespace) && !next.starts_with(char::is_whitespace)
}

#[derive(Debug, Clone, Default)]
pub struct TextHistory {
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    /// The next character may join the newest step.
    open: bool,
}

impl TextHistory {
    pub fn record(&mut self, step: Step) {
        if step.removed == step.inserted {
            return;
        }
        self.redo.clear();
        let step = match self.undo.back_mut().filter(|_| self.open) {
            Some(last) => last.merge(step),
            None => Some(step),
        };
        self.undo.extend(step);
        self.open = true;
        let mut bytes: usize = self.undo.iter().map(Step::bytes).sum();
        while self.undo.len() > 1 && (self.undo.len() > MAX_STEPS || bytes > MAX_BYTES) {
            bytes -= self.undo.pop_front().map_or(0, |s| s.bytes());
        }
    }

    /// The next change starts a step of its own.
    pub fn seal(&mut self) {
        self.open = false;
    }

    /// The step to take back, which stays here to be redone.
    pub fn undo(&mut self) -> Option<&Step> {
        self.seal();
        self.redo.push(self.undo.pop_back()?);
        self.redo.last()
    }

    pub fn redo(&mut self) -> Option<&Step> {
        self.seal();
        self.undo.push_back(self.redo.pop()?);
        self.undo.back()
    }

    pub fn clear(&mut self) {
        *self = TextHistory::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caret(at: usize) -> Selection {
        Selection {
            range: at..at,
            reversed: false,
        }
    }

    fn whole(at: usize, inserted: String) -> Step {
        let after = caret(at + inserted.len());
        Step {
            at,
            removed: String::new(),
            inserted,
            before: caret(at),
            after,
            kind: Kind::Whole,
        }
    }

    #[test]
    fn memory_is_bounded_and_the_newest_step_stays() {
        let mut h = TextHistory::default();
        for i in 0..MAX_STEPS + 50 {
            h.record(whole(i, "x".into()));
        }
        assert_eq!(h.undo.len(), MAX_STEPS);
        assert_eq!(h.undo.front().map(|s| s.at), Some(50), "the oldest went");

        for i in 0..5 {
            h.record(whole(i, "y".repeat(MAX_BYTES / 2)));
        }
        assert_eq!(h.undo.len(), 2);
        h.record(whole(0, "z".repeat(MAX_BYTES * 2)));
        assert_eq!(h.undo.len(), 1);
        assert!(h.undo().is_some());
        assert_eq!((h.undo.len(), h.redo.len()), (0, 1));
    }

    #[test]
    fn a_step_between_two_texts_holds_only_the_difference() {
        let s = Step::between("Tag in Kyoto", "Tag 日 Kyoto", caret(6), caret(7)).unwrap();
        assert_eq!((s.at, &*s.removed, &*s.inserted), (4, "in", "日"));
        // A repeated letter is not counted from both ends.
        let s = Step::between("aa", "aaa", caret(2), caret(3)).unwrap();
        assert_eq!((s.at, &*s.removed, &*s.inserted), (2, "", "a"));
        assert!(Step::between("same", "same", caret(0), caret(4)).is_none());
    }
}
