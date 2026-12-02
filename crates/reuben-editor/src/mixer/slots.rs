//! The slot windows: each open slot's controls in a window of its own, following its slot as
//! slots move and closing when it goes.
//!
//! Nothing says where a slot went: each time the strips are drawn from a changed document, the
//! windows infer it from the slots before and after.

use std::collections::BTreeMap;

use crate::controls::StoredPanel;
use crate::inspector::SlotEdit;

/// Every slot window open, and what they follow their slots by.
#[derive(Default)]
pub(super) struct SlotWindows {
    pub(super) open: Vec<SlotWindow>,
    /// The key the next window opened takes.
    next: u64,
    /// Each channel's slots, as the patch each plays, when last followed.
    seen: BTreeMap<String, Vec<String>>,
    /// The content hash of the document last followed.
    hash: String,
    /// The server's name for the mixer the windows are of.
    top: String,
    /// The last slot edit asked of a channel: where its slots go when it lands, which the patches
    /// alone cannot say for two slots playing the same one.
    asked: Option<(String, SlotEdit)>,
}

/// One slot's window.
pub(super) struct SlotWindow {
    /// Which window this is for as long as it is open, wherever its slot moves.
    pub(super) key: u64,
    pub(super) channel: String,
    pub(super) index: usize,
    pub(super) patch: String,
    /// The server's name for the instrument the slot plays.
    pub(super) source: String,
    pub(super) panel: Result<StoredPanel, String>,
    /// Why the panel could not be read again: the one shown is the last that was.
    pub(super) unread: Option<String>,
    /// Asked for again: raised above the others on the next frame.
    pub(super) front: bool,
}

impl SlotWindow {
    pub(super) fn title(&self) -> String {
        format!("{} · s{} · {}", self.channel, self.index, self.patch)
    }
}

impl SlotWindows {
    /// Open the window of slot `index` of `channel`, playing `patch` from `source`, its panel read
    /// by `load`; or, when it is open, raise it.
    pub(super) fn open(
        &mut self,
        channel: &str,
        index: usize,
        patch: &str,
        source: &str,
        load: impl FnOnce(&str) -> Result<StoredPanel, String>,
    ) {
        if let Some(window) =
            (self.open.iter_mut()).find(|w| w.channel == channel && w.index == index)
        {
            window.front = true;
            return;
        }
        self.open.push(SlotWindow {
            key: self.next,
            channel: channel.to_string(),
            index,
            patch: patch.to_string(),
            source: source.to_string(),
            panel: load(source),
            unread: None,
            front: true,
        });
        self.next += 1;
    }

    pub(super) fn close(&mut self, key: u64) {
        self.open.retain(|w| w.key != key);
    }

    /// Take the mixer read now to be `top`: windows of another mixer read before it are closed.
    pub(super) fn mixer(&mut self, top: &str) {
        if self.top != top {
            *self = SlotWindows {
                top: top.to_string(),
                ..SlotWindows::default()
            };
        }
    }

    /// Point each window at the instrument `source` says its slot plays now in the document whose
    /// content hash is `read`, and read its panel again through `load` when that changed, or every
    /// window's when `reread`. A read that fails keeps the last panel read, shown with why.
    ///
    /// A window's slot index is of the document last [`follow`](Self::follow)ed: in any other, or
    /// with no document read, it may name another slot, so no source is taken from it.
    pub(super) fn reload(
        &mut self,
        read: Option<&str>,
        reread: bool,
        source: impl Fn(&str, usize) -> Option<String>,
        load: impl Fn(&str) -> Result<StoredPanel, String>,
    ) {
        let followed = read == Some(self.hash.as_str());
        for window in &mut self.open {
            let now = followed
                .then(|| source(&window.channel, window.index))
                .flatten();
            let moved = match now {
                Some(now) if now != window.source => {
                    window.source = now;
                    true
                }
                _ => false,
            };
            if !(reread || moved) {
                continue;
            }
            // The last panel read is of another instrument once the source moved.
            match (load(&window.source), &window.panel) {
                (Err(why), Ok(_)) if !moved => window.unread = Some(why),
                (read, _) => (window.panel, window.unread) = (read, None),
            }
        }
    }

    pub(super) fn asked(&mut self, channel: &str, edit: &SlotEdit) {
        self.asked = Some((channel.to_string(), edit.clone()));
    }

