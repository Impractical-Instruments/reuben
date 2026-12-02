//! One dispatcher over every non-engine roster verb: a verb named by string, its arguments as
//! JSON, its answer as JSON. The `match` in [`call`] is the only list of verbs a host dispatches
//! through; it names [`names`] symbols, so removing a roster entry breaks the build here.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use super::history::restore_instrument_through;
use super::*;
use crate::resources::{ScopedTo, Undecoded};
use crate::surface::{SlotChange, SurfaceKind};

/// What the caller must do with a verb's result beyond relaying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallKind {
    /// Nothing: the verb only read.
    Read,
    /// The verb edited an existing document: stage and plan `source`.
    Edit { source: String },
    /// The verb wrote a document that did not exist: allow a fresh file at `source`.
    Create { source: String },
}

/// A verb's answer as the wire carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct Called {
    pub output: Value,
    pub summary: String,
    pub kind: CallKind,
}

fn read<A>(_: &A) -> CallKind {
    CallKind::Read
}

fn run<A, T>(
    args: Value,
    kind: impl FnOnce(&A) -> CallKind,
    verb: impl FnOnce(&A) -> Result<Answer<T>, Refusal>,
) -> Result<Called, Refusal>
where
    A: DeserializeOwned,
    T: Serialize,
{
    let args: A = serde_json::from_value(args).map_err(|e| Refusal::new(e.to_string()))?;
    let kind = kind(&args);
    let answer = verb(&args)?;
    let output = serde_json::to_value(answer.output).map_err(|e| Refusal::new(e.to_string()))?;
    Ok(Called {
        output,
        summary: answer.summary,
        kind,
    })
}

/// A file a call's arguments make the server read or write, and how its name is spelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    /// A document, spelled as the store spells one (`canonical(name, None)`).
    Document(String),
    /// A resource or nested reference written into `document`, spelled relative to it
    /// (`canonical(name, Some(canonical(document, None)))`).
    Reference { document: String, name: String },
}

/// How the edit verb `tool` changes a mixer's channel slots, or a channel's address, given `args`,
/// in order: the moves the binds on those slots follow. Empty for a verb that changes no slot, and
/// for arguments that verb would refuse.
pub(crate) fn slot_changes(tool: &str, args: &Value) -> Vec<SlotChange> {
    fn parsed<A: DeserializeOwned>(args: &Value) -> Option<A> {
        A::deserialize(args).ok()
    }
    let step = match tool {
        "set_instrument_channel_slot" => parsed(args).map(BatchStep::SetInstrumentChannelSlot),
        "remove_instrument_channel_slot" => {
            parsed(args).map(BatchStep::RemoveInstrumentChannelSlot)
        }
        "move_instrument_channel_slot" => parsed(args).map(BatchStep::MoveInstrumentChannelSlot),
        "rename_instrument_node" => parsed(args).map(BatchStep::RenameInstrumentNode),
        "remove_instrument_node" => parsed(args).map(BatchStep::RemoveInstrumentNode),
        "edit_instrument_batch" => {
            let batch = parsed::<EditInstrumentBatch>(args);
            let steps = batch.iter().flat_map(|batch| &batch.steps);
            return steps.filter_map(slot_change).collect();
        }
        "remove_mixer_channel" => {
            let removed = parsed::<RemoveMixerChannel>(args);
            return (removed.into_iter())
                .map(|a| SlotChange::RemoveChannel { channel: a.channel })
                .collect();
        }
        _ => None,
    };
    step.as_ref().and_then(slot_change).into_iter().collect()
}

