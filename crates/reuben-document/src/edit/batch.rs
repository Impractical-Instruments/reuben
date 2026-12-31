//! [`edit_batch`]: a sequence of the in-place edit verbs applied to one document as one edit.
//!
//! Each step is the mutation its verb applies alone, run in order over the one document read at
//! the start. Only the document after the last step is validated and written, so a step may rely
//! on an earlier one, and the states between are never validated, written or played.

use super::*;

/// Whether `message` refuses a batch for one of its steps.
pub fn is_batch_step_refused(message: &str) -> bool {
    (message
        .strip_prefix("step ")
        .and_then(|rest| rest.split_once(" (")))
    .is_some_and(|(index, _)| index.parse::<usize>().is_ok())
}

/// One step of an [`edit_batch`]: an in-place edit verb with its arguments, less the `source` the
/// batch names once. Each variant is the verb of the same name.
#[derive(Debug, Clone)]
pub enum BatchOp {
    SetInstrumentName {
        name: String,
    },
    SetInstrumentDescription {
        description: Option<String>,
    },
    AddInstrumentNode {
        address: String,
        type_name: String,
        inputs: BTreeMap<String, Value>,
        config: BTreeMap<String, Value>,
        description: Option<String>,
        sample: Option<String>,
        midi: Option<String>,
        voice: Option<String>,
        patch: Option<String>,
        bind: BTreeMap<String, String>,
    },
    RemoveInstrumentNode {
        address: String,
    },
    RenameInstrumentNode {
        from: String,
        to: String,
    },
    ReplaceInstrumentNode {
        address: String,
        type_name: Option<String>,
        sample: Option<String>,
        midi: Option<String>,
        voice: Option<String>,
        patch: Option<String>,
    },
    SetInstrumentNodeDescription {
        address: String,
        description: Option<String>,
    },
    SetInstrumentInput {
        address: String,
        input: String,
        value: Value,
    },
    SetInstrumentInputsByIntent {
        word: String,
        section: Option<Section>,
        target: Vec<String>,
    },
    WireInstrumentInput {
        address: String,
        input: String,
        from: String,
    },
    UnwireInstrumentInput {
        address: String,
        input: String,
    },
    SetInstrumentConstant {
        address: String,
        name: String,
        value: Value,
    },
    RemoveInstrumentConstant {
        address: String,
        name: String,
    },
    AddInstrumentInterfaceInput {
        name: String,
        ty: String,
        channel: Option<usize>,
        value: Option<Value>,
        min: Option<f64>,
        max: Option<f64>,
        curve: Option<String>,
        unit: Option<String>,
    },
    AddInstrumentInterfaceOutput {
        name: String,
        from: String,
        channel: Option<usize>,
        min: Option<f64>,
        max: Option<f64>,
        unit: Option<String>,
    },
    RemoveInstrumentInterfaceInput {
        name: String,
    },
    RemoveInstrumentInterfaceOutput {
        name: String,
    },
    SetInstrumentInterfaceInputMeta {
        name: String,
        channel: Option<usize>,
        min: Option<f64>,
        max: Option<f64>,
        curve: Option<String>,
        unit: Option<String>,
    },
    SetInstrumentInterfaceOutputMeta {
        name: String,
        channel: Option<usize>,
        min: Option<f64>,
        max: Option<f64>,
        unit: Option<String>,
    },
    ClearInstrumentInterfaceMeta {
        name: String,
        direction: PipeDirection,
        fields: Vec<MetaField>,
    },
    WireInstrumentInterfaceOutput {
        name: String,
        from: String,
    },
    SetInstrumentLayout {
        positions: Vec<(LayoutTarget, Layout)>,
    },
    AddInstrumentResource {
        id: String,
        resource_source: String,
    },
    SetInstrumentResource {
        id: String,
        resource_source: String,
    },
    RemoveInstrumentResource {
        id: String,
    },
    AddInstrumentChannel {
        address: String,
        channels: Option<i32>,
    },
    SetInstrumentChannelSlot {
        channel: String,
        index: usize,
        patch: String,
        mode: SlotMode,
    },
    RemoveInstrumentChannelSlot {
        channel: String,
        index: usize,
    },
    MoveInstrumentChannelSlot {
        channel: String,
        from: usize,
        to: usize,
    },
    SetInstrumentChannelSlotInput {
        channel: String,
        index: usize,
        input: String,
        value: Value,
    },
}