    /// The edit asked last did not land.
    pub(super) fn refused(&mut self) {
        self.asked = None;
    }

    /// Follow each channel's slots, as the patch each plays in the document whose content hash is
    /// `hash`, to where they are now: a window moves with its slot, and closes when its slot is
    /// removed or plays another patch, or its channel is gone. A document already followed changes
    /// nothing.
    pub(super) fn follow(&mut self, hash: &str, slots: BTreeMap<String, Vec<String>>) {
        if self.hash == hash {
            return;
        }
        let asked = self.asked.take();
        for window in &mut self.open {
            let new = slots.get(&window.channel);
            let old = self.seen.get(&window.channel);
            window.index = match (old, new) {
                (_, None) => usize::MAX,
                (None, Some(_)) => window.index,
                (Some(old), Some(new)) => {
                    let hint = (asked.as_ref())
                        .filter(|(channel, _)| *channel == window.channel)
                        .map(|(_, edit)| edit);
                    (remap(old, new, hint).get(window.index).copied().flatten())
                        .unwrap_or(usize::MAX)
                }
            };
        }
        self.open.retain(|w| {
            (slots.get(&w.channel)).is_some_and(|new| new.get(w.index) == Some(&w.patch))
        });
        self.hash = hash.to_string();
        self.seen = slots;
    }
}

/// Where each slot of `old` is in `new`, by its position in `old`: `None` for one removed or
/// replaced. `asked`, the edit last asked of the channel, is taken to be what happened when it
/// accounts for the change; otherwise the change is read as one slot removed, added or moved, and
/// failing that, each slot is kept where the same patch still plays at its position.
fn remap(old: &[String], new: &[String], asked: Option<&SlotEdit>) -> Vec<Option<usize>> {
    let explains = |edit: &SlotEdit| applied(edit, old).filter(|(after, _)| after == new);
    if let Some((_, map)) = asked.and_then(explains) {
        return map;
    }
    if old == new {
        return (0..old.len()).map(Some).collect();
    }
    let n = old.len();
    let removed = (0..n).map(SlotEdit::Remove);
    let added = (0..new.len()).map(|index| SlotEdit::Insert {
        index,
        patch: new[index].clone(),
    });
    let moved = (0..n).flat_map(|from| (0..n).map(move |to| SlotEdit::Move { from, to }));
    if let Some((_, map)) = removed.chain(added).chain(moved).find_map(|e| explains(&e)) {
        return map;
    }
    (0..n)
        .map(|i| (new.get(i) == Some(&old[i])).then_some(i))
        .collect()
}

/// `slots` once `edit` is made to them, and where each of them went; `None` when `edit` does not
/// fit them.
fn applied(edit: &SlotEdit, slots: &[String]) -> Option<(Vec<String>, Vec<Option<usize>>)> {
    let n = slots.len();
    let mut order: Vec<Option<usize>> = (0..n).map(Some).collect();
    match edit {
        SlotEdit::Insert { index, patch }
        | SlotEdit::AddProcessor {
            index, id: patch, ..
        } => {
            let mut after = slots.to_vec();
            (*index <= n).then(|| after.insert(*index, patch.clone()))?;
            order.insert(*index, None);
            return Some((after, positions(&order, n)));
        }
        SlotEdit::Replace { index, patch } => {
            let mut after = slots.to_vec();
            *after.get_mut(*index)? = patch.clone();
            let mut map: Vec<Option<usize>> = (0..n).map(Some).collect();
            map[*index] = None;
            return Some((after, map));
        }
        SlotEdit::Remove(index) => {
            (*index < n).then(|| order.remove(*index))?;
        }
        SlotEdit::Move { from, to } => {
            if *from >= n || *to >= n {
                return None;
            }
            let slot = order.remove(*from);
            order.insert(*to, slot);
        }
    }
    let after = order.iter().flatten().map(|i| slots[*i].clone()).collect();
    Some((after, positions(&order, n)))
}

