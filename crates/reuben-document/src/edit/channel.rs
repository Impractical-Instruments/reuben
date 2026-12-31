//! The `channel` node verbs: add a channel, and insert, replace, remove or move one of its slots,
//! or set a literal on one slot's processor.
//!
//! Each edits the slot list only. What a changed list does to the channel's face — an outside wire
//! into an input slot 0 no longer has, a slot literal the patch does not declare — is the
//! whole-document validation's to report, as for any other edit.

use super::*;
use crate::format::{SlotDoc, CHANNEL};

/// Whether `message` refuses a slot index past a channel's slot list.
pub fn is_slot_index_out_of_range(message: &str) -> bool {
    message.contains(INDEX_MUST_BE) || message.contains(NO_SLOTS_TO)
}

/// What a refusal of an index past a channel's slots says, when there is an index to give.
const INDEX_MUST_BE: &str = "; index must be 0";

/// What a refusal of an edit to a slot of a channel with none says.
const NO_SLOTS_TO: &str = " has no slots to ";

/// Whether [`set_instrument_channel_slot`] adds a slot or takes the place of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotMode {
    /// A new slot at the index; the slot there and every later one move up by one.
    Insert,
    /// A new slot in place of the one at the index, with none of its literals or bindings.
    Replace,
}

/// Add an empty `channel` node at `address`, `channels` wide (the strip's default when `None`).
pub fn add_instrument_channel(
    source: &str,
    address: &str,
    channels: Option<i32>,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        add_instrument_channel_apply(doc, address, channels)
    })
}

pub(super) fn add_instrument_channel_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    channels: Option<i32>,
) -> Result<Applied, EditError> {
    let config = (channels.into_iter())
        .map(|w| ("channels".to_string(), Value::from(w)))
        .collect();
    add_instrument_node_apply(
        doc,
        address,
        CHANNEL,
        BTreeMap::new(),
        config,
        None,
        None,
        None,
        None,
        None,
        BTreeMap::new(),
    )
}

/// Put a slot reading the resource `patch` at `index` of the channel at `channel`: before the slot
/// there for [`SlotMode::Insert`] (`index` may be the slot count, to append), in its place for
/// [`SlotMode::Replace`]. `patch` must already be in the `resources` table.
pub fn set_instrument_channel_slot(
    source: &str,
    channel: &str,
    index: usize,
    patch: &str,
    mode: SlotMode,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_channel_slot_apply(doc, channel, index, patch, mode)
    })
}

pub(super) fn set_instrument_channel_slot_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    index: usize,
    patch: &str,
    mode: SlotMode,
) -> Result<Applied, EditError> {
    if !doc.resources.contains_key(patch) {
        return Err(EditError::Target(format!("no resource `{patch}`")));
    }
    let slots = slots_mut(doc, channel)?;
    let slot = SlotDoc {
        patch: patch.to_string(),
        inputs: BTreeMap::new(),
        bind: BTreeMap::new(),
    };
    let mut notes = Vec::new();
    match mode {
        SlotMode::Insert => {
            in_range(channel, slots, index, true, "insert")?;
            slots.insert(index, slot);
        }
        SlotMode::Replace => {
            in_range(channel, slots, index, false, "replace")?;
            let old = std::mem::replace(&mut slots[index], slot);
            notes.extend(dropped(channel, index, &old));
        }
    }
    Ok(Applied {
        renamed: Vec::new(),
        echo: Echo::Nodes(Selection::names([channel])),
        notes,
    })
}

/// Remove the slot at `index` of the channel at `channel`; every later slot moves down by one. The
/// resource it read stays in the `resources` table.
pub fn remove_instrument_channel_slot(
    source: &str,
    channel: &str,
    index: usize,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        remove_instrument_channel_slot_apply(doc, channel, index)
    })
}

pub(super) fn remove_instrument_channel_slot_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    index: usize,
) -> Result<Applied, EditError> {
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, index, false, "remove")?;
    slots.remove(index);
    Ok(Applied::clean(Echo::Nodes(Selection::names([channel]))))
}