impl BatchOp {
    /// The name of the verb this step is.
    pub fn verb(&self) -> &'static str {
        match self {
            BatchOp::SetInstrumentName { .. } => "set_instrument_name",
            BatchOp::SetInstrumentDescription { .. } => "set_instrument_description",
            BatchOp::AddInstrumentNode { .. } => "add_instrument_node",
            BatchOp::RemoveInstrumentNode { .. } => "remove_instrument_node",
            BatchOp::RenameInstrumentNode { .. } => "rename_instrument_node",
            BatchOp::ReplaceInstrumentNode { .. } => "replace_instrument_node",
            BatchOp::SetInstrumentNodeDescription { .. } => "set_instrument_node_description",
            BatchOp::SetInstrumentInput { .. } => "set_instrument_input",
            BatchOp::SetInstrumentInputsByIntent { .. } => "set_instrument_inputs_by_intent",
            BatchOp::WireInstrumentInput { .. } => "wire_instrument_input",
            BatchOp::UnwireInstrumentInput { .. } => "unwire_instrument_input",
            BatchOp::SetInstrumentConstant { .. } => "set_instrument_constant",
            BatchOp::RemoveInstrumentConstant { .. } => "remove_instrument_constant",
            BatchOp::AddInstrumentInterfaceInput { .. } => "add_instrument_interface_input",
            BatchOp::AddInstrumentInterfaceOutput { .. } => "add_instrument_interface_output",
            BatchOp::RemoveInstrumentInterfaceInput { .. } => "remove_instrument_interface_input",
            BatchOp::RemoveInstrumentInterfaceOutput { .. } => "remove_instrument_interface_output",
            BatchOp::SetInstrumentInterfaceInputMeta { .. } => {
                "set_instrument_interface_input_meta"
            }
            BatchOp::SetInstrumentInterfaceOutputMeta { .. } => {
                "set_instrument_interface_output_meta"
            }
            BatchOp::ClearInstrumentInterfaceMeta { .. } => "clear_instrument_interface_meta",
            BatchOp::WireInstrumentInterfaceOutput { .. } => "wire_instrument_interface_output",
            BatchOp::SetInstrumentLayout { .. } => "set_instrument_layout",
            BatchOp::AddInstrumentResource { .. } => "add_instrument_resource",
            BatchOp::SetInstrumentResource { .. } => "set_instrument_resource",
            BatchOp::RemoveInstrumentResource { .. } => "remove_instrument_resource",
            BatchOp::AddInstrumentChannel { .. } => "add_instrument_channel",
            BatchOp::SetInstrumentChannelSlot { .. } => "set_instrument_channel_slot",
            BatchOp::RemoveInstrumentChannelSlot { .. } => "remove_instrument_channel_slot",
            BatchOp::MoveInstrumentChannelSlot { .. } => "move_instrument_channel_slot",
            BatchOp::SetInstrumentChannelSlotInput { .. } => "set_instrument_channel_slot_input",
        }
    }

    fn apply(
        &self,
        doc: &mut InstrumentDoc,
        registry: &Registry,
        resolver: &dyn ResourceResolver,
    ) -> Result<Applied, EditError> {
        use channel::*;
        match self {
            BatchOp::SetInstrumentName { name } => set_instrument_name_apply(doc, name),
            BatchOp::SetInstrumentDescription { description } => {
                set_instrument_description_apply(doc, description.as_deref())
            }
            BatchOp::AddInstrumentNode {
                address,
                type_name,
                inputs,
                config,
                description,
                sample,
                midi,
                voice,
                patch,
                bind,
            } => add_instrument_node_apply(
                doc,
                address,
                type_name,
                inputs.clone(),
                config.clone(),
                description.as_deref(),
                sample.as_deref(),
                midi.as_deref(),
                voice.as_deref(),
                patch.as_deref(),
                bind.clone(),
            ),
            BatchOp::RemoveInstrumentNode { address } => remove_instrument_node_apply(doc, address),
            BatchOp::RenameInstrumentNode { from, to } => {
                rename_instrument_node_apply(doc, from, to)
            }
            BatchOp::ReplaceInstrumentNode {
                address,
                type_name,
                sample,
                midi,
                voice,
                patch,
            } => replace_instrument_node_apply(
                doc,
                registry,
                resolver,
                address,
                type_name.as_deref(),
                sample.as_deref(),
                midi.as_deref(),
                voice.as_deref(),
                patch.as_deref(),
            ),
            BatchOp::SetInstrumentNodeDescription {
                address,
                description,
            } => set_instrument_node_description_apply(doc, address, description.as_deref()),
            BatchOp::SetInstrumentInput {
                address,
                input,
                value,
            } => set_instrument_input_apply(doc, address, input, value.clone()),
            BatchOp::SetInstrumentInputsByIntent {
                word,
                section,
                target,
            } => set_instrument_inputs_by_intent_apply(doc, registry, word, *section, target),
            BatchOp::WireInstrumentInput {
                address,
                input,
                from,
            } => wire_instrument_input_apply(doc, address, input, from),
            BatchOp::UnwireInstrumentInput { address, input } => {
                unwire_instrument_input_apply(doc, address, input)
            }
            BatchOp::SetInstrumentConstant {
                address,
                name,
                value,
            } => set_instrument_constant_apply(doc, address, name, value.clone()),
            BatchOp::RemoveInstrumentConstant { address, name } => {
                remove_instrument_constant_apply(doc, registry, address, name)
            }
            BatchOp::AddInstrumentInterfaceInput {
                name,
                ty,
                channel,
                value,
                min,
                max,
                curve,
                unit,
            } => add_instrument_interface_input_apply(
                doc,
                name,
                ty,
                *channel,
                value.clone(),
                *min,
                *max,
                curve.as_deref(),
                unit.as_deref(),
            ),
            BatchOp::AddInstrumentInterfaceOutput {
                name,
                from,
                channel,
                min,
                max,
                unit,
            } => add_instrument_interface_output_apply(
                doc,
                name,
                from,
                *channel,
                *min,
                *max,
                unit.as_deref(),
            ),
            BatchOp::RemoveInstrumentInterfaceInput { name } => {
                remove_instrument_interface_input_apply(doc, name)
            }
            BatchOp::RemoveInstrumentInterfaceOutput { name } => {
                remove_instrument_interface_output_apply(doc, name)
            }
            BatchOp::SetInstrumentInterfaceInputMeta {
                name,
                channel,
                min,
                max,
                curve,
                unit,
            } => set_instrument_interface_input_meta_apply(
                doc,
                name,
                *channel,
                *min,
                *max,
                curve.as_deref(),
                unit.as_deref(),
            ),
            BatchOp::SetInstrumentInterfaceOutputMeta {
                name,
                channel,
                min,
                max,
                unit,
            } => set_instrument_interface_output_meta_apply(
                doc,
                name,
                *channel,
                *min,
                *max,
                unit.as_deref(),
            ),
            BatchOp::ClearInstrumentInterfaceMeta {
                name,
                direction,
                fields,
            } => clear_instrument_interface_meta_apply(doc, name, *direction, fields),
            BatchOp::WireInstrumentInterfaceOutput { name, from } => {
                wire_instrument_interface_output_apply(doc, name, from)
            }
            BatchOp::SetInstrumentLayout { positions } => {
                set_instrument_layout_apply(doc, positions)
            }
            BatchOp::AddInstrumentResource {
                id,
                resource_source,
            } => add_instrument_resource_apply(doc, id, resource_source),
            BatchOp::SetInstrumentResource {
                id,
                resource_source,
            } => set_instrument_resource_apply(doc, id, resource_source),
            BatchOp::RemoveInstrumentResource { id } => remove_instrument_resource_apply(doc, id),
            BatchOp::AddInstrumentChannel { address, channels } => {
                add_instrument_channel_apply(doc, address, *channels)
            }
            BatchOp::SetInstrumentChannelSlot {
                channel,
                index,
                patch,
                mode,
            } => set_instrument_channel_slot_apply(doc, channel, *index, patch, *mode),
            BatchOp::RemoveInstrumentChannelSlot { channel, index } => {
                remove_instrument_channel_slot_apply(doc, channel, *index)
            }
            BatchOp::MoveInstrumentChannelSlot { channel, from, to } => {
                move_instrument_channel_slot_apply(doc, channel, *from, *to)
            }
            BatchOp::SetInstrumentChannelSlotInput {
                channel,
                index,
                input,
                value,
            } => {
                set_instrument_channel_slot_input_apply(doc, channel, *index, input, value.clone())
            }
        }
    }
}

