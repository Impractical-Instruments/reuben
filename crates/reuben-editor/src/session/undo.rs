//! The editor's undo and redo stacks: each entry is one write the editor made, named by the file it
//! went to and the content hashes on either side of it, with each other file the same write
//! changed beside it. No document text is held here; the texts behind the hashes stay in the engine
//! server's history.

use reuben_api::authoring::{RestoreBeside, RestoreInstrument, WrittenBeside};

/// One write the editor made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// The document written, as the session's tree spells it.
    pub source: String,
    pub before: String,
    pub after: String,
    /// The other files the write changed, as the server named them, which the step puts back with
    /// `source`.
    pub beside: Vec<WrittenBeside>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
}

impl Step {
    /// The restore that carries this step's files across it in `direction`: each guarded by the
    /// hash it holds on this side, so a write made since by anyone else is not overwritten.
    pub fn restore(&self, direction: Direction) -> RestoreInstrument {
        let (to, expect) = match direction {
            Direction::Undo => (&self.before, &self.after),
            Direction::Redo => (&self.after, &self.before),
        };
        RestoreInstrument {
            source: self.source.clone(),
            to: to.clone(),
            expect: expect.clone(),
            beside: (self.beside.iter())
                .map(|other| {
                    let (to, expect) = match direction {
                        Direction::Undo => (&other.before, &other.after),
                        Direction::Redo => (&other.after, &other.before),
                    };
                    RestoreBeside {
                        source: other.source.clone(),
                        to: to.clone(),
                        expect: expect.clone(),
                    }
                })
                .collect(),
        }
    }

    /// The hash the file must hold for [`restore`](Self::restore) in `direction` to land.
    pub fn expect(&self, direction: Direction) -> &str {
        match direction {
            Direction::Undo => &self.after,
            Direction::Redo => &self.before,
        }
    }
}

/// The undo and redo stacks, newest last, and what the last undo or redo had to say.
#[derive(Debug, Default)]
pub struct Undo {
    undo: Vec<Step>,
    redo: Vec<Step>,
    note: Option<String>,
}

impl Undo {
    /// Take in a write the editor made. A new write is a new branch: what was undone before it
    /// can no longer be redone. A write that left the file as it was is no step.
    pub fn record(&mut self, step: Step) {
        if step.before == step.after {
            return;
        }
        self.undo.push(step);
        self.redo.clear();
        self.note = None;
    }

    /// Make the newest step and the one under it one step, when both wrote the same file and the
    /// newest started at `at`, the hash the one under it ended at: a single undo then puts back
    /// what both changed. Returns whether they were joined.
    pub fn join(&mut self, at: &str) -> bool {
        let [.., under, newest] = self.undo.as_slice() else {
            return false;
        };
        if newest.source != under.source || newest.before != at || under.after != at {
            return false;
        }
        let newest = self.undo.pop().expect("matched above");
        let under = self.undo.last_mut().expect("matched above");
        under.after = newest.after;
        crate::edit::follow_beside(&mut under.beside, &newest.beside);
        true
    }

    /// The step an undo or redo would take next.
    pub fn next(&self, direction: Direction) -> Option<&Step> {
        self.stack(direction).last()
    }

    /// The next step in `direction` landed: it moves to the other stack.
    pub fn crossed(&mut self, direction: Direction) {
        if let Some(step) = self.stack_mut(direction).pop() {
            let other = match direction {
                Direction::Undo => Direction::Redo,
                Direction::Redo => Direction::Undo,
            };
            self.stack_mut(other).push(step);
        }
    }

    /// Drop the next step in `direction` and every step behind it, which can only be reached
    /// through it. Returns how many were dropped.
    pub fn forget(&mut self, direction: Direction) -> usize {
        let stack = self.stack_mut(direction);
        let dropped = stack.len();
        stack.clear();
        dropped
    }

