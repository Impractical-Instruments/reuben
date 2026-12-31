//! Pure introspection for the Patcher skill and every conversational door: `describe` the
//! operator set (full port objects, or the compact signature-line mode `describe_compact`),
//! `describe_patch` a nested instrument's boundary, `validate` an instrument without touching
//! audio hardware, and project an instrument's `library_index_line` — the generated library
//! index's signature line.

use crate::contract::{Diag, Report};
use crate::describe::{describe_boundary, BoundaryPortDesc};
use crate::format::{
    channel_face_rule, doc_value, is_chain_audio, load_instrument, load_instrument_doc,
    pipe_descriptor, ChannelPort, DocValue, InputPipeDoc, LoadError, LoadErrors, LoadWarning,
    Loaded, NormalizedDoc, PipeDefault, SlotPorts, CHANNEL, STRIP,
};
use crate::resources::ResourceResolver;
use reuben_core::descriptor::{Curve, Descriptor, Port, PortType};
use reuben_core::operators::voicer;
use reuben_core::plan::{InputChannelReason, Plan, PlanError, PortPosition};
use reuben_core::registry::Registry;
use reuben_core::AudioConfig;

use serde::Serialize;

/// One operator's self-description, flattened from its descriptor for agent grounding.
#[derive(Debug, Clone, Serialize)]
pub struct OperatorInfo {
    pub type_name: String,
    /// The whole input surface as one list: runtime inputs first, then plan-time `Constant` ports
    /// marked `constant: true`. There is no separate `params`/`enums`/`constants` split — a port's
    /// `kind` and its optional metadata already say whether it is a scalar, integer, or enum.
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
}

/// One port, flattened for agent grounding. Inputs and outputs share this shape;
/// a plan-time `Constant` is just an input with `constant: true`
/// — an immutable port set in a node's `config` block, never wired in `inputs`. Optional metadata
/// appears only where the port's type carries it: `default`/`min`/`max`/`unit`/`curve` for a swept
/// scalar, `default`/`min`/`max` for an integer, `default`/`variants` for an enum.
#[derive(Debug, Clone, Serialize)]
pub struct PortInfo {
    pub name: String,
    /// The port's type as the glossary's word: `"value"` (a held `f32` Value),
    /// `"signal"` (a dense `f32_buffer` Signal), `"int"`, `"enum"`, `"message"` (Note),
    /// `"harmony"` (Harmony), `"vocab"`, or `"string"`. The two numeric kinds are one wiring
    /// family with a single implicit bridge: `value` → `signal` materializes;
    /// the reverse is a hard error.
    pub kind: String,
    /// A plan-time `Constant`: set in the node's `config` block, not wired in `inputs`.
    /// Omitted (false) for an ordinary runtime input or any output.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub constant: bool,
    /// Unwired default: a number for a scalar/integer control, the variant symbol for an enum.
    /// Omitted for a port with no settable default (audio buffers, `Note`/`Harmony`, outputs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub unit: String,
    /// `"linear"` or `"exponential"` for a swept scalar; omitted for non-scalar ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curve: Option<String>,
    /// The ordered enum choices; empty for non-enum ports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
    /// Boundary-only: the logical channel a signal pipe binds — the input channel
    /// an input pipe reads, or the master channel an output pipe feeds, when the instrument is
    /// played at top level. Omitted for unbound pipes and operator ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
}

fn port_kind(ty: &PortType) -> &'static str {
    match ty {
        // The two numeric port forms — Value vs Signal — wire one way only.
        PortType::F32 => "value",
        PortType::F32Buffer => "signal",
        PortType::Vocab { name: "Note", .. } => "message",
        PortType::Vocab {
            name: "Harmony", ..
        } => "harmony",
        PortType::Vocab {
            enum_meta: Some(_), ..
        } => "enum",
        PortType::Vocab { .. } => "vocab",
        PortType::I32 { .. } => "int",
        PortType::Str { .. } => "string",
        // The type-agnostic pass-through — any Arg, the `osc_out` sink's input.
        PortType::Arg => "arg",
    }
}

/// Widen an `f32` to `f64` without exposing binary-fraction noise: round-trip through the `f32`'s
/// own shortest decimal so `0.2_f32` serializes as `0.2`, not `0.20000000298…` (the naive `as f64`).
pub(crate) fn widen(v: f32) -> f64 {
    v.to_string().parse().unwrap_or(v as f64)
}

pub(crate) fn curve(c: Curve) -> &'static str {
    match c {
        Curve::Linear => "linear",
        Curve::Exponential => "exponential",
    }
}

impl PortInfo {
    /// Flatten one [`Port`] into its agent-facing view, reading whatever metadata its type carries:
    /// the scalar [`F32Meta`](reuben_core::descriptor::F32Meta) on `Port::meta`, or the integer
    /// range / enum variants embedded in the [`PortType`]. `constant` marks a plan-time
    /// [`Constant`](Descriptor::constants) so the consumer routes it to `config`.
    fn from_port(p: &Port, constant: bool) -> Self {
        let mut info = PortInfo {
            name: p.name.to_string(),
            kind: port_kind(&p.ty).to_string(),
            constant,
            default: None,
            min: None,
            max: None,
            unit: String::new(),
            curve: None,
            variants: Vec::new(),
            channel: None,
        };
        // Scalar control: a materialized `f32` input owns its range/curve/default in `meta`.
        if let Some(m) = &p.meta {
            info.default = Some(serde_json::json!(widen(m.default)));
            info.min = Some(widen(m.min));
            info.max = Some(widen(m.max));
            info.unit = m.unit.to_string();
            info.curve = Some(curve(m.curve).to_string());
        }
        // Type-embedded metadata: an integer's range or an enum's named choices.
        match &p.ty {
            PortType::I32 { meta: Some(m) } => {
                info.default = Some(serde_json::json!(m.default));
                info.min = Some(m.min as f64);
                info.max = Some(m.max as f64);
            }
            PortType::Vocab {
                enum_meta: Some(e), ..
            } => {
                info.default = Some(serde_json::json!(e.default_symbol()));
                info.variants = e.variants.iter().map(|v| v.to_string()).collect();
            }
            _ => {}
        }
        info
    }
}

impl PortInfo {
    /// This input's fragment of a compact [`signature`](OperatorInfo::signature) line
    /// `name:kind`, then only the metadata the port actually carries —
    /// `[variants]` for an enum, unit, `exp` for an exponential curve (linear is unmarked),
    /// `lo..hi`, `=default`. The `±1e6` "effectively unbounded" sentinel range
    /// ([`reuben_contract::NUMBER_MIN`]/[`NUMBER_MAX`](reuben_contract::NUMBER_MAX)) is
    /// suppressed — it states no authoring intent, and it would swamp the listing (every bare
    /// math operand carries it). Everything is read off the same flattened fields the full
    /// JSON view serializes, so the two modes cannot disagree about a port.
    pub fn signature_fragment(&self) -> String {
        let mut s = format!("{}:{}", self.name, self.kind);
        if !self.variants.is_empty() {
            s.push_str(&format!("[{}]", self.variants.join(",")));
        }
        if !self.unit.is_empty() {
            s.push_str(&format!(" {}", self.unit));
        }
        if self.curve.as_deref() == Some("exponential") {
            s.push_str(" exp");
        }
        if let (Some(min), Some(max)) = (self.min, self.max) {
            let unbounded = min == f64::from(reuben_contract::NUMBER_MIN)
                && max == f64::from(reuben_contract::NUMBER_MAX);
            if !unbounded {
                s.push_str(&format!(" {min}..{max}"));
            }
        }
        if let Some(d) = &self.default {
            match d {
                // An enum default is its variant symbol — render it bare, not `"quoted"`.
                serde_json::Value::String(symbol) => s.push_str(&format!("={symbol}")),
                // A numeric default renders shortest (`440`, not JSON's `440.0`).
                other => match other.as_f64() {
                    Some(f) => s.push_str(&format!("={f}")),
                    None => s.push_str(&format!("={other}")),
                },
            }
        }
        s
    }
}

