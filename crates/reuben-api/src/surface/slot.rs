//! A surface control bound to an input of a mixer channel's slot processor, rather than to one of
//! the instrument's own interface inputs: its `bind` is the slot input's address,
//! `/<channel>/s<i>/<input>`. An interface input's name never starts with `/`, so the two never
//! collide.
//!
//! A slot's address follows its position in the channel, so an edit that moves, removes or
//! replaces a slot moves the binds on it too: [`rebind`] says how.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::authoring::{Boundary, PortInfo};
use crate::surface::screen::drives;
use crate::surface::{SurfaceControl, SurfaceDoc, SurfaceKind};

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
    slot_input(boundary, channel, index, input).map_err(|missing| match missing {
        Missing::Channel => format!("but the mixer has no channel `{channel}`"),
        Missing::Slot(slots) => format!("but channel `{channel}` has {slots} slot(s)"),
        Missing::Unread(why) => {
            format!("but the processor in slot {index} of `{channel}` could not be read: {why}")
        }
        Missing::Input => {
            format!("but the processor in slot {index} of `{channel}` has no input `{input}`")
        }
    })
}

/// Why a slot input is not in a boundary.
enum Missing<'a> {
    Channel,
    /// The channel has this many slots.
    Slot(usize),
    /// The slot's processor could not be read, for this reason, so its inputs are unknown.
    Unread(&'a str),
    Input,
}

fn slot_input<'a>(
    boundary: &'a Boundary,
    channel: &str,
    index: usize,
    input: &str,
) -> Result<&'a PortInfo, Missing<'a>> {
    let found = (boundary.channels.iter())
        .find(|c| c.address == channel)
        .ok_or(Missing::Channel)?;
    let slot = (found.slots.get(index)).ok_or(Missing::Slot(found.slots.len()))?;
    if let Some(why) = &slot.unread {
        return Err(Missing::Unread(why));
    }
    (slot.inputs.iter().find(|p| p.name == input)).ok_or(Missing::Input)
}

/// Why a control of a `surface` doc on a slot whose processor was just replaced cannot stay, as
/// the replacing processor is in `after`; `None` when it can. A processor that could not be read
/// says nothing against it, and neither does a reason to skip it that is not the input's: only a
/// missing input, or one its widget, or its MIDI route's kind, cannot drive.
fn cannot_take(control: &SurfaceControl, after: &Boundary, surface: SurfaceKind) -> Option<String> {
    let (channel, index, input) = split_slot_bind(&control.bind)?;
    match slot_input(after, channel, index, input) {
        Ok(port) => match (surface, &control.midi) {
            (SurfaceKind::Midi, Some(midi)) => (!midi.kind.fits(&port.kind))
                .then(|| format!("a {} input cannot take {}", port.kind, midi.kind.name())),
            (SurfaceKind::Midi, None) => None,
            _ => (!drives(control, port)).then(|| format!("it cannot drive a {} input", port.kind)),
        },
        Err(Missing::Unread(_)) => None,
        Err(_) => bound_input(after, &control.bind).err(),
    }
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
    /// This change to the same mixer played under the address prefix `prefix`.
    pub fn under(&self, prefix: &str) -> Self {
        let mut prefixed = self.clone();
        let (Self::Insert { channel, .. }
        | Self::Replace { channel, .. }
        | Self::Remove { channel, .. }
        | Self::Move { channel, .. }
        | Self::RemoveChannel { channel }) = &mut prefixed;
        channel.insert_str(0, prefix);
        prefixed
    }

    /// The change that takes a slot list back from after this change to before it, as far as
    /// [`relocate`] reads one: a removed channel comes back with nothing that played before the
    /// undo at its addresses, so it moves nothing.
    fn undone(&self) -> Option<Self> {
        Some(match self.clone() {
            Self::Insert { channel, index } => Self::Remove { channel, index },
            Self::Remove { channel, index } => Self::Insert { channel, index },
            Self::Move { channel, from, to } => Self::Move {
                channel,
                from: to,
                to: from,
            },
            replace @ Self::Replace { .. } => replace,
            Self::RemoveChannel { .. } => return None,
        })
    }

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

/// The changes that undo `changes`, an edit's in order: each one undone, last first.
pub fn undone(changes: &[SlotChange]) -> Vec<SlotChange> {
    changes
        .iter()
        .rev()
        .filter_map(SlotChange::undone)
        .collect()
}

/// Where slot `index` of the channel at `channel` is after `changes`, applied in order, `None` when
/// it is gone, and whether its processor was replaced on the way.
fn slot_after(changes: &[SlotChange], channel: &str, index: usize) -> (Option<usize>, bool) {
    let (mut now, mut replaced) = (Some(index), false);
    for change in changes {
        let Some(at) = now else { break };
        let (next, swapped) = change.after(channel, at);
        now = next;
        replaced |= swapped;
    }
    (now, replaced)
}

/// Where the engine address `address` is after `changes`: one under a channel slot,
/// `<channel>/s<i>` or below it, follows its slot, and is `None` when its slot is gone; every
/// other address stays where it is. A replaced slot's processor keeps its addresses.
pub fn relocate<'a>(changes: &[SlotChange], address: &'a str) -> Option<Cow<'a, str>> {
    for change in changes {
        let (SlotChange::Insert { channel, .. }
        | SlotChange::Replace { channel, .. }
        | SlotChange::Remove { channel, .. }
        | SlotChange::Move { channel, .. }
        | SlotChange::RemoveChannel { channel }) = change;
        let Some(slot) =
            (address.strip_prefix(channel.as_str())).and_then(|a| a.strip_prefix("/s"))
        else {
            continue;
        };
        let (index, rest) = slot.split_at(slot.find('/').unwrap_or(slot.len()));
        let Some(parsed) = index
            .parse::<usize>()
            .ok()
            .filter(|i| i.to_string() == index)
        else {
            continue;
        };
        return match slot_after(changes, channel, parsed).0 {
            None => None,
            Some(now) if now == parsed => Some(Cow::Borrowed(address)),
            Some(now) => Some(Cow::Owned(format!("{channel}/s{now}{rest}"))),
        };
    }
    Some(Cow::Borrowed(address))
}

