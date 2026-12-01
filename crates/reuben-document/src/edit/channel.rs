//! The `channel` node verbs: add a channel, and insert, replace, remove or move one of its slots,
//! or set a literal on one slot's processor.
//!
//! Each edits the slot list only. What a changed list does to the channel's face — an outside wire
//! into an input slot 0 no longer has, a slot literal the patch does not declare — is the
//! whole-document validation's to report, as for any other edit.

use super::*;
use crate::format::{SlotDoc, CHANNEL};

/// What every refusal of a slot index past a channel's slot list says.
pub const SLOT_INDEX_OUT_OF_RANGE: &str = "slots; index must be";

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

fn add_instrument_channel_apply(
    doc: &mut InstrumentDoc,
    address: &str,
    channels: Option<i32>,
) -> Result<Applied, EditError> {
    if doc.nodes.iter().any(|n| n.address == address) {
        return Err(EditError::Target(format!(
            "a node already exists at address `{address}`"
        )));
    }
    let config = (channels.into_iter())
        .map(|w| ("channels".to_string(), ConfigValue::Number(f64::from(w))))
        .collect();
    doc.nodes.push(NodeDoc {
        type_name: CHANNEL.to_string(),
        address: address.to_string(),
        doc: None,
        config,
        inputs: BTreeMap::new(),
        sample: None,
        voice: None,
        patch: None,
        bind: BTreeMap::new(),
        slots: Vec::new(),
        layout: None,
        control: None,
    });
    Ok(Applied::clean(Echo::Nodes(Selection::names([address]))))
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

fn set_instrument_channel_slot_apply(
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
            in_range(channel, slots, index, true)?;
            slots.insert(index, slot);
        }
        SlotMode::Replace => {
            in_range(channel, slots, index, false)?;
            let old = std::mem::replace(&mut slots[index], slot);
            notes.extend(dropped(channel, index, &old));
        }
    }
    Ok(Applied {
        renamed: None,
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

fn remove_instrument_channel_slot_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    index: usize,
) -> Result<Applied, EditError> {
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, index, false)?;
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

fn move_instrument_channel_slot_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    from: usize,
    to: usize,
) -> Result<Applied, EditError> {
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, from, false)?;
    in_range(channel, slots, to, false)?;
    let slot = slots.remove(from);
    slots.insert(to, slot);
    Ok(Applied::clean(Echo::Nodes(Selection::names([channel]))))
}

/// Set the literal on the interface input `input` of the processor in slot `index` of the channel
/// at `channel`. A wire has no place inside a channel, so `value` must be a literal.
pub fn set_instrument_channel_slot_input(
    source: &str,
    channel: &str,
    index: usize,
    input: &str,
    value: InputValue,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    edit_existing(source, registry, resolver, |doc| {
        set_instrument_channel_slot_input_apply(doc, channel, index, input, value)
    })
}

fn set_instrument_channel_slot_input_apply(
    doc: &mut InstrumentDoc,
    channel: &str,
    index: usize,
    input: &str,
    value: InputValue,
) -> Result<Applied, EditError> {
    let Some(to) = input_scalar(&value) else {
        return Err(EditError::Target(format!(
            "a slot input takes a literal, not a wire: only the channel's own inputs are wired \
             from outside `{channel}`"
        )));
    };
    let slots = slots_mut(doc, channel)?;
    in_range(channel, slots, index, false)?;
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

/// Refuse an `index` past the slot list: one past the end is in range only where a slot can be
/// added (`end`).
fn in_range(channel: &str, slots: &[SlotDoc], index: usize, end: bool) -> Result<(), EditError> {
    let n = slots.len();
    let (ok, range) = match end {
        true => (index <= n, format!("0..={n}")),
        false => (index < n, format!("0..{n}")),
    };
    if ok {
        return Ok(());
    }
    Err(EditError::Target(format!(
        "channel {channel} has {n} {SLOT_INDEX_OUT_OF_RANGE} {range}"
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