/// Move the slot at `from` of the channel at `channel` to `to`, with its literals and bindings; the
/// slots between shift by one to make room.
pub fn move_instrument_channel_slot(
    source: &str,
    channel: &str,
    from: usize,
    to: usize,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        move_instrument_channel_slot_apply(doc, channel, from, to)
    })
}

pub(super) fn move_instrument_channel_slot_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    from: usize,
    to: usize,
) -> Result<Applied, EditError> {
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, from, false, "move")?;
    in_range(channel, slots, to, false, "move")?;
    let slot = slots.remove(from);
    slots.insert(to, slot);
    Ok(Applied::clean(Echo::Nodes(Selection::names([channel]))))
}

/// Set the literal on the interface input `input` of the processor in slot `index` of the channel
/// at `channel`: a number, an enum symbol, or a `str` input's text. A wire has no place inside a
/// channel, so a wire-ref is refused.
pub fn set_instrument_channel_slot_input(
    source: &str,
    channel: &str,
    index: usize,
    input: &str,
    value: Value,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_channel_slot_input_apply(doc, channel, index, input, value)
    })
}

pub(super) fn set_instrument_channel_slot_input_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    index: usize,
    input: &str,
    value: Value,
) -> Result<Applied, EditError> {
    let value = literal(value, || {
        format!(
            "a slot input takes a literal, not a wire: a wire into a processor reaches it through \
             slot 0's inputs on `{channel}`'s face"
        )
    })?;
    let to = input_scalar(&value).expect("a literal input has a literal to report");
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, index, false, "set an input on")?;
    let inputs = &mut slots[index].inputs;
    let from = inputs.insert(input.to_string(), value);
    Ok(Applied::clean(Echo::Change(ValueChange {
        address: channel.to_string(),
        // Spelled as the loader names a slot input in its errors.
        input: format!("s{index}/{input}"),
        from: from.as_ref().and_then(input_scalar),
        to,
    })))
}

/// The slot list of the `channel` node at `channel`.
fn slots_mut<'a>(
    doc: &'a mut InstrumentDoc,
    channel: &str,
) -> Result<&'a mut Vec<SlotDoc>, EditError> {
    let idx = node_index_for(doc, channel, |_| {
        "It is a pass-through, not a `channel`, so it has no slots.".to_string()
    })?;
    let node = &mut doc.nodes[idx];
    if node.type_name != CHANNEL {
        return Err(EditError::Target(format!(
            "`{channel}` is a node of type `{}`, not a `{CHANNEL}`",
            node.type_name
        )));
    }
    Ok(&mut node.slots)
}

/// Refuse an `index` past the slot list for the edit `verb`: one past the end is in range only
/// where a slot can be added (`end`).
fn in_range(
    channel: &str,
    slots: &[SlotDoc],
    index: usize,
    end: bool,
    verb: &str,
) -> Result<(), EditError> {
    let n = slots.len();
    if index < n || (end && index == n) {
        return Ok(());
    }
    let has = match n {
        0 if !end => {
            return Err(EditError::Target(format!(
                "channel {channel}{NO_SLOTS_TO}{verb}"
            )))
        }
        0 => "no slots".to_string(),
        1 => "1 slot".to_string(),
        n => format!("{n} slots"),
    };
    let range = match (end, n) {
        (true, 0) => String::new(),
        (true, n) => format!("..={n}"),
        (false, n) => format!("..{n}"),
    };
    Err(EditError::Target(format!(
        "channel {channel} has {has}{INDEX_MUST_BE}{range}"
    )))
}

/// The note for a replaced slot's literals and bindings, which do not carry to its new patch.
fn dropped(channel: &str, index: usize, old: &SlotDoc) -> Option<String> {
    let keys: Vec<String> = (old.inputs.keys().map(|k| format!("inputs.{k}")))
        .chain(old.bind.keys().map(|k| format!("bind.{k}")))
        .collect();
    (!keys.is_empty()).then(|| {
        format!(
            "dropped {channel} slot {index}'s {} with its `{}` patch",
            keys.join(", "),
            old.patch
        )
    })
}