impl OperatorInfo {
    /// This operator's compact one-line signature, e.g.
    /// `filter(audio:signal, cutoff:signal Hz exp 20..20000=1000, …) -> audio:signal`. Runtime
    /// inputs come first; plan-time constants group under `config:` (they are set in the node's
    /// `config` block, never wired); resource slots group under `res:`; a pure sink renders with
    /// no arrow. Outputs render bare `name:kind` — what wiring needs; an output's range/default
    /// metadata is not an authoring lever, and full describe stays the zoom for it. Notation is
    /// keyed by [`COMPACT_DESCRIBE_LEGEND`]. Rendered from the same flattened view as the full
    /// JSON mode — one source, two projections.
    pub fn signature(&self) -> String {
        let group = |constant: bool| -> Vec<String> {
            self.inputs
                .iter()
                .filter(|p| p.constant == constant)
                .map(PortInfo::signature_fragment)
                .collect()
        };
        let mut groups: Vec<String> = Vec::new();
        let inputs = group(false);
        if !inputs.is_empty() {
            groups.push(inputs.join(", "));
        }
        let constants = group(true);
        if !constants.is_empty() {
            groups.push(format!("config: {}", constants.join(", ")));
        }
        if !self.resources.is_empty() {
            groups.push(format!("res: {}", self.resources.join(", ")));
        }
        let mut s = format!("{}({})", self.type_name, groups.join("; "));
        if !self.outputs.is_empty() {
            let outputs: Vec<String> = self
                .outputs
                .iter()
                .map(|p| format!("{}:{}", p.name, p.kind))
                .collect();
            s.push_str(&format!(" -> {}", outputs.join(", ")));
        }
        s
    }

    fn from_descriptor(d: &Descriptor) -> Self {
        // One input surface: runtime inputs, then plan-time constants.
        let mut inputs: Vec<PortInfo> = d
            .inputs
            .iter()
            .map(|p| PortInfo::from_port(p, false))
            .collect();
        inputs.extend(d.constants.iter().map(|p| PortInfo::from_port(p, true)));
        OperatorInfo {
            type_name: d.type_name.to_string(),
            inputs,
            outputs: d
                .outputs
                .iter()
                .map(|p| PortInfo::from_port(p, false))
                .collect(),
            resources: d.resources.iter().map(|r| r.name.to_string()).collect(),
        }
    }
}

/// Describe the operator set: `which = None` lists every registered operator (deterministic
/// order), `Some(name)` returns just that one — erroring if the registry has no such type.
pub fn describe(registry: &Registry, which: Option<&str>) -> Result<Vec<OperatorInfo>, String> {
    match which {
        None => Ok(registry
            .entries()
            .map(|e| OperatorInfo::from_descriptor(&e.descriptor))
            .collect()),
        Some(name) => match registry.get(name) {
            Some(e) => Ok(vec![OperatorInfo::from_descriptor(&e.descriptor)]),
            None => Err(format!("unknown operator type {name:?}")),
        },
    }
}

/// The one-line notation key for the compact describe listing. Consumers that ship
/// the listing as standalone grounding (the web build's bundled prefix, the CLI's human view)
/// prepend this line so the notation is self-describing; consumers with their own prose home for
/// it (an MCP tool description) may carry the gist there instead.
pub const COMPACT_DESCRIBE_LEGEND: &str = "One line per operator: \
name(inputs; config: constants; res: resource-slots) -> outputs. Each port is name:kind, an enum \
lists [variants], a numeric port appends unit, exp (exponential curve; linear unmarked), lo..hi, \
=default. config: ports are plan-time constants set in the node's `config` block, never wired; \
res: slots name `resources` entries the node binds. Describe one operator by name for full detail.";

/// Compact describe — a generated mode of the verb: the
/// same registry truth as [`describe`], projected to one [`signature`](OperatorInfo::signature)
/// line per operator instead of full port objects. It delegates to [`describe`] and renders its
/// flattened view, so the two modes cannot list different operator sets — a new operator appears
/// in both by construction (never a hand-written digest). Full describe remains the
/// in-session zoom tool; this is the listing sized to fit a bundled prefix.
pub fn describe_compact(registry: &Registry, which: Option<&str>) -> Result<Vec<String>, String> {
    Ok(describe(registry, which)?
        .iter()
        .map(OperatorInfo::signature)
        .collect())
}

/// A nested instrument's synthesized boundary, described **as if it
/// were an Operator**: one [`PortInfo`] per `interface` name — an input pipe from its own declared
/// type/range/default, an output pipe inheriting type and metadata from the internal port feeding
/// it plus optional min/max range overrides (a subset of that port's range). Both carry the entry's
/// presentational fields (label/unit/widget). This is the introspection view of the boundary face a
/// `subpatch` node presents.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PatchBoundary {
    /// The document's `instrument` name.
    pub instrument: String,
    pub inputs: Vec<PortInfo>,
    pub outputs: Vec<PortInfo>,
    /// Declared boundary ports whose internal target went dark this load (an unavailable
    /// nested child) — real ports the description can't type.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dark_inputs: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dark_outputs: Vec<String>,
    /// Non-fatal load warnings (unresolved resources etc.), advisory as in `validate` and
    /// localized the same way: each carries the offending node when the loader
    /// named one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Diag>,
    /// The inputs a Voicer hosting this document as its voice forwards, by name
    /// ([`voicer::forwarded_inputs`]). Read by the views that list a Voicer's ports; not part of
    /// the boundary itself.
    #[serde(skip)]
    pub forwarded: Vec<String>,
}

impl PatchBoundary {
    /// No boundary port of any kind — typed or dark, either direction. The instrument nests but
    /// exposes nothing to wire. Kept here (not at a call site) so a fifth port collection
    /// can't be forgotten by one of the views.
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
            && self.outputs.is_empty()
            && self.dark_inputs.is_empty()
            && self.dark_outputs.is_empty()
    }
}

impl PortInfo {
    /// The introspection view of one core [`BoundaryPortDesc`]:
    /// [`describe_boundary`] already resolved each pipe (an input pipe's declared metadata, an
    /// output pipe's inherited-then-decorated metadata); this only maps its typed fields onto
    /// the flat agent-facing shape shared with operator ports.
    fn from_boundary(b: BoundaryPortDesc) -> Self {
        PortInfo {
            name: b.name,
            kind: port_kind(&b.ty).to_string(),
            constant: false,
            default: b.default.map(doc_value_json),
            min: b.min,
            max: b.max,
            unit: b.unit,
            curve: b.curve.map(|c| curve(c).to_string()),
            variants: b.variants,
            channel: b.channel,
        }
    }
}

impl PortInfo {
    /// An input pipe described from its own declaration: what [`describe_patch`] reports for it
    /// once the document loads, answerable when it does not.
    pub(crate) fn from_pipe(name: &str, pipe: &InputPipeDoc) -> Self {
        let mut info = match pipe_descriptor(name, pipe) {
            Ok(minted) => {
                let port = &minted.descriptor.inputs[0];
                let mut info = PortInfo::from_port(port, false);
                if let Some(arg) = &minted.seed {
                    info.default = Some(doc_value_json(doc_value(port, arg)));
                }
                info
            }
            // A declaration the loader refuses has no port to read, so this is the entry as
            // written — `kind` included, which is then the declared type and not a glossary word.
            Err(_) => PortInfo {
                name: String::new(),
                kind: pipe.ty.clone(),
                constant: false,
                default: pipe.default.clone().map(|d| match d {
                    PipeDefault::Number(n) => serde_json::json!(n),
                    PipeDefault::Symbol(s) => serde_json::json!(s),
                }),
                min: pipe.min,
                max: pipe.max,
                unit: String::new(),
                curve: pipe.curve.map(|c| curve(c.into()).to_string()),
                variants: Vec::new(),
                channel: None,
            },
        };
        info.name = name.to_string();
        if let Some(unit) = &pipe.unit {
            info.unit = unit.clone();
        }
        info.channel = pipe.channel;
        info
    }
}

fn doc_value_json(v: DocValue) -> serde_json::Value {
    match v {
        DocValue::Number(n) => serde_json::json!(n),
        DocValue::Symbol(s) => serde_json::json!(s),
    }
}

