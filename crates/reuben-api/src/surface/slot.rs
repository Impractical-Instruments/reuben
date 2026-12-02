//! A surface control bound to an input of a mixer channel's slot processor, rather than to one of
//! the instrument's own interface inputs: its `bind` is the slot input's address,
//! `/<channel>/s<i>/<input>`. An interface input's name never starts with `/`, so the two never
//! collide.
//!
//! A slot's address follows its position in the channel, so an edit that moves, removes or
//! replaces a slot moves the binds on it too: [`rebind`] says how.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::authoring::{Boundary, PortInfo};
use crate::surface::screen::check_screen_control;
use crate::surface::SurfaceDoc;

/// The `bind` of input `input` of the processor in slot `index` of the channel at `channel`.
pub fn slot_bind(channel: &str, index: usize, input: &str) -> String {
    format!("{channel}/s{index}/{input}")
}

/// The channel address, slot index and input name a slot bind names, or `None` when `bind` is not
/// one. The index is read only as [`slot_bind`] writes it, with no leading zero.
pub fn split_slot_bind(bind: &str) -> Option<(&str, usize, &str)> {
    let (slot, input) = bind.rsplit_once('/')?;
    let (channel, index) = slot.rsplit_once("/s")?;
    let parsed: usize = index.parse().ok()?;
    let canonical = parsed.to_string() == index;
    let named = channel.len() > 1 && channel.starts_with('/') && !input.is_empty();
    (canonical && named).then_some((channel, parsed, input))
}

/// The OSC address a control bound to `bind` sends to: an interface input's `/<name>/in`, or a
/// slot input's `/<channel>/s<i>/<input>/in`.
pub fn input_address(bind: &str) -> String {
    match bind.starts_with('/') {
        true => format!("{bind}/in"),
        false => format!("/{bind}/in"),
    }
}

/// The input `bind` names in `boundary`: an interface input by its name, or a mixer channel slot's
/// input by its address. `Err` says why it names none, as the clause that follows the bind in a
/// reader's message.
pub fn bound_input<'a>(boundary: &'a Boundary, bind: &str) -> Result<&'a PortInfo, String> {
    if !bind.starts_with('/') {
        return (boundary.inputs.iter().find(|p| p.name == bind))
            .ok_or_else(|| "which is not an interface input".to_string());
    }
    let Some((channel, index, input)) = split_slot_bind(bind) else {
        return Err(
            "which is neither an interface input nor a slot input `/<channel>/s<i>/<input>`"
                .to_string(),
        );
    };
    let Some(found) = boundary.channels.iter().find(|c| c.address == channel) else {
        return Err(format!("but the mixer has no channel `{channel}`"));
    };
    let Some(slot) = found.slots.get(index) else {
        return Err(format!(
            "but channel `{channel}` has {} slot(s)",
            found.slots.len()
        ));
    };
    (slot.iter().find(|p| p.name == input)).ok_or_else(|| {
        format!("but the processor in slot {index} of `{channel}` has no input `{input}`")
    })
}

/// One edit of a mixer channel's slot list, as it moves the slot inputs a control binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotChange {
    /// A slot added at `index`; it and every later one move up by one.
    Insert { channel: String, index: usize },
    /// The processor at `index` swapped for another.
    Replace { channel: String, index: usize },
    /// The slot at `index` removed; every later one moves down by one.
    Remove { channel: String, index: usize },
    /// The slot at `from` moved to `to`; the slots between shift by one to make room.
    Move {
        channel: String,
        from: usize,
        to: usize,
    },
    /// The channel removed, with every slot on it.
    RemoveChannel { channel: String },
}

impl SlotChange {
    /// Where slot `index` of the channel at `channel` is after this change, `None` when it is
    /// gone, and whether its processor was replaced.
    fn after(&self, channel: &str, index: usize) -> (Option<usize>, bool) {
        let (Self::Insert { channel: on, .. }
        | Self::Replace { channel: on, .. }
        | Self::Remove { channel: on, .. }
        | Self::Move { channel: on, .. }
        | Self::RemoveChannel { channel: on }) = self;
        if on != channel {
            return (Some(index), false);
        }
        match *self {
            Self::Insert { index: at, .. } => (Some(index + usize::from(index >= at)), false),
            Self::Replace { index: at, .. } => (Some(index), index == at),
            Self::Remove { index: at, .. } if index == at => (None, false),
            Self::Remove { index: at, .. } => (Some(index - usize::from(index > at)), false),
            Self::Move { from, to, .. } if index == from => (Some(to), false),
            Self::Move { from, to, .. } if from < to && (from..=to).contains(&index) => {
                (Some(index - 1), false)
            }
            Self::Move { from, to, .. } if to < from && (to..from).contains(&index) => {
                (Some(index + 1), false)
            }
            Self::Move { .. } => (Some(index), false),
            Self::RemoveChannel { .. } => (None, false),
        }
    }
}

