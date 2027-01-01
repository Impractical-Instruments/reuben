//! Hot reload: whether an instrument's files changed, and have been left alone long enough to read.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::files::Files;

/// How long the files must stay as they are before they are read again: one save may be several
/// writes, and several files.
const QUIET: Duration = Duration::from_millis(150);

/// The coarsest stamp a host is expected to have. A sample saved twice within it may keep the stamp
/// of the first save.
const COARSEST_STAMP: Duration = Duration::from_secs(1);

pub struct Watch {
    files: Files,
    /// Each file followed and its [state](Files::state) at the last look.
    seen: BTreeMap<String, Option<u64>>,
    /// When to read the files, if nothing changes until then.
    due: Option<Instant>,
    /// When to read them once more, for a sample whose stamp may hide a second save.
    again: Option<Instant>,
}

impl Watch {
    pub fn new(files: Files) -> Self {
        Self {
            files,
            seen: BTreeMap::new(),
            due: None,
            again: None,
        }
    }

    /// Look at the `watched` files, and answer whether to load the instrument again.
    ///
    /// A file not followed before counts as changed: it may have been saved since the load that
    /// asked for it read it.
    pub fn look(&mut self, watched: BTreeSet<String>, now: Instant) -> bool {
        let states: BTreeMap<_, _> = (watched.into_iter())
            .map(|file| {
                let state = self.files.state(&file);
                (file, state)
            })
            .collect();
        for (file, state) in &states {
            if self.seen.get(file) != Some(state) {
                self.due = Some(now + QUIET);
                if Files::is_stamped(file) {
                    self.again = Some(now + COARSEST_STAMP + QUIET);
                }
            }
        }
        self.seen = states;
        self.due.or(self.again).is_some_and(|due| now >= due)
    }

    /// The load that [`look`](Self::look) answered for at `now` was made.
    pub fn loaded(&mut self, now: Instant) {
        self.due = None;
        self.again = self.again.filter(|again| now < *again);
    }
}
