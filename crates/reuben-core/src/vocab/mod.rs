//! vocab — the shared concrete types that ride the central [`Arg`](crate::message::Arg).
//!
//! Each type carries `#[derive(ArgValue)]` (`crate::ArgValue`), which generates its `Arg`
//! integration — `From`/`TryFrom` — plus, for enums, the Enum-over-OSC table (`VARIANTS` /
//! `from_symbol` / `resolve_arg` / `enum_meta`).
//!
//! Adding a domain type = define it here (or beside its logic), derive `ArgValue`, and add one
//! variant to [`Arg`](crate::message::Arg). A struct type that should cross the OSC boundary
//! also hand-implements [`OscArg`](crate::message::OscArg) (its flat multi-arg form,
//! `from_osc`/`to_osc`) and names itself in the `OSC_FORMS` census below — [`Note`] does;
//! [`Harmony`] deliberately does neither (the boundary opt-out; it has no external wire form
//! yet).
//!
//! Types live next to their behavior — [`Harmony`] and its resolver in the [`harmony`]
//! submodule, [`Pitch`]/[`Note`] in [`pitch`] — and are re-exported here so a
//! consumer reaches the whole vocabulary through one path (`crate::vocab::*`).

pub mod harmony;
pub mod pitch;

pub use harmony::{Chord, ChordTag, Harmony, ScaleField, SnapDir, SnapPolicy, SnapTarget};
pub use pitch::{Note, Pitch};

/// The census of struct vocab types that cross the OSC boundary, as data — the counterpart of
/// `operators/mod.rs`'s operator census. It lives here rather than in `boundary.rs` because it is
/// a statement about *these types*; the boundary consumes it
/// ([`osc_form_by_name`](crate::boundary::osc_form_by_name)) and owns nothing in it.
///
/// Absence is the opt-out: a struct vocab type not named here has no external OSC form, and the
/// boundary reports so. `Harmony` and `Pitch` are wire-internal by omission.
pub(crate) const OSC_FORMS: &[crate::boundary::OscForm] = &[crate::osc_form!(Note)];

/// How a sequencer step drives its output (the sequencer's `gate_mode`). A shared *vocab* enum
/// (`Arg::Enum`): emit a pitched **degree** per step, or a bare **gate** trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum GateMode {
    /// Emit a degree (pitched) per active step.
    #[default]
    Degree,
    /// Emit a bare gate/trigger per active step.
    Gate,
}

/// The state-variable filter's output tap (the filter's `mode`). A shared *vocab* enum
/// (`Arg::Enum`): the TPT SVF computes all three responses from one integrator state, so the
/// mode selects which is read. `Lp` is the default (bit-identical to the original lowpass).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum FilterMode {
    /// Low-pass (`v2`).
    #[default]
    Lp,
    /// High-pass (`x - k·bp - lp`).
    Hp,
    /// Band-pass (`v1`).
    Bp,
}

/// The response of one `eq` band (the eq's `mode`). A shared *vocab* enum (`Arg::Enum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum EqMode {
    /// A peak or dip around `freq`.
    #[default]
    Bell,
    /// Everything below `freq` raised or lowered.
    LowShelf,
    /// Everything above `freq` raised or lowered.
    HighShelf,
}

/// An oscillator's waveform (the oscillator's `waveform`). A shared *vocab* enum
/// (`Arg::Enum`): the band-limited shape generated each sample. `Sine` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum Waveform {
    /// Pure sine.
    #[default]
    Sine,
    /// PolyBLEP sawtooth.
    Saw,
}

/// A granulator grain's amplitude envelope (the granulator's `window`). A shared *vocab* enum
/// (`Arg::Enum`): the shape multiplied over each grain across its lifetime, evaluated at the
/// grain's normalized phase in [0, 1). `Hann` (raised cosine, click-free) is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum GrainWindow {
    /// Raised cosine `0.5·(1 − cos(2π·x))` — zero at both edges, peak mid-grain. Click-free.
    #[default]
    Hann,
    /// Linear up-down ramp `1 − |2x − 1|` — zero at edges, peak mid-grain. Sharper than Hann.
    Triangle,
    /// Flat-top with cosine tapers (25% each side) — sustains the grain body, fades the edges.
    Tukey,
    /// Rectangular `1.0` — no fade. Verbatim playback of the grain body; clicks at grain edges.
    Rect,
}

/// How `m2s` fills the dense per-sample gaps between sparse messages (its `mode`). A
/// shared *vocab* enum (`Arg::Enum`). Plain step (zero-order hold) is no longer a mode — that
/// is the wire's automatic materialize; `m2s` exists only for the gap-filling policies:
/// `Smooth` (one-pole), `Slew` (rate-limited), `Glide` (fixed-time ramp). `Smooth` is the default
/// (the natural knob feel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum M2sMode {
    /// One-pole exponential approach (`time`).
    #[default]
    Smooth,
    /// Rate-limited linear approach (`rate` units/s).
    Slew,
    /// Fixed-time linear ramp to the target (`time`); portamento.
    Glide,
}