/// `doc` with every slot bind moved by `changes`, applied in order, and a note for each control
/// rebound or dropped; `None` when no control changes.
///
/// A control whose slot is gone is dropped. One whose slot's processor was replaced is kept only
/// while it still checks against `after`, the instrument as the changes leave it: the new
/// processor has an input of that name, and the control's widget can drive it.
pub fn rebind(
    doc: &SurfaceDoc,
    changes: &[SlotChange],
    after: &Boundary,
) -> Option<(SurfaceDoc, Vec<String>)> {
    let mut rebound = doc.clone();
    rebound.controls.clear();
    let mut notes = Vec::new();
    for control in &doc.controls {
        let Some((channel, index, input)) = split_slot_bind(&control.bind) else {
            rebound.controls.push(control.clone());
            continue;
        };
        let (mut now, mut replaced) = (Some(index), false);
        for change in changes {
            let Some(at) = now else { break };
            let (next, swapped) = change.after(channel, at);
            now = next;
            replaced |= swapped;
        }
        let bind = &control.bind;
        let Some(now) = now else {
            notes.push(format!(
                "removed surface control `{bind}`: its slot is gone"
            ));
            continue;
        };
        let mut moved = control.clone();
        moved.bind = slot_bind(channel, now, input);
        if replaced {
            if let Err(why) = check_screen_control(&moved, after) {
                notes.push(format!(
                    "removed surface control `{bind}`: its slot's new processor cannot take it \
                     ({why})"
                ));
                continue;
            }
        }
        if moved.bind != *bind {
            notes.push(format!(
                "surface control `{bind}` now binds `{}`",
                moved.bind
            ));
        }
        rebound.controls.push(moved);
    }
    (rebound != *doc).then_some((rebound, notes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authoring::ChannelSlots;
    use crate::surface::SurfaceControl;

    fn port(name: &str, kind: &str) -> PortInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "kind": kind, "min": 0.0, "max": 1.0
        }))
        .expect("a port")
    }

    /// A mixer with `master` and one channel `/vox` of three slots: `tone`, nothing, and `tone`
    /// with `mode`.
    fn boundary() -> Boundary {
        Boundary {
            instrument: "desk".to_string(),
            inputs: Vec::from([port("master", "value")]),
            outputs: Vec::new(),
            dark_inputs: Vec::new(),
            dark_outputs: Vec::new(),
            warnings: Vec::new(),
            channels: Vec::from([ChannelSlots {
                address: "/vox".to_string(),
                slots: Vec::from([
                    Vec::from([port("tone", "value")]),
                    Vec::new(),
                    Vec::from([port("tone", "value"), port("mode", "enum")]),
                ]),
            }]),
        }
    }

    #[test]
    fn a_slot_bind_reads_back_as_written_and_nothing_else_reads_as_one() {
        assert_eq!(slot_bind("/vox", 1, "tone"), "/vox/s1/tone");
        assert_eq!(split_slot_bind("/vox/s1/tone"), Some(("/vox", 1, "tone")));
        assert_eq!(split_slot_bind("/a/b/s12/x"), Some(("/a/b", 12, "x")));
        for not in [
            "tone",
            "/vox/s01/tone",
            "/vox/s/tone",
            "/vox/s1/",
            "/s1/tone",
            "/vox/1/x",
        ] {
            assert_eq!(split_slot_bind(not), None, "{not}");
        }
    }

    #[test]
    fn a_control_sends_to_its_inputs_in_port() {
        assert_eq!(input_address("cutoff"), "/cutoff/in");
        assert_eq!(input_address("/vox/s1/tone"), "/vox/s1/tone/in");
    }

    #[test]
    fn a_bind_finds_its_input_or_says_why_not() {
        let b = boundary();
        assert_eq!(
            bound_input(&b, "master").map(|p| &p.name),
            Ok(&"master".to_string())
        );
        assert_eq!(
            bound_input(&b, "/vox/s2/mode").map(|p| &p.kind),
            Ok(&"enum".to_string())
        );
        for (bind, why) in [
            ("nope", "which is not an interface input"),
            ("/vox/tone", "nor a slot input"),
            ("/gtr/s0/tone", "no channel `/gtr`"),
            ("/vox/s3/tone", "`/vox` has 3 slot(s)"),
            ("/vox/s1/tone", "slot 1 of `/vox` has no input `tone`"),
        ] {
            let error = bound_input(&b, bind).expect_err(bind);
            assert!(error.contains(why), "{bind}: {error}");
        }
    }

    fn doc(binds: &[&str]) -> SurfaceDoc {
        SurfaceDoc {
            instrument: "desk".to_string(),
            cols: None,
            controls: (binds.iter())
                .map(|bind| SurfaceControl {
                    bind: bind.to_string(),
                    ..SurfaceControl::default()
                })
                .collect(),
        }
    }

    fn binds(doc: &SurfaceDoc) -> Vec<&str> {
        doc.controls.iter().map(|c| c.bind.as_str()).collect()
    }

    fn vox() -> String {
        "/vox".to_string()
    }

    #[test]
    fn each_slot_change_keeps_every_surviving_bind_on_its_slot() {
        let before = doc(&["master", "/vox/s0/a", "/vox/s1/b", "/vox/s2/c", "/gtr/s0/d"]);
        let cases = [
            (
                SlotChange::Insert {
                    channel: vox(),
                    index: 1,
                },
                Vec::from(["master", "/vox/s0/a", "/vox/s2/b", "/vox/s3/c", "/gtr/s0/d"]),
            ),
            (
                SlotChange::Remove {
                    channel: vox(),
                    index: 1,
                },
                Vec::from(["master", "/vox/s0/a", "/vox/s1/c", "/gtr/s0/d"]),
            ),
            (
                SlotChange::Move {
                    channel: vox(),
                    from: 0,
                    to: 2,
                },
                Vec::from(["master", "/vox/s2/a", "/vox/s0/b", "/vox/s1/c", "/gtr/s0/d"]),
            ),
            (
                SlotChange::Move {
                    channel: vox(),
                    from: 2,
                    to: 0,
                },
                Vec::from(["master", "/vox/s1/a", "/vox/s2/b", "/vox/s0/c", "/gtr/s0/d"]),
            ),
            (
                SlotChange::RemoveChannel { channel: vox() },
                Vec::from(["master", "/gtr/s0/d"]),
            ),
        ];
        for (change, want) in cases {
            let (after, notes) = rebind(&before, core::slice::from_ref(&change), &boundary())
                .expect("a control changes");
            assert_eq!(binds(&after), want, "{change:?}");
            assert!(!notes.is_empty(), "{change:?}");
        }
        let unmoved = SlotChange::Move {
            channel: vox(),
            from: 1,
            to: 1,
        };
        assert_eq!(rebind(&before, &[unmoved], &boundary()), None);
    }

    #[test]
    fn changes_apply_in_order() {
        let before = doc(&["/vox/s0/a", "/vox/s1/b"]);
        let changes = [
            SlotChange::Remove {
                channel: vox(),
                index: 0,
            },
            SlotChange::Insert {
                channel: vox(),
                index: 0,
            },
        ];
        let (after, _) = rebind(&before, &changes, &boundary()).expect("a control changes");
        assert_eq!(binds(&after), ["/vox/s1/b"]);
    }

    #[test]
    fn a_replaced_slot_keeps_only_the_controls_its_new_processor_takes() {
        let before = doc(&["/vox/s2/tone", "/vox/s2/gone"]);
        let mut selector = before.controls[0].clone();
        selector.bind = "/vox/s2/mode".to_string();
        selector.widget = Some("fader".to_string());
        let mut before = before;
        before.controls.push(selector);
        let replaced = SlotChange::Replace {
            channel: vox(),
            index: 2,
        };
        let (after, notes) = rebind(&before, &[replaced], &boundary()).expect("controls drop");
        assert_eq!(binds(&after), ["/vox/s2/tone"]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("`/vox/s2/gone`"), "{notes:?}");
        assert!(notes[1].contains("`/vox/s2/mode`"), "{notes:?}");
    }
}