/// Apply `steps` in order to the document at `source` as one edit: one validation of the document
/// after the last step, one write iff it is valid, one result.
///
/// The result's `notes` are every step's, in order, and its `zoom` is the last step's echo, cut
/// from the document after the last step. A step that cannot run refuses the whole batch as
/// [`EditError::BatchStep`], and nothing is written; an empty `steps` is refused.
pub fn edit_batch(
    source: &str,
    steps: &[BatchOp],
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    if steps.is_empty() {
        return Err(EditError::Target(
            "a batch needs at least one step".to_string(),
        ));
    }
    edit_existing(source, registry, resolver, |doc| {
        apply_all(steps, doc, registry, resolver)
    })
}

/// [`new_instrument`] followed by [`edit_batch`], as one write: the document named `name` is made
/// at `source` with `steps` applied, and written only if what they leave is valid. Refuses a
/// `source` that holds anything, as `new_instrument` does.
pub fn new_instrument_batch(
    source: &str,
    name: &str,
    steps: &[BatchOp],
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<EditResult, EditError> {
    refuse_existing(source, resolver)?;
    let mut doc = empty_doc(name);
    let applied = apply_all(steps, &mut doc, registry, resolver)?;
    finish_at(
        source,
        registry,
        resolver,
        None,
        doc,
        applied,
        String::new(),
        Place::Create,
    )
}

/// Apply `steps` in order to `doc`, the first that cannot run refusing them all.
fn apply_all(
    steps: &[BatchOp],
    doc: &mut InstrumentDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<Applied, EditError> {
    let mut notes = Vec::new();
    let mut renamed = Vec::new();
    let mut echo = None;
    for (index, step) in steps.iter().enumerate() {
        let applied =
            step.apply(doc, registry, resolver)
                .map_err(|inner| EditError::BatchStep {
                    index,
                    verb: step.verb(),
                    inner: Box::new(inner),
                })?;
        notes.extend(applied.notes);
        renamed.extend(applied.renamed);
        echo = Some(applied.echo);
    }
    Ok(Applied {
        echo: echo.unwrap_or(Echo::Nodes(Selection::names(["/"]))),
        notes,
        renamed,
    })
}