/// `map`'s response curve across its range (its `curve`). A shared *vocab* enum (`Arg::Enum`):
/// `Linear` (affine) or `Exponential` (geometric, when both output bounds are positive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum MapCurve {
    /// Affine remap.
    #[default]
    Linear,
    /// Geometric remap (positive output bounds only).
    Exponential,
}

/// How the `pattern` Operator reads a pattern's atoms (its `mode`). A shared *vocab* enum
/// (`Arg::Enum`). `Degree` is the default: a number is a scale degree, resolved downstream through
/// the harmony context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum PatternMode {
    /// A number is a scale degree (`Pitch::Degree`); a note name is unreadable.
    #[default]
    Degree,
    /// A number is a MIDI note (`Pitch::Absolute`), and a note name (`c4`, `eb3`) is read too.
    Midi,
    /// A number sets the held `value` output; no notes are emitted. A note name is unreadable.
    Value,
}

/// How a Voicer spreads notes over its voices (its `voice_mode`). A shared *vocab* enum
/// (`Arg::Enum`). `Mono` and `Legato` play one voice, last note first, and return to the newest
/// note still held; they differ in when that voice's envelope restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum VoiceMode {
    /// A voice per note, stealing the oldest when none is free.
    #[default]
    Poly,
    /// Every note restarts the envelope, a return to a held note included.
    Mono,
    /// A note overlapping a held one changes pitch and leaves the envelope running.
    Legato,
}

/// Which notes a Voicer's `glide_time` slides into (its `glide_when`). A shared *vocab* enum
/// (`Arg::Enum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, reuben_macros::ArgValue)]
pub enum GlideWhen {
    /// Every note, from the last pitch played.
    #[default]
    Always,
    /// Only a note overlapping a held one, and a return to a held note.
    Overlap,
}

/// One row of [`PIPEABLE_ENUMS`]: the type name a document may declare, and the derive-generated
/// constructor for its [`EnumMeta`](crate::descriptor::EnumMeta) at a given port.
type PipeableEnum = (
    &'static str,
    fn(&'static str) -> crate::descriptor::EnumMeta,
);

/// Every vocab **enum** type an `interface.inputs` entry may declare, paired with its
/// [`EnumMeta`](crate::descriptor::EnumMeta) constructor — the central name→type table the
/// **interface pipe** loader uses when an entry declares an enum type (`"type": "FilterMode"`).
/// Operators never come through here (their contracts name the Rust type directly); only the
/// document-declared pipe does, so this is the one place a *string* names a vocab enum.
///
/// A table rather than a `match` so the roster and the dispatch are one declaration: anything that
/// has to enumerate the pipeable enums reads [`pipeable_enum_types`] instead of restating the
/// arms, and the two cannot drift. Adding a pipeable vocab enum = one row here.
const PIPEABLE_ENUMS: &[PipeableEnum] = &[
    ("GateMode", GateMode::enum_meta),
    ("FilterMode", FilterMode::enum_meta),
    ("EqMode", EqMode::enum_meta),
    ("Waveform", Waveform::enum_meta),
    ("GrainWindow", GrainWindow::enum_meta),
    ("M2sMode", M2sMode::enum_meta),
    ("MapCurve", MapCurve::enum_meta),
    ("PatternMode", PatternMode::enum_meta),
    ("SnapDir", SnapDir::enum_meta),
    ("SnapTarget", SnapTarget::enum_meta),
    ("VoiceMode", VoiceMode::enum_meta),
    ("GlideWhen", GlideWhen::enum_meta),
];

/// The declarable vocab-enum type names, in table order — the roster half of `PIPEABLE_ENUMS`.
pub fn pipeable_enum_types() -> impl Iterator<Item = &'static str> {
    PIPEABLE_ENUMS.iter().map(|(name, _)| *name)
}

/// Resolve a vocab **enum** type by its `Arg`-variant name (`"FilterMode"`, `"SnapDir"`, …) to its
/// [`EnumMeta`](crate::descriptor::EnumMeta) for port `port_name`. `None` for an unknown name — the
/// loader turns that into a pointed load error.
pub fn enum_meta_by_type(
    type_name: &str,
    port_name: &'static str,
) -> Option<crate::descriptor::EnumMeta> {
    PIPEABLE_ENUMS
        .iter()
        .find(|(name, _)| *name == type_name)
        .map(|(_, meta)| meta(port_name))
}