/// `doc`, a surface doc of kind `surface`, with every slot bind moved by `changes`, applied in
/// order, and a note for each control rebound or dropped; `None` when no control changes.
///
/// A control whose slot is gone is dropped. One whose slot's processor was replaced is dropped
/// when `after`, the instrument as the changes leave it, shows the new processor has no input of
/// that name, or one the control's widget (on a MIDI map, its route's kind) cannot drive. `after`
/// is read only for a replaced slot, so it may be `None` when `changes` replaces none.
pub fn rebind(
    doc: &SurfaceDoc,
    surface: SurfaceKind,
    changes: &[SlotChange],
    after: Option<&Boundary>,
) -> Option<(SurfaceDoc, Vec<String>)> {
    let noun = match surface {
        SurfaceKind::Midi => "MIDI map control",
        SurfaceKind::Screen | SurfaceKind::Mixer => "surface control",
    };
    let mut rebound = doc.clone();
    rebound.controls.clear();
    let mut notes = Vec::new();
    for control in &doc.controls {
        let Some((channel, index, input)) = split_slot_bind(&control.bind) else {
            rebound.controls.push(control.clone());
            continue;
        };
        let (now, replaced) = slot_after(changes, channel, index);
        let bind = &control.bind;
        let Some(now) = now else {
            notes.push(format!("removed {noun} `{bind}`: its slot is gone"));
            continue;
        };
        let mut moved = control.clone();
        moved.bind = slot_bind(channel, now, input);
        if let Some(why) = after
            .filter(|_| replaced)
            .and_then(|a| cannot_take(&moved, a, surface))
        {
            notes.push(format!(
                "removed {noun} `{bind}`: its slot's new processor cannot take it ({why})"
            ));
            continue;
        }
        if moved.bind != *bind {
            notes.push(format!("{noun} `{bind}` now binds `{}`", moved.bind));
        }
        rebound.controls.push(moved);
    }
    (rebound != *doc).then_some((rebound, notes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authoring::{ChannelSlots, SlotInputs};

    fn read(inputs: Vec<PortInfo>) -> SlotInputs {
        SlotInputs {
            inputs,
            unread: None,
        }
    }
    use crate::surface::SurfaceControl;

    const SCREEN: SurfaceKind = SurfaceKind::Screen;

    fn port(name: &str, kind: &str) -> PortInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "kind": kind, "min": 0.0, "max": 1.0
        }))
        .expect("a port")
    }

    /// A mixer with `master` and one channel `/vox` of four slots: `tone`, nothing, `tone` with
    /// `mode`, and a processor that could not be read.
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
                    read(Vec::from([port("tone", "value")])),
                    read(Vec::new()),
                    read(Vec::from([port("tone", "value"), port("mode", "enum")])),
                    SlotInputs {
                        inputs: Vec::new(),
                        unread: Some("it is not a document".to_string()),
                    },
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
            ("/vox/s4/tone", "`/vox` has 4 slot(s)"),
            (
                "/vox/s3/tone",
                "slot 3 of `/vox` could not be read: it is not a document",
            ),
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
            let (after, notes) = rebind(&before, SCREEN, core::slice::from_ref(&change), None)
                .expect("a control changes");
            assert_eq!(binds(&after), want, "{change:?}");
            assert!(!notes.is_empty(), "{change:?}");
        }
        let unmoved = SlotChange::Move {
            channel: vox(),
            from: 1,
            to: 1,
        };
        assert_eq!(rebind(&before, SCREEN, &[unmoved], None), None);
    }

    #[test]
    fn an_address_under_a_slot_follows_it_and_every_other_stays() {
        let changes = [
            SlotChange::Remove {
                channel: vox(),
                index: 0,
            },
            SlotChange::Move {
                channel: vox(),
                from: 0,
                to: 1,
            },
        ];
        for (address, want) in [
            ("/vox/s0/osc", None),
            ("/vox/s1/osc", Some("/vox/s1/osc")),
            ("/vox/s1", Some("/vox/s1")),
            ("/vox/s2/tone/in", Some("/vox/s0/tone/in")),
            ("/vox/s12/x", Some("/vox/s11/x")),
            ("/vox/strip", Some("/vox/strip")),
            ("/vox/s01/x", Some("/vox/s01/x")),
            ("/voxy/s0/x", Some("/voxy/s0/x")),
            ("/gtr/s0/x", Some("/gtr/s0/x")),
            ("/freq/in", Some("/freq/in")),
        ] {
            assert_eq!(relocate(&changes, address).as_deref(), want, "{address}");
        }
        let replaced = SlotChange::Replace {
            channel: vox(),
            index: 0,
        };
        assert_eq!(
            relocate(&[replaced], "/vox/s0/x").as_deref(),
            Some("/vox/s0/x")
        );
        let gone = SlotChange::RemoveChannel { channel: vox() };
        assert_eq!(relocate(&[gone], "/vox/s3/x"), None);
    }

    #[test]
    fn undone_changes_take_every_surviving_address_back_where_it_was() {
        let changes = [
            SlotChange::Remove {
                channel: vox(),
                index: 0,
            },
            SlotChange::Insert {
                channel: vox(),
                index: 2,
            },
            SlotChange::Move {
                channel: vox(),
                from: 3,
                to: 0,
            },
            SlotChange::Replace {
                channel: vox(),
                index: 1,
            },
            SlotChange::RemoveChannel {
                channel: "/gtr".to_string(),
            },
        ];
        let back = undone(&changes);
        for address in [
            "/vox/s1/x",
            "/vox/s2",
            "/vox/s3/y/in",
            "/vox/s4/z",
            "/vox/strip",
        ] {
            let after = relocate(&changes, address).expect("the slot survives");
            assert_eq!(
                relocate(&back, &after).as_deref(),
                Some(address),
                "{address} by {after}"
            );
        }
        assert_eq!(relocate(&changes, "/vox/s0/x"), None);
        assert_eq!(
            relocate(&back, "/vox/s3/x"),
            None,
            "the slot the changes inserted, then shifted up, is gone after the undo"
        );
        assert_eq!(
            relocate(&back, "/gtr/s0/x").as_deref(),
            Some("/gtr/s0/x"),
            "a removed channel comes back moving nothing"
        );
    }

    #[test]
    fn a_change_under_a_prefix_moves_only_addresses_under_it() {
        let moved = SlotChange::Move {
            channel: vox(),
            from: 0,
            to: 1,
        };
        let changes = [moved.under("/a"), moved.under("/b/s0")];
        for (address, want) in [
            ("/a/vox/s0/x", "/a/vox/s1/x"),
            ("/b/s0/vox/s1/x", "/b/s0/vox/s0/x"),
            ("/vox/s0/x", "/vox/s0/x"),
            ("/c/vox/s0/x", "/c/vox/s0/x"),
        ] {
            assert_eq!(
                relocate(&changes, address).as_deref(),
                Some(want),
                "{address}"
            );
        }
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
        let (after, _) = rebind(&before, SCREEN, &changes, None).expect("a control changes");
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
        let (after, notes) =
            rebind(&before, SCREEN, &[replaced], Some(&boundary())).expect("controls drop");
        assert_eq!(binds(&after), ["/vox/s2/tone"]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("`/vox/s2/gone`"), "{notes:?}");
        assert!(notes[1].contains("`/vox/s2/mode`"), "{notes:?}");
    }

    #[test]
    fn a_replaced_slot_keeps_only_the_midi_routes_its_new_processor_takes() {
        let midi = |bind: &str, kind: &str| SurfaceControl {
            bind: bind.to_string(),
            midi: serde_json::from_value(serde_json::json!({"kind": kind, "channel": 1}))
                .expect("a route"),
            ..SurfaceControl::default()
        };
        let mut before = doc(&[]);
        before.controls = Vec::from([
            midi("/vox/s2/tone", "bend"),
            midi("/vox/s2/mode", "bend"),
            midi("/vox/s2/gone", "bend"),
        ]);
        let replaced = SlotChange::Replace {
            channel: vox(),
            index: 2,
        };
        let (after, notes) = rebind(&before, SurfaceKind::Midi, &[replaced], Some(&boundary()))
            .expect("routes drop");
        assert_eq!(binds(&after), ["/vox/s2/tone"]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].contains("removed MIDI map control `/vox/s2/mode`")
                && notes[0].contains("input cannot take bend"),
            "{notes:?}"
        );
        assert!(notes[1].contains("`/vox/s2/gone`"), "{notes:?}");
    }

    #[test]
    fn a_replaced_slot_keeps_a_control_skipped_for_a_reason_that_is_not_its_input() {
        let mut before = doc(&["/vox/s2/tone", "/vox/s3/anything"]);
        before.controls[0].widget = Some("sparkle".to_string());
        let changes = [2, 3].map(|index| SlotChange::Replace {
            channel: vox(),
            index,
        });
        assert_eq!(rebind(&before, SCREEN, &changes, Some(&boundary())), None);
    }
}