/// Where each of `n` slots is in `order`, which lists them by their position before.
fn positions(order: &[Option<usize>], n: usize) -> Vec<Option<usize>> {
    let mut map = vec![None; n];
    for (at, slot) in order.iter().enumerate() {
        if let Some(slot) = slot {
            map[*slot] = Some(at);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(patches: &[&str]) -> Vec<String> {
        patches.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_move_is_followed_by_identity() {
        let old = slots(&["eq", "comp", "verb"]);
        let new = slots(&["comp", "verb", "eq"]);
        assert_eq!(remap(&old, &new, None), [Some(2), Some(0), Some(1)]);
    }

    #[test]
    fn a_removed_slot_has_nowhere_and_those_after_it_move_down() {
        let old = slots(&["eq", "comp", "verb"]);
        let new = slots(&["eq", "verb"]);
        assert_eq!(remap(&old, &new, None), [Some(0), None, Some(1)]);
    }

    #[test]
    fn an_added_slot_moves_those_after_it_up() {
        let old = slots(&["eq", "verb"]);
        let new = slots(&["eq", "comp", "verb"]);
        assert_eq!(remap(&old, &new, None), [Some(0), Some(2)]);
    }

    #[test]
    fn a_replaced_slot_has_nowhere() {
        let old = slots(&["eq", "comp", "verb"]);
        let new = slots(&["eq", "gate", "verb"]);
        assert_eq!(remap(&old, &new, None), [Some(0), None, Some(2)]);
    }

    #[test]
    fn the_edit_asked_tells_apart_two_slots_playing_the_same_patch() {
        let old = slots(&["eq", "comp", "eq"]);
        let new = slots(&["comp", "eq", "eq"]);
        let moved = SlotEdit::Move { from: 0, to: 2 };
        assert_eq!(remap(&old, &new, Some(&moved)), [Some(2), Some(0), Some(1)]);
        let moved = SlotEdit::Move { from: 0, to: 1 };
        assert_eq!(remap(&old, &new, Some(&moved)), [Some(1), Some(0), Some(2)]);
    }

    #[test]
    fn an_edit_asked_that_does_not_account_for_the_change_is_not_taken() {
        let old = slots(&["eq", "comp"]);
        let new = slots(&["comp"]);
        let moved = SlotEdit::Move { from: 0, to: 1 };
        assert_eq!(remap(&old, &new, Some(&moved)), [None, Some(0)]);
    }

    /// One window, on slot 0 of `/c0` playing `eq` from `p.json`, followed to document `h0`.
    fn followed() -> SlotWindows {
        let mut windows = SlotWindows::default();
        windows.mixer("/l/desk.json");
        windows.follow("h0", BTreeMap::from([("/c0".to_string(), slots(&["eq"]))]));
        windows.open("/c0", 0, "eq", "p.json", |_| Ok(StoredPanel::empty()));
        windows
    }

    #[test]
    fn no_source_is_taken_by_a_slot_index_of_a_document_not_followed() {
        let mut windows = followed();
        let other = |_: &str, _: usize| Some("q.json".to_string());
        let unread = |_: &str| -> Result<StoredPanel, String> { unreachable!("nothing to read") };
        windows.reload(Some("h1"), false, other, unread);
        windows.reload(None, false, other, unread);
        assert_eq!(windows.open[0].source, "p.json");
        windows.reload(Some("h0"), false, other, |_| Ok(StoredPanel::empty()));
        assert_eq!(windows.open[0].source, "q.json");
    }

    #[test]
    fn a_failed_read_keeps_the_last_panel_read_and_says_why() {
        let mut windows = followed();
        let same = |_: &str, _: usize| Some("p.json".to_string());
        windows.reload(Some("h0"), true, same, |_| {
            Err("the engine stalled".to_string())
        });
        assert!(windows.open[0].panel.is_ok(), "the last panel read is kept");
        assert_eq!(
            windows.open[0].unread.as_deref(),
            Some("the engine stalled")
        );
        windows.reload(Some("h0"), true, same, |_| Ok(StoredPanel::empty()));
        assert_eq!(windows.open[0].unread, None);

        let other = |_: &str, _: usize| Some("q.json".to_string());
        windows.reload(Some("h0"), false, other, |_| Err("gone".to_string()));
        assert_eq!(
            windows.open[0].panel.as_ref().err().map(String::as_str),
            Some("gone"),
            "a panel of the instrument the slot no longer plays is not kept"
        );
    }

    #[test]
    fn a_panel_is_read_again_only_when_asked_or_its_source_moved() {
        use std::cell::RefCell;

        let mut windows = followed();
        let reads = RefCell::new(Vec::new());
        let load = |source: &str| {
            reads.borrow_mut().push(source.to_string());
            Ok(StoredPanel::empty())
        };
        windows.reload(Some("h0"), false, |_, _| Some("p.json".to_string()), load);
        windows.reload(Some("h0"), false, |_, _| None, load);
        assert!(reads.borrow().is_empty(), "nothing changed");
        windows.reload(Some("h0"), true, |_, _| None, load);
        assert_eq!(*reads.borrow(), ["p.json"], "asked: its source is kept");
        windows.reload(Some("h0"), false, |_, _| Some("q.json".to_string()), load);
        assert_eq!(*reads.borrow(), ["p.json", "q.json"]);
        assert_eq!(windows.open[0].source, "q.json");
    }

    #[test]
    fn windows_of_another_mixer_close() {
        let mut windows = SlotWindows::default();
        windows.mixer("/l/desk.json");
        windows.open("/c0", 0, "eq", "p.json", |_| Ok(StoredPanel::empty()));
        windows.mixer("/l/desk.json");
        assert_eq!(windows.open.len(), 1);
        windows.mixer("/l/other.json");
        assert!(windows.open.is_empty());
    }

    fn window(windows: &mut SlotWindows, channel: &str, index: usize, patch: &str) {
        let missing = |_: &str| Err("not read".to_string());
        windows.open(channel, index, patch, "p.json", missing);
    }

    fn shown(windows: &SlotWindows) -> Vec<(String, usize)> {
        (windows.open.iter())
            .map(|w| (w.title(), w.key as usize))
            .collect()
    }

    #[test]
    fn windows_follow_their_slots_and_close_with_them() {
        let mut windows = SlotWindows::default();
        let channels = |c0: &[&str], c1: &[&str]| {
            BTreeMap::from([
                ("/c0".to_string(), slots(c0)),
                ("/c1".to_string(), slots(c1)),
            ])
        };
        windows.follow("h0", channels(&["eq", "comp", "verb"], &["gate"]));
        window(&mut windows, "/c0", 0, "eq");
        window(&mut windows, "/c0", 2, "verb");
        window(&mut windows, "/c1", 0, "gate");
        window(&mut windows, "/c0", 0, "eq");
        assert_eq!(
            windows.open.len(),
            3,
            "asked again, the window is raised, not doubled"
        );

        windows.follow("h1", channels(&["comp", "verb", "eq"], &["gate"]));
        assert_eq!(
            shown(&windows),
            [
                ("/c0 · s2 · eq".to_string(), 0),
                ("/c0 · s1 · verb".to_string(), 1),
                ("/c1 · s0 · gate".to_string(), 2)
            ]
        );

        windows.follow("h2", channels(&["comp", "eq"], &["gate"]));
        assert_eq!(
            shown(&windows),
            [
                ("/c0 · s1 · eq".to_string(), 0),
                ("/c1 · s0 · gate".to_string(), 2)
            ],
            "the removed slot's window closes"
        );

        windows.follow("h3", channels(&["comp", "eq"], &["limiter"]));
        assert_eq!(
            shown(&windows),
            [("/c0 · s1 · eq".to_string(), 0)],
            "replaced"
        );

        windows.follow("h4", BTreeMap::new());
        assert!(windows.open.is_empty(), "the channel is gone");
    }

    #[test]
    fn an_edit_asked_is_followed_once_when_the_document_changes() {
        let mut windows = SlotWindows::default();
        let c0 = |patches: &[&str]| BTreeMap::from([("/c0".to_string(), slots(patches))]);
        windows.follow("h0", c0(&["eq", "eq"]));
        window(&mut windows, "/c0", 0, "eq");
        windows.asked("/c0", &SlotEdit::Move { from: 0, to: 1 });
        windows.follow("h0", c0(&["eq", "eq"]));
        assert_eq!(windows.open[0].index, 0, "not landed yet");
        // Before and after a swap of two slots playing the same patch read alike; the edit asked
        // says which way they went.
        windows.follow("h1", c0(&["eq", "eq"]));
        assert_eq!(windows.open[0].index, 1);
        windows.follow("h2", c0(&["eq", "eq"]));
        assert_eq!(windows.open[0].index, 1, "taken once");
    }
}