    /// What the last undo or redo said, until the next one or a new write.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    pub fn set_note(&mut self, note: Option<String>) {
        self.note = note;
    }

    fn stack(&self, direction: Direction) -> &Vec<Step> {
        match direction {
            Direction::Undo => &self.undo,
            Direction::Redo => &self.redo,
        }
    }

    fn stack_mut(&mut self, direction: Direction) -> &mut Vec<Step> {
        match direction {
            Direction::Undo => &mut self.undo,
            Direction::Redo => &mut self.redo,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(source: &str, before: &str, after: &str) -> Step {
        Step {
            source: source.to_string(),
            before: before.to_string(),
            after: after.to_string(),
            beside: Vec::new(),
        }
    }

    fn entries(undo: &Undo, direction: Direction) -> Vec<(&str, &str)> {
        undo.stack(direction)
            .iter()
            .map(|s| (s.source.as_str(), s.after.as_str()))
            .collect()
    }

    #[test]
    fn two_steps_meeting_at_a_hash_join_into_one_from_the_first_before_to_the_last_after() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "h0", "h1"));
        undo.record(step("a.json", "h1", "h2"));
        assert!(undo.join("h1"));
        let joined = undo.next(Direction::Undo).expect("one step");
        assert_eq!(
            (joined.before.as_str(), joined.after.as_str()),
            ("h0", "h2")
        );
        assert_eq!(entries(&undo, Direction::Undo), [("a.json", "h2")]);
    }

    #[test]
    fn steps_that_do_not_meet_at_the_hash_named_are_left_apart() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "h0", "h1"));
        undo.record(step("a.json", "h1", "h2"));
        assert!(!undo.join("h0"));
        undo.record(step("b.json", "h2", "h3"));
        assert!(!undo.join("h2"));
        assert_eq!(undo.stack(Direction::Undo).len(), 3);
    }

    #[test]
    fn undo_restores_to_before_guarded_by_after_and_redo_the_reverse() {
        let s = step("a.json", "h0", "h1");
        let undo = s.restore(Direction::Undo);
        assert_eq!((undo.to.as_str(), undo.expect.as_str()), ("h0", "h1"));
        assert_eq!(s.expect(Direction::Undo), "h1");
        let redo = s.restore(Direction::Redo);
        assert_eq!((redo.to.as_str(), redo.expect.as_str()), ("h1", "h0"));
        assert_eq!(s.expect(Direction::Redo), "h0");
        assert_eq!(redo.source, "a.json");
    }

    #[test]
    fn a_step_restores_each_file_beside_its_own_the_same_way() {
        let mut s = step("a.json", "h0", "h1");
        s.beside.push(WrittenBeside {
            source: "surfaces/a.json".to_string(),
            before: "s0".to_string(),
            after: "s1".to_string(),
        });
        let beside = |direction| s.restore(direction).beside;
        let restore = |to: &str, expect: &str| RestoreBeside {
            source: "surfaces/a.json".to_string(),
            to: to.to_string(),
            expect: expect.to_string(),
        };
        assert_eq!(beside(Direction::Undo), [restore("s0", "s1")]);
        assert_eq!(beside(Direction::Redo), [restore("s1", "s0")]);
    }

    #[test]
    fn steps_cross_between_the_stacks_newest_first() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "a0", "a1"));
        undo.record(step("b.json", "b0", "b1"));
        assert_eq!(
            undo.next(Direction::Undo),
            Some(&step("b.json", "b0", "b1"))
        );
        assert_eq!(undo.next(Direction::Redo), None);

        undo.crossed(Direction::Undo);
        assert_eq!(
            undo.next(Direction::Undo),
            Some(&step("a.json", "a0", "a1"))
        );
        assert_eq!(
            undo.next(Direction::Redo),
            Some(&step("b.json", "b0", "b1"))
        );

        undo.crossed(Direction::Redo);
        assert_eq!(
            entries(&undo, Direction::Undo),
            [("a.json", "a1"), ("b.json", "b1")]
        );
        assert!(entries(&undo, Direction::Redo).is_empty());
    }

    #[test]
    fn a_new_write_clears_the_redo_stack_and_the_note() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "a0", "a1"));
        undo.crossed(Direction::Undo);
        undo.set_note(Some("said".to_string()));
        undo.record(step("a.json", "a0", "a2"));
        assert_eq!(undo.next(Direction::Redo), None);
        assert_eq!(undo.note(), None);
        assert_eq!(entries(&undo, Direction::Undo), [("a.json", "a2")]);
    }

    #[test]
    fn a_write_that_changed_nothing_is_no_step_and_leaves_redo_alone() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "a0", "a1"));
        undo.crossed(Direction::Undo);
        undo.record(step("a.json", "a0", "a0"));
        assert_eq!(undo.next(Direction::Undo), None);
        assert!(undo.next(Direction::Redo).is_some());
    }

    #[test]
    fn forgetting_a_step_drops_it_and_everything_behind_it_on_that_stack_only() {
        let mut undo = Undo::default();
        undo.record(step("a.json", "a0", "a1"));
        undo.record(step("b.json", "b0", "b1"));
        undo.record(step("a.json", "a1", "a2"));
        undo.crossed(Direction::Undo);
        assert_eq!(undo.forget(Direction::Undo), 2);
        assert_eq!(undo.next(Direction::Undo), None);
        assert!(undo.next(Direction::Redo).is_some());
    }
}