/// The files the non-engine roster verb `tool` would touch given `args`, or `None` when `tool` is
/// not one. Arguments that are not file names (node addresses, port paths, resource ids, a
/// restore's content hash) are never listed, and an argument that is missing or not a string is
/// left for [`call`] to refuse.
///
/// Beside [`call`] because the two lists of verbs must agree: a test holds every non-engine
/// roster verb to an arm here.
pub fn named_sources(tool: &str, args: &Value) -> Option<Vec<Named>> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    let document = || text("source").map(Named::Document).into_iter().collect();
    let with_reference = |key: &str| {
        let mut named: Vec<Named> = document();
        if let (Some(document), Some(name)) = (text("source"), text(key)) {
            named.push(Named::Reference { document, name });
        }
        named
    };
    Some(match tool {
        "describe_operators" => Vec::new(),
        "encapsulate_instrument_nodes" => ["source", "patch_source"]
            .into_iter()
            .filter_map(|key| text(key).map(Named::Document))
            .collect(),
        "copy_instrument" => ["from", "to"]
            .into_iter()
            .filter_map(|key| text(key).map(Named::Document))
            .collect(),
        "copy_instrument_to_editable" => ["source", "to"]
            .into_iter()
            .filter_map(|key| text(key).map(Named::Document))
            .collect(),
        "add_instrument_resource" | "set_instrument_resource" => with_reference("resource_source"),
        "restore_instrument" => {
            let beside = args.get("beside").and_then(Value::as_array);
            let others = (beside.into_iter().flatten())
                .filter_map(|other| other.get("source")?.as_str())
                .map(|source| Named::Document(source.to_string()));
            document().into_iter().chain(others).collect()
        }
        "edit_instrument_batch" => {
            let mut named: Vec<Named> = document();
            let steps = args.get("steps").and_then(Value::as_array);
            for step in steps.into_iter().flatten() {
                let verb = step.get("verb").and_then(Value::as_str);
                let (Some(verb), Some(mut step)) = (verb, step.as_object().cloned()) else {
                    continue;
                };
                step.remove("verb");
                if let Some(source) = args.get("source") {
                    step.insert("source".into(), source.clone());
                }
                for name in named_sources(verb, &Value::Object(step))
                    .into_iter()
                    .flatten()
                {
                    if !named.contains(&name) {
                        named.push(name);
                    }
                }
            }
            named
        }
        "describe_instrument"
        | "validate_instrument"
        | "describe_boundary"
        | "wire_compatibility"
        | "read_instrument"
        | "read_instrument_tree"
        | "new_instrument"
        | "set_instrument_name"
        | "set_instrument_description"
        | "add_instrument_node"
        | "remove_instrument_node"
        | "rename_instrument_node"
        | "replace_instrument_node"
        | "replace_instrument_nodes_with_subpatch"
        | "add_instrument_channel"
        | "set_instrument_channel_slot"
        | "remove_instrument_channel_slot"
        | "move_instrument_channel_slot"
        | "set_instrument_channel_slot_input"
        | "set_instrument_node_description"
        | "set_instrument_input"
        | "set_instrument_inputs_by_intent"
        | "wire_instrument_input"
        | "unwire_instrument_input"
        | "set_instrument_constant"
        | "remove_instrument_constant"
        | "add_instrument_interface_input"
        | "add_instrument_interface_output"
        | "remove_instrument_interface_input"
        | "remove_instrument_interface_output"
        | "set_instrument_interface_input_meta"
        | "set_instrument_interface_output_meta"
        | "clear_instrument_interface_meta"
        | "wire_instrument_interface_output"
        | "remove_instrument_resource"
        | "set_instrument_layout"
        | "describe_instrument_surface"
        | "set_instrument_surface_control"
        | "remove_instrument_surface_control"
        | "place_instrument_surface_control"
        | "set_instrument_surface_cols"
        | "describe_instrument_mixer_surface"
        | "set_instrument_mixer_surface"
        | "describe_mixer"
        | "new_mixer"
        | "add_mixer_channel"
        | "remove_mixer_channel"
        | "set_mixer_route"
        | "wire_mixer_ports"
        | "unwire_mixer_ports"
        | "set_mixer_main_width"
        | "add_mixer_source"
        | "remove_mixer_source" => document(),
        _ => return None,
    })
}

/// Run the non-engine roster verb `tool` with JSON `args` against `store`.
///
/// Refuses an engine verb (the engine serves those), a name the roster does not carry, and
/// arguments that do not deserialize into the verb's argument struct.
pub fn call<R: Resources>(
    tool: &str,
    args: Value,
    store: &DocumentHistory<R>,
) -> Result<Called, Refusal> {
    call_scoped(tool, args, store, None)
}

/// The documents a call acts on, as the caller spelled them, and where the first of them, the one
/// whose references a load resolves, lives as the store resolves it.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'a> {
    pub documents: &'a [String],
    pub origin: &'a str,
}

/// [`call`] over a store shared by many documents, scoped to the one `scope` names, so that
/// document's own references resolve beside it rather than from wherever the store's base is.
pub fn call_scoped<R: Resources>(
    tool: &str,
    args: Value,
    store: &DocumentHistory<R>,
    scope: Option<Scope<'_>>,
) -> Result<Called, Refusal> {
    call_across(tool, args, store, scope, false)
}