/// Describe an instrument document's boundary the way a host instrument will see it: load it
/// through the real engine path (parsed once), let core's
/// [`describe_boundary`] resolve each pipe (an input pipe from its own declared type/range, an
/// output pipe inheriting from the port feeding it plus optional min/max range overrides — both
/// decorated with the entry's `unit`; presentation lives in a surface doc), and
/// present each port as an operator-style [`PortInfo`]. `kind` is the pipe's `Arg`
/// type — declared on an input pipe, the feeding port's on an output. An instrument with no
/// `interface` yields empty port lists (it nests, but exposes nothing to wire).
pub fn describe_patch(
    json: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<PatchBoundary, String> {
    // Mint WITH the resolver (the same way `play` does): a v1 entry re-exporting a nested
    // child's boundary port migrates to the child's real pipe type; a resolver-less mint
    // would fall back to `"f32"` and this description would diverge from what the
    // engine actually loads.
    let doc =
        NormalizedDoc::from_json(json, registry, Some(resolver)).map_err(|e| e.to_string())?;
    let loaded = load_instrument_doc(&doc, registry, resolver).map_err(|e| e.to_string())?;
    let b = describe_boundary(&doc, &loaded);

    Ok(PatchBoundary {
        instrument: doc.into_inner().instrument,
        inputs: b.inputs.into_iter().map(PortInfo::from_boundary).collect(),
        outputs: b.outputs.into_iter().map(PortInfo::from_boundary).collect(),
        dark_inputs: b.dark_inputs,
        dark_outputs: b.dark_outputs,
        warnings: loaded.warnings.iter().map(Diag::from_warning).collect(),
        forwarded: (voicer::forwarded_inputs(&loaded.graph).iter())
            .map(|f| f.name.to_string())
            .collect(),
    })
}

impl ChannelPort for PortInfo {
    fn name(&self) -> &str {
        &self.name
    }
    fn is_audio(&self) -> bool {
        is_audio_port(&self.kind, self.min)
    }
}

/// Whether a port described as [`PortInfo`] by its `kind` and `min` is audio as a channel's chain
/// reads it: a signal with no declared range. Only a port with a numeric range carries `min`: an
/// input pipe that declares one, or an output fed from such a port.
pub fn is_audio_port(kind: &str, min: Option<f64>) -> bool {
    is_chain_audio(kind == port_kind(&PortType::F32Buffer), min.is_some())
}

/// The face a `channel` node shows, by the loader's [`channel_face_rule`], from its slots'
/// boundaries in slot order and its main width `channels` — for a view that describes slots one by
/// one. A name the strip holds is left on the face; the load reports it.
pub(crate) fn channel_boundary(
    registry: &Registry,
    slots: &[PatchBoundary],
    channels: usize,
) -> PatchBoundary {
    let mut face = PatchBoundary {
        instrument: CHANNEL.to_string(),
        ..PatchBoundary::default()
    };
    let Some(strip) = registry
        .get(STRIP)
        .map(|e| OperatorInfo::from_descriptor(&e.descriptor))
    else {
        return face;
    };
    let ports: Vec<SlotPorts<'_, PortInfo>> = (slots.iter())
        .map(|b| SlotPorts {
            inputs: &b.inputs,
            outputs: &b.outputs,
            dark_inputs: b.dark_inputs.iter().map(String::as_str).collect(),
            dark_outputs: b.dark_outputs.iter().map(String::as_str).collect(),
        })
        .collect();
    let rule = channel_face_rule(&ports, channels, |port, name| {
        let mut p = (strip.inputs.iter().chain(&strip.outputs))
            .find(|p| p.name == port)
            .unwrap_or_else(|| unreachable!("`{STRIP}` declares `{port}`"))
            .clone();
        p.name = name.to_string();
        p
    });
    face.inputs = rule.inputs;
    face.outputs = rule.outputs;
    if let Some(first) = slots.first() {
        face.dark_inputs = first.dark_inputs.clone();
    }
    if let Some(last) = slots.last() {
        face.dark_outputs = last.dark_outputs.clone();
    }
    face
}

/// One instrument's **library-index signature line**: name, recipe-role line, and
/// interface face —
///
/// ```text
/// kick-body — pitch-drop kick/tom body; gate-driven. (gate:f32=0, base:f32 Hz=48) → audio, active
/// ```
///
/// Projected mechanically from the document alone, through the real load path (the same
/// projection family as [`describe_patch`]): the role line is the top-level `doc` field's first
/// sentence (trusted for selection only, never for wiring), and the face is read
/// off the post-mint `interface` block — each input pipe's declared `type`/`unit`/`default`
/// (min/max/curve/channel stay in the full [`describe_patch`] view, the on-demand fallback),
/// then the output pipe names. A document that fails to load gets no line: the index never
/// vouches for an instrument the engine would refuse.
pub fn library_index_line(
    json: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Result<String, String> {
    // Mint + load exactly like `describe_patch`: migration rewrites v1 interface forms into
    // pipes, and the full load enforces the face the line advertises.
    let doc =
        NormalizedDoc::from_json(json, registry, Some(resolver)).map_err(|e| e.to_string())?;
    load_instrument_doc(&doc, registry, resolver).map_err(|e| e.to_string())?;

    let mut line = format!("{} —", doc.instrument);
    if let Some(role) = doc
        .doc
        .as_deref()
        .map(first_sentence)
        .filter(|s| !s.is_empty())
    {
        line.push(' ');
        line.push_str(&role);
    }

    let mut inputs: Vec<String> = Vec::new();
    let mut outputs: Vec<&str> = Vec::new();
    if let Some(iface) = doc.interface.as_ref() {
        for (name, entry) in &iface.inputs {
            // Post-mint, every input entry is a Pipe (the mint migrates or rejects v1 forms).
            let pipe = entry.pipe().expect("a minted input entry is a pipe");
            let mut part = format!("{name}:{}", pipe.ty);
            if let Some(unit) = pipe.unit.as_deref().filter(|u| !u.is_empty()) {
                part.push(' ');
                part.push_str(unit);
            }
            match &pipe.default {
                // `f64` Display is the shortest round-trip decimal: `48`, `0.4` — never `48.0`.
                Some(PipeDefault::Number(n)) => part.push_str(&format!("={n}")),
                Some(PipeDefault::Symbol(s)) => part.push_str(&format!("={s}")),
                None => {}
            }
            inputs.push(part);
        }
        outputs.extend(iface.outputs.keys().map(String::as_str));
    }

    line.push_str(&format!(" ({})", inputs.join(", ")));
    if !outputs.is_empty() {
        line.push_str(&format!(" → {}", outputs.join(", ")));
    }
    Ok(line)
}

/// The `doc` field's first sentence — the recipe-role line. Whitespace-normalized
/// (the line format is one instrument per line), ending at the first `.` whose successor is
/// whitespace or end-of-text, so a `.` inside a token (`patches/space.json`, `e.g.`… followed by
/// more of the same sentence) never truncates. A doc with no sentence-ending period is one
/// sentence — returned whole.
pub(crate) fn first_sentence(doc: &str) -> String {
    let text = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = text
        .char_indices()
        .find(|&(i, c)| {
            c == '.'
                && text[i + 1..]
                    .chars()
                    .next()
                    .is_none_or(|next| next.is_whitespace())
        })
        .map(|(i, _)| i);
    match end {
        Some(i) => text[..=i].to_string(),
        None => text,
    }
}

/// Split a `"{node.address}.{port}"` wire-ref — the shape [`PlanError::FormMismatch`] carries in
/// its `src`/`dst` — into the structured `(node, port)` a [`Diag`] localizes on.
/// Node addresses carry no `.`, so the last `.` separates node from port (the same rule as
/// `format`'s `parse_wire`); a bare node ref with no port degrades to node-only.
fn localize_wire_ref(reference: &str) -> (Option<String>, Option<String>) {
    match reference.rsplit_once('.') {
        Some((node, port)) => (Some(node.to_string()), Some(port.to_string())),
        None => (Some(reference.to_string()), None),
    }
}

/// Validate an instrument the same way the engine would build it — full load (structural +
/// wiring + kind-checking) plus a `Plan::instantiate` to catch cycles — but with a synthetic
/// [`AudioConfig`], so no audio device is opened and nothing renders. The result is the
/// contract [`Report`] every conversational door serializes.
pub fn validate(json: &str, registry: &Registry, resolver: &dyn ResourceResolver) -> Report {
    report_of(load_instrument(json, registry, resolver), |w| {
        vec![Diag::from_warning(w)]
    })
}

/// [`validate`] for a document already minted, so a caller holding one pays no second parse.
pub fn validate_doc(
    doc: &NormalizedDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> Report {
    validate_doc_with(doc, registry, resolver, |w| vec![Diag::from_warning(w)])
}

/// [`validate_doc`], with each load warning turned into the diagnostics `warning` makes of it.
pub(crate) fn validate_doc_with(
    doc: &NormalizedDoc,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
    warning: impl Fn(&LoadWarning) -> Vec<Diag>,
) -> Report {
    report_of(load_instrument_doc(doc, registry, resolver), warning)
}

fn report_of(
    loaded: Result<Loaded, LoadErrors>,
    warning: impl Fn(&LoadWarning) -> Vec<Diag>,
) -> Report {
    faulted(loaded, warning).0
}

/// [`validate`], with each error's [`Fault`] alongside it: `faults[i]` is what `errors[i]` is, and
/// `None` for an error whose locus is too coarse to tell it from another of its kind.
pub(crate) fn validate_faulted(
    json: &str,
    registry: &Registry,
    resolver: &dyn ResourceResolver,
) -> (Report, Vec<Option<Fault>>) {
    faulted(load_instrument(json, registry, resolver), |w| {
        vec![Diag::from_warning(w)]
    })
}

/// What an error is and where it is, without its message. Two validations of one document, either
/// side of an edit, agree on this for the same fault even when the message interpolates a value the
/// edit changed — the wrong literal, the mistyped source — which a message comparison would not.
///
/// Only an error whose locus names one slot of the document gets one: equal faults must mean the
/// same fault, or an error the edit made could be passed off as one the document already had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fault {
    kind: std::mem::Discriminant<LoadError>,
    node: Option<String>,
    port: Option<String>,
    /// The part of the locus a [`Diag`] does not carry.
    field: Option<String>,
    /// A nested instrument's error: what it is inside the child, whose addresses are the child's.
    inner: Option<Box<Fault>>,
}

impl Fault {
    /// `None` for every error that can occur twice at the locus it reports:
    /// - a source-side wire error not raised at a wire-ref names only the source, which any number
    ///   of wires can name;
    /// - an interface pipe error names the pipe, and an input and an output pipe can share a name;
    /// - a document-level error (unparseable text, a version, a resource cycle, anonymous outputs)
    ///   has no slot at all;
    /// - a nested instrument's error is the referencing node's only if the inner error has a fault
    ///   of its own in the child, or is one the child can hold only once (unparseable text, a
    ///   version, a resource cycle, anonymous outputs), which the host node then locates.
    fn of_load(e: &LoadError, diag: &Diag) -> Option<Self> {
        if let LoadError::Nested { error, .. } = e {
            let whole = matches!(
                **error,
                LoadError::Json(_)
                    | LoadError::UnsupportedVersion { .. }
                    | LoadError::CyclicResource { .. }
                    | LoadError::AnonymousOutputs
            );
            let inner = match Fault::of_load(error, &Diag::from_load(error)) {
                Some(inner) => inner,
                None if whole => Fault {
                    kind: std::mem::discriminant(&**error),
                    node: None,
                    port: None,
                    field: None,
                    inner: None,
                },
                None => return None,
            };
            return Some(Fault {
                kind: std::mem::discriminant(e),
                node: diag.node.clone(),
                port: diag.port.clone(),
                field: None,
                inner: Some(Box::new(inner)),
            });
        }
        let field = match e {
            LoadError::UnknownNode { at: None, .. }
            | LoadError::UnknownPort { at: None, .. }
            | LoadError::AmbiguousWire { at: None, .. }
            | LoadError::InterfaceOverride { .. }
            | LoadError::InterfacePipe { .. }
            | LoadError::Json(_)
            | LoadError::UnsupportedVersion { .. }
            | LoadError::CyclicResource { .. }
            | LoadError::AnonymousOutputs => return None,
            LoadError::UnknownConfig { name, .. } | LoadError::ConstantInInputs { name, .. } => {
                Some(name.clone())
            }
            LoadError::BadInputValue { surface, .. }
            | LoadError::BadInputLiteral { surface, .. } => Some(surface.noun().to_string()),
            LoadError::UnknownResource { slot, .. } => Some(slot.clone()),
            LoadError::UnknownBinding { key, .. } => Some(key.clone()),
            LoadError::TooManyForwardedInputs { voice, .. } => Some(voice.clone()),
            LoadError::ForwardedInputTaken { input, .. } => Some(input.clone()),
            LoadError::ChannelFaceClash { slot, pipe, .. } => Some(format!("s{slot}/{pipe}")),
            LoadError::SlotLiteralOnChannel { slot, input, .. } => Some(format!("s{slot}/{input}")),
            LoadError::InvalidAddress { rule, .. } | LoadError::InvalidPipeName { rule, .. } => {
                Some((*rule).to_string())
            }
            LoadError::InputSetTwice { to, .. } => Some(to.clone()),
            LoadError::UnknownNode { .. }
            | LoadError::UnknownPort { .. }
            | LoadError::AmbiguousWire { .. }
            | LoadError::UnknownType { .. }
            | LoadError::DuplicateAddress(_)
            | LoadError::UnknownInput { .. }
            | LoadError::TypeMismatch { .. }
            | LoadError::Nested { .. } => None,
        };
        Some(Fault {
            kind: std::mem::discriminant(e),
            node: diag.node.clone(),
            port: diag.port.clone(),
            field,
            inner: None,
        })
    }

    /// This fault as it reads after its node is renamed from `from` to `to`. A nested fault's inner
    /// locus is in the child, which the rename does not touch.
    pub(crate) fn renamed(mut self, from: &str, to: &str) -> Self {
        if self.node.as_deref() == Some(from) {
            self.node = Some(to.to_string());
        }
        self
    }
}

fn faulted(
    loaded: Result<Loaded, LoadErrors>,
    warning: impl Fn(&LoadWarning) -> Vec<Diag>,
) -> (Report, Vec<Option<Fault>>) {
    let loaded = match loaded {
        Ok(l) => l,
        Err(errors) => {
            let (errors, faults) = errors
                .iter()
                .map(|e| {
                    let diag = Diag::from_load(e);
                    let fault = Fault::of_load(e, &diag);
                    (diag, fault)
                })
                .unzip();
            return (
                Report {
                    ok: false,
                    errors,
                    warnings: Vec::new(),
                },
                faults,
            );
        }
    };

    let warnings = loaded.warnings.iter().flat_map(warning).collect();

    match Plan::instantiate(loaded.graph, AudioConfig::default()) {
        Ok(_) => (
            Report {
                ok: true,
                errors: Vec::new(),
                warnings,
            },
            Vec::new(),
        ),
        // The planner names no fault apart from the message, so no refusal of its is attributed
        // to an edit.
        Err(e) => {
            let errors = plan_error_diags(e);
            let faults = vec![None; errors.len()];
            (
                Report {
                    ok: false,
                    errors,
                    warnings,
                },
                faults,
            )
        }
    }
}

/// The Diags a [`PlanError`] reports, localized where the error names a node: one per failing
/// value for [`PlanError::Prepare`], one otherwise. Shared by validation and the Coordinator's
/// swap, so a document refused either way reads the same.
pub fn plan_error_diags(e: PlanError) -> Vec<Diag> {
    match e {
        // A cycle names no node.
        PlanError::Cycle => vec![Diag {
            node: None,
            port: None,
            message: "graph has a cycle (no valid execution order)".to_string(),
        }],
        // Localize to the destination endpoint: a form mismatch is rejected at the *input* port
        // that can't accept the source's form (Signal→Value, Event→Signal, …), so `dst` is the
        // node an agent must go fix.
        //
        // A **defensive backstop**: the load-time wiring check (`format`'s `compatible` gate)
        // rejects every *reachable* form/type mismatch first, in boundary terms, before
        // `Plan::instantiate` ever runs its form check — see
        // `mistyped_boundary_wire_fails_at_load_not_at_instantiate`.
        PlanError::FormMismatch { src, dst, reason } => {
            let (node, port) = localize_wire_ref(&dst);
            vec![Diag {
                node,
                port,
                message: format!("wire {src} → {dst}: {reason}"),
            }]
        }
        // The document holds text its preparer refuses: node literals, interface inputs'
        // defaults, or an unset input's `""`. Every refusal is reported.
        PlanError::Prepare { failures } => failures
            .into_iter()
            .map(|f| Diag {
                message: format!(
                    "{}.{}: the text does not compile at bytes {}..{}: {}",
                    f.node, f.port, f.error.span.start, f.error.span.end, f.error.message
                ),
                node: Some(f.node),
                port: Some(f.port),
            })
            .collect(),
        PlanError::PreparerConflict { pipe, kinds } => vec![Diag {
            message: format!(
                "interface input {pipe} feeds `str` inputs that compile their text differently \
                 ({} and {}), so no one compiled value suits them all; give each kind of input \
                 its own interface input",
                kinds.0, kinds.1
            ),
            node: Some(pipe),
            port: None,
        }],
        // Unreachable from a document: the loader hands Instantiate only keys it minted. A
        // backstop like the arms above. No `node`: a missing node has no address.
        PlanError::UnknownNode { position } => vec![Diag {
            message: format!("{} names a node the graph does not hold", role(&position)),
            node: None,
            port: None,
        }],
        // Unreachable from a document: the loader resolves port *names*, so every index it hands
        // Instantiate is a declared one. `port` stays `None` because the refusal carries an index
        // the descriptor has no name for.
        PlanError::PortOutOfRange {
            node,
            position,
            port,
            declared,
        } => {
            let side = match &position {
                PortPosition::Destination | PortPosition::InterfaceInput(_) => "inputs",
                PortPosition::Source | PortPosition::Tap | PortPosition::InterfaceOutput(_) => {
                    "outputs"
                }
            };
            let role = role(&position);
            vec![Diag {
                message: format!(
                    "{role} names port {port} on {node}, which declares {declared} {side}"
                ),
                node: Some(node),
                port: None,
            }]
        }
        // Unreachable from a document: the loader binds a channel only to an interface input it
        // declared as an unwired signal. `node` stays `None`: the binding names an interface
        // input, not a node address.
        PlanError::InputChannel { name, reason } => {
            let why = match reason {
                InputChannelReason::NoInterfaceInput => "no interface input has that name",
                InputChannelReason::Wired => "its input is wired",
                InputChannelReason::NotSignal => "its input is not a signal",
            };
            vec![Diag {
                message: format!("input channel binding {name:?} cannot be fed: {why}"),
                node: None,
                port: None,
            }]
        }
        // Unreachable from a document: the loader refuses a non-numeric hosted `active` first,
        // with its own author-facing message. Localized to the hosting Voicer.
        PlanError::NonNumericActive { voicer, ty } => vec![Diag {
            message: format!(
                "the voice patch's `active` output is read as a number (its release tail is \
                 over at 0); this one carries {ty}"
            ),
            node: Some(voicer),
            port: None,
        }],
        PlanError::Constant {
            node,
            constant,
            reason,
        } => vec![Diag {
            message: format!("{node}.{constant}: {reason}"),
            node: Some(node),
            port: Some(constant.to_string()),
        }],
    }
}

/// How a refusal names the graph entry at `position`.
fn role(position: &PortPosition) -> String {
    match position {
        PortPosition::Source => "wire source".to_string(),
        PortPosition::Destination => "wire destination".to_string(),
        PortPosition::Tap => "master tap".to_string(),
        PortPosition::InterfaceInput(name) => format!("interface input {name:?}"),
        PortPosition::InterfaceOutput(name) => format!("interface output {name:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::{MemoryResolver, ResolveError, ResourceResolver};
    use reuben_core::resources::SampleBuffer;
    use reuben_core::Registry;
    use std::path::PathBuf;

    /// Absolute path to the workspace `instruments/` directory, independent of test CWD.
    fn instruments_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../instruments")
    }

    /// Test-only directory resolver: reads instrument-kind resources (JSON text) relative to a
    /// base directory. Samples never resolve — no introspect test needs decoded audio, and
    /// codecs stay out of this crate; the WAV-decoding `FsResolver` lives in
    /// reuben-native behind the same [`ResourceResolver`] seam.
    struct DirResolver(PathBuf);

    impl DirResolver {
        fn new(base: impl Into<PathBuf>) -> Self {
            Self(base.into())
        }
    }

    impl ResourceResolver for DirResolver {
        fn has_mixer_surface(&self, _source: &str) -> bool {
            false
        }

        fn resolve(&self, source: &str) -> Result<SampleBuffer, ResolveError> {
            Err(ResolveError::NotFound(source.to_string()))
        }

        fn resolve_text(&self, source: &str) -> Result<String, ResolveError> {
            let path = self.0.join(source);
            std::fs::read_to_string(&path)
                .map_err(|e| ResolveError::NotFound(format!("{}: {e}", path.display())))
        }
    }

    // The seed-creation test that used to live here moved with the seed to
    // `edit::new_instrument` (`edit/tests.rs`), which now asserts the same validate path.

    #[test]
    fn validate_accepts_a_worked_instrument() {
        let dir = instruments_dir();
        let json =
            std::fs::read_to_string(dir.join("chord-player.json")).expect("read chord-player.json");
        let report = validate(&json, &Registry::builtin(), &DirResolver::new(&dir));

        assert!(
            report.ok,
            "chord-player.json should validate: {:?}",
            report.errors
        );
        assert!(
            report.errors.is_empty(),
            "no errors expected: {:?}",
            report.errors
        );
    }

    #[test]
    fn validate_accepts_the_mic_space_example() {
        // The live-input demo: a channel-bound top-level input pipe feeding the nested
        // space patch. Bound pipes are fed by the input master, so validate must be warning-clean
        // (an *unbound* bare signal pipe would warn).
        let dir = instruments_dir();
        let json =
            std::fs::read_to_string(dir.join("mic-space.json")).expect("read mic-space.json");
        let report = validate(&json, &Registry::builtin(), &DirResolver::new(&dir));
        assert!(
            report.ok && report.errors.is_empty(),
            "mic-space.json should validate: {:?}",
            report.errors
        );
        assert!(
            report.warnings.is_empty(),
            "mic-space.json should validate warning-clean: {:?}",
            report.warnings
        );
    }

    #[test]
    fn validate_rejects_unknown_operator_and_names_the_node() {
        let json = r#"{
          "instrument": "typo",
          "nodes": [ { "type": "oscilllator", "address": "/osc" } ],
          "outputs": []
        }"#;
        let report = validate(json, &Registry::builtin(), &MemoryResolver::new());

        assert!(!report.ok, "unknown operator type should fail validation");
        let err = &report.errors[0];
        assert_eq!(
            err.node.as_deref(),
            Some("/osc"),
            "error should localize the node: {err:?}"
        );
        assert!(
            err.message.contains("oscilllator"),
            "message should name the bad type: {}",
            err.message
        );
    }

    #[test]
    fn validate_refuses_an_odd_phaser_stage_count_on_the_constant() {
        let check = |stages: u32| {
            let doc = format!(
                r#"{{"format_version":3,"instrument":"t","nodes":[
                {{"type":"phaser","address":"/p","config":{{"stages":{stages}}}}}]}}"#
            );
            validate(&doc, &Registry::builtin(), &MemoryResolver::new())
        };
        let report = check(5);
        assert!(!report.ok);
        let [d] = report.errors.as_slice() else {
            panic!("one error: {:?}", report.errors);
        };
        assert_eq!(d.node.as_deref(), Some("/p"));
        assert_eq!(d.port.as_deref(), Some("stages"));
        assert!(d.message.contains("even"), "{}", d.message);
        assert!(check(6).ok);
    }

    #[test]
    fn a_smoother_wires_into_each_moving_phaser_control() {
        let doc = r#"{"format_version":3,"instrument":"t","nodes":[
            {"type":"m2s","address":"/depth"},
            {"type":"m2s","address":"/center","inputs":{"in":800.0}},
            {"type":"m2s","address":"/feedback"},
            {"type":"m2s","address":"/mix"},
            {"type":"phaser","address":"/p","inputs":{
                "depth":{"from":"/depth.out"},
                "center":{"from":"/center.out"},
                "feedback":{"from":"/feedback.out"},
                "mix":{"from":"/mix.out"}}}]}"#;
        let report = validate(doc, &Registry::builtin(), &MemoryResolver::new());
        assert!(report.ok, "{:?}", report.errors);
    }

    /// The controls that follow a Signal per sample, so `m2s` can smooth them.
    const MODULATED: &[(&str, &str)] = &[
        ("lfo", "depth"),
        ("lfo", "center"),
        ("saturator", "level"),
        ("sample", "gain"),
        ("granulator", "gain"),
        ("compressor", "makeup"),
        ("envelope", "sustain"),
        ("reverb", "room"),
        ("reverb", "damp"),
        ("reverb", "mix"),
        ("delay", "time"),
        ("delay", "feedback"),
        ("delay", "mix"),
        ("djfilter", "resonance"),
        ("resonator", "freq"),
        ("resonator", "structure"),
        ("resonator", "brightness"),
        ("resonator", "damping"),
        ("resonator", "position"),
        ("plucked_string", "freq"),
        ("plucked_string", "brightness"),
        ("plucked_string", "damping"),
    ];

    #[test]
    fn a_smoother_an_lfo_and_an_envelope_wire_into_each_modulated_control() {
        for (kind, input) in MODULATED {
            for (source, out) in [("m2s", "out"), ("lfo", "out"), ("envelope", "cv")] {
                let doc = format!(
                    r#"{{"format_version":3,"instrument":"t","nodes":[
                    {{"type":"{source}","address":"/src"}},
                    {{"type":"{kind}","address":"/dst","inputs":{{
                        "{input}":{{"from":"/src.{out}"}}}}}}]}}"#
                );
                let report = validate(&doc, &Registry::builtin(), &MemoryResolver::new());
                assert!(
                    report.ok,
                    "{source} into {kind}.{input}: {:?}",
                    report.errors
                );
            }
        }
    }

    #[test]
    fn validate_rejects_a_cycle_that_loads_cleanly() {
        // Two maps feeding each other: every port/kind is legal, so `load` accepts it — only the
        // plan's topological sort catches the loop. This is why validate instantiates a plan.
        let json = r#"{
          "instrument": "loop",
          "nodes": [
            { "type": "map_f32_signal", "address": "/a", "inputs": { "in": { "from": "/b" } } },
            { "type": "map_f32_signal", "address": "/b", "inputs": { "in": { "from": "/a" } } }
          ],
          "outputs": []
        }"#;
        let report = validate(json, &Registry::builtin(), &MemoryResolver::new());

        assert!(!report.ok, "a cyclic graph should fail validation");
        assert!(
            report.errors[0].message.contains("cycle"),
            "message should mention the cycle: {}",
            report.errors[0].message
        );
    }

    #[test]
    fn localize_wire_ref_splits_the_offending_node_and_port() {
        // The FormMismatch backstop localizes its Diag by splitting the `dst` wire-ref.
        // A load-shadowed arm has no reachable document to drive it (every form mismatch is a
        // load-time TypeMismatch first — `mistyped_boundary_wire_fails_at_load_not_at_instantiate`
        // in `format`), so the localization logic is pinned here on the pure split it performs.
        assert_eq!(
            localize_wire_ref("/lfo.rate"),
            (Some("/lfo".to_string()), Some("rate".to_string())),
            "a plain node.port ref splits into node + port"
        );
        assert_eq!(
            localize_wire_ref("/sub/inner.freq"),
            (Some("/sub/inner".to_string()), Some("freq".to_string())),
            "slashes belong to the node address; only the last `.` splits"
        );
        assert_eq!(
            localize_wire_ref("/osc"),
            (Some("/osc".to_string()), None),
            "a bare node ref with no port degrades to node-only"
        );
    }

    #[test]
    fn validate_treats_a_missing_resource_as_advisory_not_invalid() {
        // A voice resource that doesn't resolve plays silence rather than failing the
        // load. The instrument is still valid (ok), but the unresolved resource surfaces as a warning.
        let json = r#"{
          "instrument": "ghost",
          "resources": { "ghost-voice": "voices/nope.json" },
          "nodes": [
            { "type": "voicer", "address": "/voicer", "voice": "ghost-voice", "config": { "voices": 1 } },
            { "type": "output", "address": "/out", "inputs": { "audio": {"from":"/voicer.audio"} } }
          ],
          "outputs": [ {"node":"/out","port":"audio"} ]
        }"#;
        let report = validate(
            json,
            &Registry::builtin(),
            &DirResolver::new(instruments_dir()),
        );

        assert!(
            report.ok,
            "missing resource is advisory, instrument is still valid"
        );
        assert!(
            report.errors.is_empty(),
            "no hard errors: {:?}",
            report.errors
        );
        assert_eq!(
            report.warnings.len(),
            1,
            "the unresolved sample should warn: {:?}",
            report.warnings
        );
        // Warning-promotion: warnings are Diags, localized like errors, so the agent
        // jumps to the offending node for a warning exactly as for an error.
        assert_eq!(
            report.warnings[0].node.as_deref(),
            Some("/voicer"),
            "the warning should localize the node: {:?}",
            report.warnings
        );
    }

    #[test]
    fn validate_report_serializes_warnings_as_diag_objects() {
        // The CLI's `validate --json` shape: warnings are Diag *objects* carrying a
        // `message` (plus node/port localization when the loader named one) — never bare strings.
        let json = r#"{
          "instrument": "ghost",
          "resources": { "ghost-voice": "voices/nope.json" },
          "nodes": [
            { "type": "voicer", "address": "/voicer", "voice": "ghost-voice", "config": { "voices": 1 } },
            { "type": "output", "address": "/out", "inputs": { "audio": {"from":"/voicer.audio"} } }
          ],
          "outputs": [ {"node":"/out","port":"audio"} ]
        }"#;
        let report = validate(
            json,
            &Registry::builtin(),
            &DirResolver::new(instruments_dir()),
        );
        let v = serde_json::to_value(&report).expect("serialize report");

        let w = &v["warnings"][0];
        assert!(
            w.is_object(),
            "a warning serializes as a Diag object, not a bare string: {v}"
        );
        assert!(
            w["message"].is_string(),
            "the Diag carries its human message: {v}"
        );
        assert_eq!(
            w["node"],
            serde_json::json!("/voicer"),
            "the Diag localizes the offending node: {v}"
        );
    }

    #[test]
    fn describe_lists_every_registered_operator() {
        let reg = Registry::builtin();
        let ops = describe(&reg, None).expect("describe all");

        let names: Vec<&str> = ops.iter().map(|o| o.type_name.as_str()).collect();
        for expected in [
            "oscillator",
            "filter",
            "voicer",
            "output",
            "map_f32_signal",
            "m2s",
        ] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
        }
        assert_eq!(
            ops.len(),
            reg.type_names().count(),
            "describe lists exactly the registry"
        );
    }

    #[test]
    fn describe_one_operator_surfaces_its_ports_and_params() {
        let ops = describe(&Registry::builtin(), Some("oscillator")).expect("describe oscillator");
        assert_eq!(ops.len(), 1);
        let osc = &ops[0];

        // A scalar control input carries its range/curve/default inline.
        let freq = osc
            .inputs
            .iter()
            .find(|p| p.name == "freq")
            .expect("freq input");
        assert_eq!(freq.kind, "signal", "osc.freq is a dense f32_buffer Signal");
        assert!(freq.default.is_some() && freq.min.is_some() && freq.max.is_some());
        assert_eq!(freq.curve.as_deref(), Some("exponential"));
        assert!(osc
            .outputs
            .iter()
            .any(|p| p.name == "audio" && p.kind == "signal"));
        // `waveform` is an Enum input; its variants + default symbol ride on the same `PortInfo`.
        let waveform = osc
            .inputs
            .iter()
            .find(|p| p.name == "waveform")
            .expect("waveform input");
        assert_eq!(waveform.kind, "enum");
        assert_eq!(waveform.variants, ["Sine", "Saw"]);
        assert_eq!(waveform.default, Some(serde_json::json!("Sine")));
    }

    #[test]
    fn describe_speaks_the_glossary_for_the_two_numeric_forms() {
        // A held `f32` is a Value, a dense `f32_buffer` is a Signal — `describe` must
        // not collapse both into `"signal"`. The envelope has both:
        // its gate and its times are held Values, its `cv` output a per-sample Signal.
        let ops = describe(&Registry::builtin(), Some("envelope")).expect("describe envelope");
        let env = &ops[0];

        for held in ["gate", "attack", "decay", "release"] {
            let p = env.inputs.iter().find(|p| p.name == held).expect(held);
            assert_eq!(p.kind, "value", "envelope.{held} is a held f32 Value");
        }
        let cv = env.outputs.iter().find(|p| p.name == "cv").expect("cv");
        assert_eq!(
            cv.kind, "signal",
            "envelope.cv is a dense f32_buffer Signal"
        );
        let active = env
            .outputs
            .iter()
            .find(|p| p.name == "active")
            .expect("active");
        assert_eq!(active.kind, "value", "envelope.active is a held f32 Value");

        // The clock splits the same way: a knob (Value) vs a per-sample ramp (Signal).
        let ops = describe(&Registry::builtin(), Some("clock")).expect("describe clock");
        let clock = &ops[0];
        let tempo = clock
            .inputs
            .iter()
            .find(|p| p.name == "tempo")
            .expect("tempo");
        assert_eq!(tempo.kind, "value", "clock.tempo is a block-rate knob");
        let phase = clock
            .outputs
            .iter()
            .find(|p| p.name == "phase")
            .expect("phase");
        assert_eq!(phase.kind, "signal", "clock.phase is a per-sample ramp");
    }

    #[test]
    fn describe_unknown_operator_errors() {
        let err = describe(&Registry::builtin(), Some("nope")).unwrap_err();
        assert!(
            err.contains("nope"),
            "error should name the missing type: {err}"
        );
    }

    #[test]
    fn describe_compact_lists_exactly_the_registry() {
        // Registry-parity acceptance: compact is generated from
        // the same source as full describe — a new operator appears in both or this fails. The
        // two projections must agree entry-for-entry, in the same deterministic order.
        let reg = Registry::builtin();
        let lines = describe_compact(&reg, None).expect("compact all");
        let ops = describe(&reg, None).expect("describe all");

        assert_eq!(
            lines.len(),
            reg.type_names().count(),
            "compact lists exactly the registry"
        );
        for (line, op) in lines.iter().zip(&ops) {
            assert!(
                line.starts_with(&format!("{}(", op.type_name)),
                "compact line must open with the full view's operator: {} vs {line}",
                op.type_name
            );
        }
    }

    #[test]
    fn describe_compact_one_operator_matches_the_full_listing_line() {
        // One projection, two entry points: the per-name compact line is byte-identical to that
        // operator's line in the full-registry listing — the filter selects, it never re-renders.
        let reg = Registry::builtin();
        let all = describe_compact(&reg, None).expect("compact all");
        let one = describe_compact(&reg, Some("filter")).expect("compact filter");

        assert_eq!(one.len(), 1);
        assert!(
            all.contains(&one[0]),
            "the single-operator line must appear verbatim in the full listing: {}",
            one[0]
        );
    }

    #[test]
    fn describe_compact_unknown_operator_errors() {
        let err = describe_compact(&Registry::builtin(), Some("nope")).unwrap_err();
        assert!(
            err.contains("nope"),
            "error should name the missing type: {err}"
        );
    }

    #[test]
    fn compact_signature_carries_the_wiring_essentials() {
        // The signature line carries what wiring needs: port kinds, a swept scalar's
        // unit/curve/range/default, an enum's variants + default, and the named outputs.
        let line = &describe_compact(&Registry::builtin(), Some("filter")).expect("filter")[0];

        assert!(line.contains("audio:signal"), "input kind: {line}");
        assert!(
            line.contains("cutoff:signal Hz exp 20..20000=1000"),
            "unit + exponential curve + range + default: {line}"
        );
        assert!(
            line.contains("mode:enum[Lp,Hp,Bp]=Lp"),
            "enum variants + default symbol: {line}"
        );
        assert!(
            line.ends_with("-> audio:signal"),
            "named, kinded outputs after the arrow: {line}"
        );
    }

    #[test]
    fn compact_signature_groups_constants_and_resources() {
        // A plan-time Constant routes to the node's `config` block and a resource
        // slot to a `resources` entry — the signature must say so, or the compact
        // grounding teaches un-loadable documents. The voicer carries both.
        let line = &describe_compact(&Registry::builtin(), Some("voicer")).expect("voicer")[0];

        assert!(
            line.contains("config: voices:int"),
            "the voices pool size is a config: constant: {line}"
        );
        assert!(line.contains("res: voice"), "the voice slot: {line}");
        // Constants live inside the parens — part of the authoring surface, not an output.
        let parens = &line[line.find('(').unwrap()..line.find(')').unwrap()];
        assert!(
            parens.contains("config:") && parens.contains("res:"),
            "config/res group inside the parens: {line}"
        );
    }

    #[test]
    fn compact_signature_suppresses_the_unbounded_sentinel_range() {
        // The ±1e6 sentinel (`reuben_contract::NUMBER_MIN/MAX`) means "effectively unbounded" —
        // it states no authoring intent, so the compact projection drops the range (the default
        // stays: it is the unwired value). Every bare math operand would otherwise carry 24
        // chars of noise. A real range (the clamp's own defaults) still renders.
        let reg = Registry::builtin();
        let add = &describe_compact(&reg, Some("add_f32_value")).expect("add")[0];
        assert!(
            add.contains("a:value=0") && !add.contains(".."),
            "sentinel range suppressed, default kept: {add}"
        );

        let osc = &describe_compact(&reg, Some("oscillator")).expect("osc")[0];
        assert!(
            osc.contains("20..20000"),
            "a declared range still renders: {osc}"
        );
    }

    #[test]
    fn compact_signature_of_a_sink_has_no_arrow() {
        // A pure sink (`osc_out`) has nothing after the parens — no dangling `->`.
        let line = &describe_compact(&Registry::builtin(), Some("osc_out")).expect("osc_out")[0];
        assert!(!line.contains("->"), "no arrow on a sink: {line}");
    }

    #[test]
    fn compact_full_registry_stays_under_a_third_of_the_full_view() {
        // Relative so it scales with the registry: a flat per-operator budget fails a few
        // operators after any re-baseline. Past a third of the full minified view, the compact
        // listing no longer saves enough to earn a separate view.
        let reg = Registry::builtin();
        let compact = describe_compact(&reg, None)
            .expect("compact all")
            .join("\n");
        let full = serde_json::to_string(&describe(&reg, None).expect("describe all"))
            .expect("serialize full describe");

        let compact_chars = compact.chars().count();
        assert!(
            compact_chars * 3 <= full.chars().count(),
            "compact must stay under a third of the full minified view: {compact_chars} vs {}",
            full.chars().count()
        );
    }

    #[test]
    fn describe_patch_surfaces_the_boundary_with_inherited_metadata() {
        // A voice patch's `interface` describes as operator-style ports, each
        // inheriting the inner port's type + metadata (default-voice's `freq` targets the
        // oscillator's swept-Hz control, so its range/unit/curve come through).
        let dir = instruments_dir().join("voices");
        let json = std::fs::read_to_string(dir.join("default-voice.json")).expect("read voice");
        let b =
            describe_patch(&json, &Registry::builtin(), &DirResolver::new(&dir)).expect("describe");

        assert_eq!(b.instrument, "default-voice");
        let freq = b.inputs.iter().find(|p| p.name == "freq").expect("freq");
        assert_eq!(freq.kind, "signal", "type inherited from /osc.freq");
        assert_eq!(freq.unit, "Hz", "unit inherited from the inner port");
        assert!(
            freq.min.is_some() && freq.max.is_some() && freq.default.is_some(),
            "range/default inherited: {freq:?}"
        );
        let gate = b.inputs.iter().find(|p| p.name == "gate").expect("gate");
        assert_eq!(
            gate.kind, "value",
            "gate inherits the envelope's held f32 Value, not a Signal"
        );
        assert!(
            b.outputs.iter().any(|p| p.name == "audio"),
            "boundary outputs surface: {:?}",
            b.outputs
        );
    }

    #[test]
    fn describe_patch_applies_interface_overrides_but_never_the_type() {
        // Quantity overrides (`unit`) decorate the inherited port; the Arg type
        // (`kind`) stays the inner port's truth — there is no way to override it. v1's
        // `label`/`widget` are retired presentation — drained with a warning, never
        // described. The v1 range override is validated against the engine-enforced [20..20000]
        // (override law) but NOT migrated onto the pipe: a v2 pipe range is engine-enforced, and
        // v1's was display-only — so `describe` publishes the inner port's range, exactly what
        // the engine clamps to (nothing advertised that the engine wouldn't honor, and vice versa).
        let json = r#"{
          "instrument": "shimmer",
          "interface": {
            "inputs": {
              "brightness": { "target": "/filter.cutoff", "label": "Brightness", "unit": "hertz",
                              "min": 200, "max": 8000, "widget": "knob" }
            },
            "outputs": { "audio": "/filter.audio" }
          },
          "nodes": [ { "type": "filter", "address": "/filter", "inputs": { "cutoff": 2000 } } ]
        }"#;
        let b =
            describe_patch(json, &Registry::builtin(), &MemoryResolver::new()).expect("describe");

        let p = &b.inputs[0];
        assert_eq!(p.name, "brightness");
        assert_eq!(
            p.kind, "signal",
            "kind is the inner cutoff's, not overridable"
        );
        assert_eq!(p.unit, "hertz", "unit override replaces the inner Hz");
        assert_eq!(
            (p.min, p.max),
            (Some(20.0), Some(20000.0)),
            "the engine-enforced (inner-port) range, not the v1 display narrowing"
        );
        assert_eq!(
            p.curve.as_deref(),
            Some("exponential"),
            "un-overridden fields stay inherited"
        );
        assert_eq!(
            p.default,
            Some(serde_json::json!(2000.0)),
            "the default is the effective unwired value — the child's literal, not the descriptor"
        );
    }

    #[test]
    fn describe_patch_refuses_a_range_the_engine_would_not_honor() {
        // Presenting a Hz port as a 0..100 "%" knob: the engine would
        // reinterpret those values as raw Hz and clamp to [20..20000] — the advertised contract is
        // a lie, so the loader rejects it and `describe` surfaces the boundary-named error.
        let json = r#"{
          "instrument": "shimmer",
          "interface": {
            "inputs": {
              "brightness": { "target": "/filter.cutoff", "unit": "%", "min": 0, "max": 100 }
            }
          },
          "nodes": [ { "type": "filter", "address": "/filter" } ]
        }"#;
        let err = describe_patch(json, &Registry::builtin(), &MemoryResolver::new())
            .expect_err("lying range must not describe");
        assert!(err.contains("brightness"), "boundary-named: {err}");
        assert!(err.contains("engine-enforced range"), "{err}");
    }

    #[test]
    fn describe_patch_drops_an_internally_driven_v1_boundary_input() {
        // v1 could expose an input whose inner Signal port the child drove internally —
        // a port a host could see but never wire (the old `driven` flag). The flip cannot express
        // that state, so migration drops the entry: the boundary lists only wireable pipes.
        let json = r#"{
          "instrument": "self-fed",
          "interface": { "inputs": { "in": "/filter.audio", "tone": "/filter.cutoff" } },
          "nodes": [
            { "type": "oscillator", "address": "/osc" },
            { "type": "filter", "address": "/filter", "inputs": { "audio": { "from": "/osc.audio" } } }
          ]
        }"#;
        let b =
            describe_patch(json, &Registry::builtin(), &MemoryResolver::new()).expect("describe");
        let names: Vec<&str> = b.inputs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["tone"],
            "the internally-driven `in` entry is dropped by migration; `tone` stays wireable"
        );
    }

    #[test]
    fn describe_patch_without_interface_yields_an_empty_boundary() {
        let json = r#"{ "instrument": "plain",
          "nodes": [ { "type": "oscillator", "address": "/osc" } ] }"#;
        let b =
            describe_patch(json, &Registry::builtin(), &MemoryResolver::new()).expect("describe");
        assert!(b.is_empty());
    }

    #[test]
    fn library_index_line_projects_name_role_line_and_face() {
        // name — role line (the `doc` first sentence) — face (declared input
        // pipes) → output pipe names, through the real load path.
        let dir = instruments_dir().join("voices");
        let json = std::fs::read_to_string(dir.join("kick-voice.json")).expect("read voice");
        let line = library_index_line(&json, &Registry::builtin(), &DirResolver::new(&dir))
            .expect("index line");
        assert_eq!(
            line,
            "kick-voice — Pitch-drop drum body: one gate-fired envelope both \
drops the pitch of a sine body (base + decaying sweep) and shapes its amplitude through the \
nested shaped-vca -- the classic kick/tom 'thump'. (attack:f32 s=0.001, base:f32 Hz=48, \
decay:f32 s=0.1, gate:f32=0, release:f32 s=0.08, sustain:f32=0, sweep:f32 Hz=220) → active, audio"
        );
    }

    #[test]
    fn library_index_line_renders_declared_units_and_symbol_defaults() {
        // The face speaks the interface block's own declarations: `name:type unit=default`,
        // with an enum pipe's default as its variant symbol. min/max/curve/channel stay in the
        // full describe_patch view — the index line is the ~30–60-token selection signature.
        let json = r#"{
          "format_version": 3,
          "instrument": "sig",
          "doc": "Signature fixture.",
          "interface": {
            "inputs": {
              "base": { "type": "f32", "unit": "Hz", "default": 48.0, "min": 20.0, "max": 2000.0 },
              "decay": { "type": "f32", "unit": "s", "default": 0.4, "min": 0.0, "max": 2.0 },
              "mode": { "type": "FilterMode", "default": "Lp" },
              "in": { "type": "f32_buffer" }
            },
            "outputs": { "audio": { "from": "/osc.audio" } }
          },
          "nodes": [
            { "type": "oscillator", "address": "/osc", "inputs": { "freq": { "from": "/base" } } }
          ]
        }"#;
        let line = library_index_line(json, &Registry::builtin(), &MemoryResolver::new())
            .expect("index line");
        assert_eq!(
            line,
            "sig — Signature fixture. \
             (base:f32 Hz=48, decay:f32 s=0.4, in:f32_buffer, mode:FilterMode=Lp) → audio"
        );
    }

    #[test]
    fn library_index_line_role_ends_at_the_sentence_not_inside_a_token() {
        // A `.` inside a token (`patches/space.json`) never truncates the role line — only a
        // `.` followed by whitespace (or end) ends the sentence; whitespace normalizes to
        // single spaces so the artifact stays one instrument per line.
        let json = r#"{
          "format_version": 3,
          "instrument": "nester",
          "doc": "Nests patches/space.json\n   into one demo. Everything after is not the role.",
          "nodes": [ { "type": "oscillator", "address": "/osc" } ]
        }"#;
        let line = library_index_line(json, &Registry::builtin(), &MemoryResolver::new())
            .expect("index line");
        assert_eq!(line, "nester — Nests patches/space.json into one demo. ()");
    }

    #[test]
    fn library_index_line_without_doc_or_interface_degrades_to_the_bare_face() {
        // No `doc` → no role line to project (quality is authoring — the index
        // never invents one); no `interface` → an empty face, honestly rendered.
        let json = r#"{ "format_version": 3, "instrument": "plain",
          "nodes": [ { "type": "oscillator", "address": "/osc" } ] }"#;
        let line = library_index_line(json, &Registry::builtin(), &MemoryResolver::new())
            .expect("index line");
        assert_eq!(line, "plain — ()");
    }

    #[test]
    fn library_index_line_refuses_a_document_that_does_not_load() {
        // The index never vouches for an instrument the engine would refuse: a load error is a
        // generation error, not a silently missing or lying line.
        let json = r#"{ "format_version": 3, "instrument": "typo",
          "nodes": [ { "type": "oscilllator", "address": "/osc" } ] }"#;
        let err = library_index_line(json, &Registry::builtin(), &MemoryResolver::new())
            .expect_err("a broken document must not index");
        assert!(err.contains("oscilllator"), "names the bad type: {err}");
    }

    #[test]
    fn a_boundary_with_only_dark_ports_is_not_empty() {
        // The empty-boundary banner once checked three of the four port collections, so a
        // patch whose only entries went dark (unavailable nested child) printed "exposes nothing to
        // wire" and then listed the dark outputs it just denied. `is_empty` owns the definition.
        let json = r#"{
          "instrument": "dark-out",
          "resources": { "v": "missing-child.json" },
          "interface": { "outputs": { "out": "/sub.audio" } },
          "nodes": [ { "type": "subpatch", "address": "/sub", "patch": "v" } ]
        }"#;
        let b =
            describe_patch(json, &Registry::builtin(), &MemoryResolver::new()).expect("describe");
        assert_eq!(b.dark_outputs, vec!["out".to_string()]);
        assert!(!b.is_empty(), "dark-only boundary still exposes ports");
    }
}