/// [`call_scoped`], where `across_roots` makes a `copy_instrument` one between two library roots
/// the store searches in order, which need not keep the copy beside the original.
pub(crate) fn call_across<R: Resources>(
    tool: &str,
    args: Value,
    store: &DocumentHistory<R>,
    scope: Option<Scope<'_>>,
    across_roots: bool,
) -> Result<Called, Refusal> {
    let history: &dyn Resources = store;
    let scoped = scope.map(|scope| ScopedTo {
        store: history,
        documents: scope.documents,
        origin: scope.origin,
    });
    let res: &dyn Resources = match &scoped {
        Some(scoped) => scoped,
        None => history,
    };
    macro_rules! edit {
        ($args:ident, $ty:ty, $verb:ident) => {
            run::<$ty, _>(
                $args,
                |a| CallKind::Edit {
                    source: a.source.clone(),
                },
                |a| $verb(a, res),
            )
        };
    }
    // A surface edit writes the surface doc, not `source`: that doc is what the caller stages.
    macro_rules! surface_edit {
        ($args:ident, $ty:ty, $verb:ident) => {
            run::<$ty, _>(
                $args,
                |a| CallKind::Edit {
                    source: res
                        .surface_source(&res.canonical(&a.source, None), a.surface)
                        .unwrap_or_default(),
                },
                |a| $verb(a, res),
            )
        };
    }
    match tool {
        "describe_operators" => run::<DescribeOperators, _>(args, read, describe_operators),
        "describe_instrument" => {
            run::<DescribeInstrument, _>(args, read, |a| describe_instrument(a, &Undecoded(res)))
        }
        "validate_instrument" => {
            run::<ValidateInstrument, _>(args, read, |a| validate_instrument(a, res))
        }
        "describe_boundary" => {
            run::<DescribeBoundary, _>(args, read, |a| describe_boundary(a, &Undecoded(res)))
        }
        "wire_compatibility" => {
            run::<WireCompatibility, _>(args, read, |a| wire_compatibility(a, res))
        }
        "read_instrument" => run::<ReadInstrument, _>(args, read, |a| read_instrument(a, res)),
        "read_instrument_tree" => {
            run::<ReadInstrumentTree, _>(args, read, |a| read_instrument_tree(a, res))
        }

        "new_instrument" => run::<NewInstrument, _>(
            args,
            |a| CallKind::Create {
                source: a.source.clone(),
            },
            |a| new_instrument(a, res),
        ),
        "copy_instrument" => run::<CopyInstrument, _>(
            args,
            |a| CallKind::Create {
                source: a.to.clone(),
            },
            |a| match across_roots {
                true => copy_instrument_rooted(a, res),
                false => copy_instrument(a, res),
            },
        ),
        "restore_instrument" => run::<RestoreInstrument, _>(
            args,
            |a| CallKind::Edit {
                source: a.source.clone(),
            },
            |a| restore_instrument_through(a, store, res),
        ),

        "set_instrument_name" => edit!(args, SetInstrumentName, set_instrument_name),
        "set_instrument_description" => {
            edit!(args, SetInstrumentDescription, set_instrument_description)
        }
        "add_instrument_node" => edit!(args, AddInstrumentNode, add_instrument_node),
        "remove_instrument_node" => edit!(args, RemoveInstrumentNode, remove_instrument_node),
        "rename_instrument_node" => edit!(args, RenameInstrumentNode, rename_instrument_node),
        "replace_instrument_node" => {
            edit!(args, ReplaceInstrumentNode, replace_instrument_node)
        }
        "encapsulate_instrument_nodes" => edit!(
            args,
            EncapsulateInstrumentNodes,
            encapsulate_instrument_nodes
        ),
        "replace_instrument_nodes_with_subpatch" => edit!(
            args,
            ReplaceInstrumentNodesWithSubpatch,
            replace_instrument_nodes_with_subpatch
        ),
        "add_instrument_channel" => edit!(args, AddInstrumentChannel, add_instrument_channel),
        "set_instrument_channel_slot" => {
            edit!(args, SetInstrumentChannelSlot, set_instrument_channel_slot)
        }
        "remove_instrument_channel_slot" => edit!(
            args,
            RemoveInstrumentChannelSlot,
            remove_instrument_channel_slot
        ),
        "move_instrument_channel_slot" => edit!(
            args,
            MoveInstrumentChannelSlot,
            move_instrument_channel_slot
        ),
        "set_instrument_channel_slot_input" => edit!(
            args,
            SetInstrumentChannelSlotInput,
            set_instrument_channel_slot_input
        ),
        "set_instrument_node_description" => edit!(
            args,
            SetInstrumentNodeDescription,
            set_instrument_node_description
        ),
        "set_instrument_input" => edit!(args, SetInstrumentInput, set_instrument_input),
        "set_instrument_inputs_by_intent" => edit!(
            args,
            SetInstrumentInputsByIntent,
            set_instrument_inputs_by_intent
        ),
        "wire_instrument_input" => edit!(args, WireInstrumentInput, wire_instrument_input),
        "unwire_instrument_input" => {
            edit!(args, UnwireInstrumentInput, unwire_instrument_input)
        }
        "set_instrument_constant" => {
            edit!(args, SetInstrumentConstant, set_instrument_constant)
        }
        "remove_instrument_constant" => {
            edit!(args, RemoveInstrumentConstant, remove_instrument_constant)
        }
        "add_instrument_interface_input" => edit!(
            args,
            AddInstrumentInterfaceInput,
            add_instrument_interface_input
        ),
        "add_instrument_interface_output" => edit!(
            args,
            AddInstrumentInterfaceOutput,
            add_instrument_interface_output
        ),
        "remove_instrument_interface_input" => edit!(
            args,
            RemoveInstrumentInterfacePipe,
            remove_instrument_interface_input
        ),
        "remove_instrument_interface_output" => edit!(
            args,
            RemoveInstrumentInterfacePipe,
            remove_instrument_interface_output
        ),
        "set_instrument_interface_input_meta" => edit!(
            args,
            SetInstrumentInterfaceInputMeta,
            set_instrument_interface_input_meta
        ),
        "set_instrument_interface_output_meta" => edit!(
            args,
            SetInstrumentInterfaceOutputMeta,
            set_instrument_interface_output_meta
        ),
        "clear_instrument_interface_meta" => edit!(
            args,
            ClearInstrumentInterfaceMeta,
            clear_instrument_interface_meta
        ),
        "wire_instrument_interface_output" => edit!(
            args,
            WireInstrumentInterfaceOutput,
            wire_instrument_interface_output
        ),
        "add_instrument_resource" => {
            edit!(args, AddInstrumentResource, add_instrument_resource)
        }
        "remove_instrument_resource" => {
            edit!(args, RemoveInstrumentResource, remove_instrument_resource)
        }
        "set_instrument_resource" => {
            edit!(args, SetInstrumentResource, set_instrument_resource)
        }
        "set_instrument_layout" => edit!(args, SetInstrumentLayout, set_instrument_layout),
        "edit_instrument_batch" => edit!(args, EditInstrumentBatch, edit_instrument_batch),

        "describe_instrument_surface" => {
            run::<DescribeInstrumentSurface, _>(args, read, |a| describe_instrument_surface(a, res))
        }
        "set_instrument_surface_control" => surface_edit!(
            args,
            SetInstrumentSurfaceControl,
            set_instrument_surface_control
        ),
        "remove_instrument_surface_control" => surface_edit!(
            args,
            RemoveInstrumentSurfaceControl,
            remove_instrument_surface_control
        ),
        "place_instrument_surface_control" => surface_edit!(
            args,
            PlaceInstrumentSurfaceControl,
            place_instrument_surface_control
        ),
        "set_instrument_surface_cols" => {
            surface_edit!(args, SetInstrumentSurfaceCols, set_instrument_surface_cols)
        }
        "describe_mixer" => run::<DescribeMixer, _>(args, read, |a| describe_mixer(a, res)),
        "describe_instrument_mixer_surface" => {
            run::<DescribeInstrumentMixerSurface, _>(args, read, |a| {
                describe_instrument_mixer_surface(a, res)
            })
        }
        "set_instrument_mixer_surface" => run::<SetInstrumentMixerSurface, _>(
            args,
            |a| CallKind::Edit {
                source: res
                    .surface_source(&res.canonical(&a.source, None), SurfaceKind::Mixer)
                    .unwrap_or_default(),
            },
            |a| set_instrument_mixer_surface(a, res),
        ),

        "new_mixer" => run::<NewMixer, _>(
            args,
            |a| CallKind::Create {
                source: a.source.clone(),
            },
            |a| new_mixer(a, res),
        ),
        "copy_instrument_to_editable" => run::<CopyInstrumentToEditable, _>(
            args,
            |a| CallKind::Create {
                source: a.to.clone(),
            },
            |a| copy_instrument_to_editable(a, res),
        ),
        "add_mixer_channel" => edit!(args, AddMixerChannel, add_mixer_channel),
        "remove_mixer_channel" => edit!(args, RemoveMixerChannel, remove_mixer_channel),
        "set_mixer_route" => edit!(args, SetMixerRoute, set_mixer_route),
        "wire_mixer_ports" => edit!(args, WireMixerPorts, wire_mixer_ports),
        "unwire_mixer_ports" => edit!(args, UnwireMixerPorts, unwire_mixer_ports),
        "set_mixer_main_width" => edit!(args, SetMixerMainWidth, set_mixer_main_width),
        "add_mixer_source" => edit!(args, AddMixerSource, add_mixer_source),
        "remove_mixer_source" => edit!(args, RemoveMixerSource, remove_mixer_source),

        "send_live_controls"
        | "get_engine_status"
        | "get_current_instrument"
        | "get_engine_diagnostics"
        | "get_engine_meters"
        | "open_instrument"
        | "list_instruments" => Err(Refusal::new(format!(
            "`{tool}` is an engine verb, not served by call"
        ))),
        other => Err(Refusal::new(format!("unknown tool `{other}`"))),
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::string::ToString;
    use alloc::vec;
    use core::cell::RefCell;

    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct MemoryStore {
        texts: RefCell<BTreeMap<String, String>>,
    }

    impl Resources for MemoryStore {
        fn read_samples(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            Err(ResolveError::NotFound(source.to_string()))
        }

        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            self.texts
                .borrow()
                .get(source)
                .cloned()
                .ok_or_else(|| ResolveError::NotFound(source.to_string()))
        }

        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            self.texts
                .borrow_mut()
                .insert(source.to_string(), text.to_string());
            Ok(())
        }

        fn canonical(&self, source: &str, _referrer: Option<&str>) -> String {
            source.to_string()
        }
    }

    fn store_with_doc_at_a() -> DocumentHistory<MemoryStore> {
        let store = DocumentHistory::new(MemoryStore::default());
        let made = call(
            "new_instrument",
            json!({"source": "a", "name": "t"}),
            &store,
        )
        .expect("a seed document");
        assert_eq!(made.output["written"], true, "{:?}", made.output);
        store
    }

    #[test]
    fn an_engine_verb_names_no_sources() {
        assert_eq!(named_sources("open_instrument", &json!({})), None);
    }

    #[test]
    fn named_sources_lists_files_and_not_addresses_ports_or_hashes() {
        let doc = |s: &str| Named::Document(s.to_string());
        let args = json!({"source": "a.json", "from": "/osc", "to": "/osc2"});
        assert_eq!(
            named_sources("rename_instrument_node", &args),
            Some(vec![doc("a.json")])
        );
        assert_eq!(
            named_sources(
                "restore_instrument",
                &json!({"source": "a.json", "to": "00c0ffee"})
            ),
            Some(vec![doc("a.json")])
        );
        assert_eq!(
            named_sources(
                "restore_instrument",
                &json!({"source": "a.json", "to": "00c0ffee", "expect": "0ff1ce",
                        "beside": [{"source": "surfaces/a.json", "to": "1", "expect": "2"}]})
            ),
            Some(vec![doc("a.json"), doc("surfaces/a.json")])
        );
        assert_eq!(
            named_sources("copy_instrument", &json!({"from": "a", "to": "b"})),
            Some(vec![doc("a"), doc("b")])
        );
        assert_eq!(
            named_sources(
                "add_instrument_resource",
                &json!({"source": "a.json", "id": "k", "resource_source": "k.wav"})
            ),
            Some(vec![
                doc("a.json"),
                Named::Reference {
                    document: "a.json".into(),
                    name: "k.wav".into()
                }
            ])
        );
    }

    #[test]
    fn a_batch_names_its_document_and_each_reference_a_step_writes() {
        let args = json!({"source": "a.json", "steps": [
            {"verb": "add_instrument_node", "address": "/k", "type": "oscillator"},
            {"verb": "add_instrument_resource", "id": "k", "resource_source": "k.wav"}
        ]});
        assert_eq!(
            named_sources("edit_instrument_batch", &args),
            Some(vec![
                Named::Document("a.json".into()),
                Named::Reference {
                    document: "a.json".into(),
                    name: "k.wav".into()
                }
            ])
        );
    }

    #[test]
    fn a_batch_step_takes_neither_source_nor_expect() {
        let store = store_with_doc_at_a();
        for key in ["source", "expect"] {
            let mut step = json!({"verb": "set_instrument_name", "name": "x"});
            step[key] = json!("a");
            let refusal = call(
                "edit_instrument_batch",
                json!({"source": "a", "steps": [step]}),
                &store,
            )
            .unwrap_err();
            assert!(
                refusal
                    .message
                    .contains(&format!("a step takes no `{key}`")),
                "{refusal}"
            );
        }
    }

    #[test]
    fn a_step_that_describes_no_edit_is_named_by_index_and_verb() {
        let store = store_with_doc_at_a();
        let refusal = call(
            "edit_instrument_batch",
            json!({"source": "a", "steps": [
                {"verb": "wire_instrument_input", "address": "/x", "input": "i", "from": "/y"},
                {"verb": "wire_instrument_input", "address": "/x", "input": "i"}
            ]}),
            &store,
        )
        .unwrap_err();
        assert!(
            refusal
                .message
                .starts_with("step 1 (wire_instrument_input): missing field `from`"),
            "{refusal}"
        );
    }

    #[test]
    fn a_batch_step_round_trips_through_its_wire_form() {
        let step = json!({"verb": "wire_instrument_input", "address": "/amp", "input": "a",
                          "from": "/osc"});
        let parsed: BatchStep = serde_json::from_value(step.clone()).unwrap();
        assert_eq!(parsed.verb(), "wire_instrument_input");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), step);
    }

    #[test]
    fn a_batch_lands_as_one_edit() {
        let store = store_with_doc_at_a();
        let called = call(
            "edit_instrument_batch",
            json!({"source": "a", "steps": [
                {"verb": "set_instrument_name", "name": "x"},
                {"verb": "set_instrument_description", "description": "y"}
            ]}),
            &store,
        )
        .unwrap();
        assert_eq!(called.kind, CallKind::Edit { source: "a".into() });
        assert_eq!(called.output["written"], true, "{:?}", called.output);
    }

    #[test]
    fn a_refused_step_is_named_by_index_and_verb() {
        let store = store_with_doc_at_a();
        let refusal = call(
            "edit_instrument_batch",
            json!({"source": "a", "steps": [
                {"verb": "set_instrument_name", "name": "x"},
                {"verb": "set_instrument_inputs_by_intent", "word": "warmer", "section": "nope"}
            ]}),
            &store,
        )
        .unwrap_err();
        assert!(
            refusal
                .message
                .starts_with("step 1 (set_instrument_inputs_by_intent): `nope`"),
            "{refusal}"
        );
    }

    #[test]
    fn engine_contract_is_refused() {
        let store = DocumentHistory::new(MemoryStore::default());
        let refusal = call("open_instrument", json!({}), &store).unwrap_err();
        assert!(refusal.message.contains("not served by call"), "{refusal}");
    }

    #[test]
    fn unknown_and_unlisted_names_are_refused() {
        let store = DocumentHistory::new(MemoryStore::default());
        for name in ["no_such_verb", "hash_instrument"] {
            let refusal = call(name, json!({}), &store).unwrap_err();
            assert!(refusal.message.contains("unknown tool"), "{refusal}");
        }
    }

    #[test]
    fn edit_is_classified_with_its_source() {
        let store = store_with_doc_at_a();
        let called = call(
            "set_instrument_name",
            json!({"source": "a", "name": "x"}),
            &store,
        )
        .unwrap();
        assert_eq!(called.kind, CallKind::Edit { source: "a".into() });
        assert_eq!(called.output["written"], true);
    }

    #[test]
    fn create_is_classified() {
        let store = DocumentHistory::new(MemoryStore::default());
        let called = call(
            "new_instrument",
            json!({"source": "b", "name": "t"}),
            &store,
        )
        .unwrap();
        assert_eq!(called.kind, CallKind::Create { source: "b".into() });
    }

    #[test]
    fn copy_is_a_create_at_its_destination() {
        let store = store_with_doc_at_a();
        let called = call("copy_instrument", json!({"from": "a", "to": "c"}), &store).unwrap();
        assert_eq!(called.kind, CallKind::Create { source: "c".into() });
    }

    #[test]
    fn a_read_is_classified_read() {
        let store = store_with_doc_at_a();
        let called = call("validate_instrument", json!({"source": "a"}), &store).unwrap();
        assert_eq!(called.kind, CallKind::Read);
    }

    #[test]
    fn malformed_arguments_carry_serdes_message() {
        let store = DocumentHistory::new(MemoryStore::default());
        let refusal = call("set_instrument_name", json!({"source": 3}), &store).unwrap_err();
        assert!(refusal.message.contains("invalid type"), "{refusal}");
    }
}
