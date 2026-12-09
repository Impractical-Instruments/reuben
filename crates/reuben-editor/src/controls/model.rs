//! The panel as data: which controls it has, how they are laid out, and what each one sends.
//!
//! A panel is resolved from the instrument's boundary — the interface inputs, as
//! [`describe_boundary`](reuben_api::authoring::describe_boundary) reports them — either through a
//! [`SurfaceDoc`] that curates them or straight from the inputs themselves. Nothing here draws.

use reuben_api::authoring::{source_gain_pipe, Boundary, PortInfo};
use reuben_api::engine::ControlSendMessage;
use serde_json::json;

use reuben_api::surface::grid::{default_span, first_free};
use reuben_api::surface::{
    bound_input, check_screen_control, check_screen_doc, input_address, picks_a_variant, Cells,
    ScreenControl, SurfaceControl, SurfaceDoc, DEFAULT_COLS,
};

/// The widget kinds this panel draws. A surface doc may name others (`xy-pad`, `grid`,
/// `visualizer`); those are skipped with a warning.
pub(super) const FADER: &str = "fader";
pub(super) const RADIAL: &str = "radial";
pub(super) const PARAM_TOGGLE: &str = "param-toggle";
pub(super) const NOTE_TOGGLE: &str = "note-toggle";
pub(super) const CHORD_BUTTON: &str = "chord-button";
pub(super) const KEYBOARD: &str = "keyboard";
pub(super) const SELECTOR: &str = "selector";

/// The resolved panel for one instrument.
#[derive(Debug, Clone, PartialEq)]
pub struct Panel {
    /// In reading order: row by row, then left to right.
    pub controls: Vec<Control>,
    pub cols: usize,
    /// Everything resolving the panel skipped or adjusted, in the order it happened.
    pub warnings: Vec<String>,
}

/// One control: the input it drives and how it is presented.
#[derive(Debug, Clone, PartialEq)]
pub struct Control {
    /// The interface input's name, or a mixer channel slot input's address. Several controls may
    /// share one.
    pub bind: String,
    pub label: String,
    pub cells: Cells,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Fader,
    Radial,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// A continuous or whole-numbered value.
    Value {
        shape: Shape,
        /// `None` when the input declares no bound on that side.
        min: Option<f64>,
        max: Option<f64>,
        rest: f64,
        /// The input is an integer control: the widget steps on whole values.
        integer: bool,
        exponential: bool,
        unit: String,
    },
    /// A latching on/off switch that sets the input to 1 or 0.
    Toggle { rest: bool },
    /// A latching button that holds one absolute note on a note input.
    NoteToggle { note: f64, velocity: f64 },
    /// A momentary button that plays one scale degree on a note input.
    ChordButton { degree: i32 },
    /// One of an enum input's variants.
    Choice { variants: Vec<String>, rest: usize },
    /// An on-screen keyboard playing absolute notes on a note input.
    Keyboard,
}

/// What the player did to a control.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Gesture {
    /// Moved a [`Kind::Value`] to this value.
    Set(f64),
    /// Switched a [`Kind::Toggle`] or [`Kind::NoteToggle`] on or off, or pressed or released a
    /// [`Kind::ChordButton`].
    Switch(bool),
    /// Picked this variant of a [`Kind::Choice`].
    Pick(usize),
    /// Pressed or released this MIDI note on a [`Kind::Keyboard`].
    Key { midi: u8, down: bool },
}

impl Control {
    /// Where every message for this control goes: the input's `in` port, an interface input's at
    /// `/<name>/in` and a mixer channel slot input's at `/<channel>/s<i>/<input>/in`.
    pub fn address(&self) -> String {
        input_address(&self.bind)
    }

    /// The live control message `gesture` sends, or `None` when the gesture is not one this kind
    /// of control makes.
    ///
    /// A note is `[pitch, velocity]` and velocity 0 is the note-off. The pitch atom's type picks
    /// its meaning at the engine: a float is an absolute MIDI note, an integer a scale degree.
    pub fn message(&self, gesture: Gesture) -> Option<ControlSendMessage> {
        let args = match (&self.kind, gesture) {
            (
                Kind::Value {
                    min, max, integer, ..
                },
                Gesture::Set(value),
            ) => {
                let value = clamp(value, *min, *max);
                vec![json!(if *integer { value.round() } else { value })]
            }
            (Kind::Toggle { .. }, Gesture::Switch(on)) => vec![json!(gate(on))],
            (Kind::NoteToggle { note, velocity }, Gesture::Switch(on)) => {
                vec![json!(note), json!(if on { *velocity } else { 0.0 })]
            }
            (Kind::ChordButton { degree }, Gesture::Switch(on)) => {
                vec![json!(degree), json!(gate(on))]
            }
            (Kind::Choice { variants, .. }, Gesture::Pick(index)) => {
                vec![json!(variants.get(index)?)]
            }
            (Kind::Keyboard, Gesture::Key { midi, down }) => {
                vec![json!(f64::from(midi)), json!(gate(down))]
            }
            _ => return None,
        };
        Some(ControlSendMessage {
            address: self.address(),
            args,
        })
    }
}

fn gate(on: bool) -> f64 {
    if on {
        1.0
    } else {
        0.0
    }
}

/// Where `value` sits in `min..=max` as a fraction, along the input's curve.
pub fn to_unit(value: f64, min: f64, max: f64, exponential: bool) -> f64 {
    if max <= min {
        return 0.0;
    }
    let value = value.clamp(min, max);
    if exponential && min > 0.0 {
        (value / min).ln() / (max / min).ln()
    } else {
        (value - min) / (max - min)
    }
}

/// The inverse of [`to_unit`].
pub fn from_unit(unit: f64, min: f64, max: f64, exponential: bool) -> f64 {
    let unit = unit.clamp(0.0, 1.0);
    if exponential && min > 0.0 && max > min {
        min * (max / min).powf(unit)
    } else {
        min + (max - min) * unit
    }
}

pub use reuben_api::surface::clamp;
use reuben_api::surface::default_label;
use reuben_api::surface::takes_a_value;

fn number(port: &PortInfo) -> Option<f64> {
    port.default.as_ref().and_then(serde_json::Value::as_f64)
}

fn value_kind(port: &PortInfo, shape: Shape, min: Option<f64>, max: Option<f64>) -> Kind {
    Kind::Value {
        shape,
        min,
        max,
        rest: clamp(number(port).or(min).unwrap_or(0.0), min, max),
        integer: port.kind == "int",
        exponential: port.curve.as_deref() == Some("exponential"),
        unit: port.unit.clone(),
    }
}

impl Panel {
    /// The panel an instrument gets with no surface doc: one control per interface input, in the
    /// order the boundary lists them — a fader for a value, a selector for an enum, a keyboard for
    /// a note input — each in the first free cell its widget's default span fits.
    pub fn generated(boundary: &Boundary) -> Self {
        let mut controls: Vec<Control> = Vec::new();
        let mut warnings = Vec::new();
        // A mixer source's audio is set by its gain input, which takes the control in its place.
        let gained = |name: &str| {
            let gain = source_gain_pipe(name);
            (boundary.inputs.iter()).any(|p| p.name == gain && takes_a_value(p))
        };
        for port in &boundary.inputs {
            let name = &port.name;
            let kind = if port.channel.is_some() {
                if !gained(name) {
                    warnings.push(format!(
                        "input `{name}` reads an audio input channel and has no control"
                    ));
                }
                continue;
            } else if takes_a_value(port) {
                value_kind(port, Shape::Fader, port.min, port.max)
            } else if picks_a_variant(port) {
                choice_kind(port)
            } else if port.kind == "message" {
                Kind::Keyboard
            } else {
                warnings.push(format!(
                    "input `{name}` ({}) has no control in a generated panel",
                    port.kind
                ));
                continue;
            };
            let taken: Vec<Cells> = controls.iter().map(|c| c.cells).collect();
            let span = default_span(widget_of(&kind), DEFAULT_COLS);
            let at = first_free(&taken, span, DEFAULT_COLS)
                .expect("a default span is never wider than the grid");
            controls.push(Control {
                bind: name.clone(),
                label: default_label(name),
                cells: Cells::new(at, span),
                kind,
            });
        }
        reading_order(&mut controls);
        Self {
            controls,
            cols: DEFAULT_COLS,
            warnings,
        }
    }

    /// The panel a surface doc describes, resolved against the instrument's boundary.
    ///
    /// The doc carries presentation only; every range, default, unit and curve comes from the
    /// bound input. A control the panel cannot resolve or place is skipped with a warning and the
    /// rest of the doc still stands.
    pub fn from_surface(doc: &SurfaceDoc, boundary: &Boundary) -> Self {
        let mut warnings = Vec::new();
        if doc.instrument != boundary.instrument {
            warnings.push(format!(
                "the surface doc is for instrument `{}`, not `{}`",
                doc.instrument, boundary.instrument
            ));
        }
        let mut controls: Vec<Control> = arranged(doc, boundary)
            .into_iter()
            .filter_map(|drawn| match drawn {
                Ok((control, adjusted)) => {
                    warnings.extend(adjusted);
                    Some(control)
                }
                Err(skipped) => {
                    warnings.push(skipped);
                    None
                }
            })
            .collect();
        reading_order(&mut controls);
        Self {
            controls,
            cols: doc.grid_cols(),
            warnings,
        }
    }

    /// How many rows the grid has: as many as reach its lowest control.
    pub fn rows(&self) -> usize {
        self.controls
            .iter()
            .map(|c| c.cells.bottom())
            .max()
            .unwrap_or(0)
    }
}

/// One control of a doc as the panel takes it: what it draws it as, with what resolving it
/// adjusted, or why it skips it.
pub(super) type Arranged = Result<(Control, Vec<String>), String>;

/// Every control of `doc` in doc order, so an edit's `index` is a position here.
pub(super) fn arranged(doc: &SurfaceDoc, boundary: &Boundary) -> Vec<Arranged> {
    check_screen_doc(doc, boundary)
        .into_iter()
        .map(|placed| {
            let placed = placed?;
            let kind = kind_of(&placed.control, boundary)?;
            let control = Control {
                bind: placed.control.bind,
                label: placed.control.label,
                cells: placed.cells,
                kind,
            };
            Ok((control, placed.adjusted))
        })
        .collect()
}

/// `controls` sorted row by row, then left to right: the order they read and take focus in.
fn reading_order(controls: &mut [Control]) {
    controls.sort_by_key(|c| (c.cells.row, c.cells.col));
}

/// The widget name a control of `kind` is drawn as.
pub(super) fn widget_of(kind: &Kind) -> &'static str {
    match kind {
        Kind::Value {
            shape: Shape::Fader,
            ..
        } => FADER,
        Kind::Value {
            shape: Shape::Radial,
            ..
        } => RADIAL,
        Kind::Toggle { .. } => PARAM_TOGGLE,
        Kind::NoteToggle { .. } => NOTE_TOGGLE,
        Kind::ChordButton { .. } => CHORD_BUTTON,
        Kind::Choice { .. } => SELECTOR,
        Kind::Keyboard => KEYBOARD,
    }
}

/// A selector over an enum input's variants, resting on its default; an input with no default, or
/// one naming no variant, rests on the first.
fn choice_kind(port: &PortInfo) -> Kind {
    let rest = port
        .default
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(|symbol| port.variants.iter().position(|v| v == symbol))
        .unwrap_or(0);
    Kind::Choice {
        variants: port.variants.clone(),
        rest,
    }
}

/// One surface-doc control resolved against the boundary on its own, with no place on the grid:
/// its kind, or why it was skipped.
pub(super) fn resolve(control: &SurfaceControl, boundary: &Boundary) -> Result<Kind, String> {
    let (checked, _) = check_screen_control(control, boundary)?;
    kind_of(&checked, boundary)
}

/// What the panel draws a checked control as, or why it does not draw it.
fn kind_of(checked: &ScreenControl, boundary: &Boundary) -> Result<Kind, String> {
    let port = bound_input(boundary, &checked.bind).expect("the check found the input");
    let label = &checked.label;
    let kind = match checked.widget.as_str() {
        widget @ (FADER | RADIAL) => {
            let shape = if widget == RADIAL {
                Shape::Radial
            } else {
                Shape::Fader
            };
            value_kind(port, shape, checked.min, checked.max)
        }
        PARAM_TOGGLE => Kind::Toggle {
            rest: number(port).is_some_and(|v| v >= 0.5),
        },
        NOTE_TOGGLE => Kind::NoteToggle {
            note: checked.note.expect("the check requires a note") as f64,
            velocity: checked.velocity,
        },
        CHORD_BUTTON => Kind::ChordButton {
            degree: checked.degree.expect("the check requires a degree"),
        },
        KEYBOARD => Kind::Keyboard,
        SELECTOR => choice_kind(port),
        other => {
            return Err(format!(
                "surface control `{label}` asks for a `{other}` widget, which the editor does \
                 not draw — skipped"
            ))
        }
    };
    Ok(kind)
}

/// One key of the on-screen keyboard, in units of one white key's width from the left edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key {
    pub midi: u8,
    pub black: bool,
    pub left: f32,
    pub right: f32,
}

/// A black key's width, in white-key widths.
const BLACK_WIDTH: f32 = 0.6;

/// How far down the keyboard a black key reaches, as a fraction of its height.
pub const BLACK_DEPTH: f32 = 0.6;

fn is_black(midi: u8) -> bool {
    matches!(midi % 12, 1 | 3 | 6 | 8 | 10)
}

/// The keys from `low` up through `white_keys` white keys, each black key straddling the boundary
/// between its neighbours. `low` is taken as a white key.
pub fn keys(low: u8, white_keys: usize) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut whites = 0;
    for midi in low..=127 {
        if is_black(midi) {
            let centre = whites as f32;
            keys.push(Key {
                midi,
                black: true,
                left: centre - BLACK_WIDTH / 2.0,
                right: centre + BLACK_WIDTH / 2.0,
            });
        } else {
            if whites == white_keys {
                break;
            }
            keys.push(Key {
                midi,
                black: false,
                left: whites as f32,
                right: whites as f32 + 1.0,
            });
            whites += 1;
        }
    }
    // A black key past the last white one would hang off the right edge.
    if keys.last().is_some_and(|k| k.black) {
        keys.pop();
    }
    keys
}

/// The key under a point: `x` in white-key widths, `y` as a fraction of the keyboard's height. A
/// black key wins where it overlaps the white keys beneath it.
pub fn key_at(keys: &[Key], x: f32, y: f32) -> Option<u8> {
    let under = |k: &&Key| k.left <= x && x < k.right;
    keys.iter()
        .filter(|k| k.black && y < BLACK_DEPTH)
        .find(under)
        .or_else(|| keys.iter().filter(|k| !k.black).find(under))
        .map(|k| k.midi)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, kind: &str) -> PortInfo {
        PortInfo {
            name: name.to_string(),
            kind: kind.to_string(),
            constant: false,
            default: None,
            min: None,
            max: None,
            unit: String::new(),
            curve: None,
            variants: Vec::new(),
            channel: None,
        }
    }

    fn ranged(name: &str, kind: &str, default: f64, min: f64, max: f64) -> PortInfo {
        PortInfo {
            default: Some(json!(default)),
            min: Some(min),
            max: Some(max),
            curve: Some("linear".to_string()),
            ..port(name, kind)
        }
    }

    fn boundary(inputs: Vec<PortInfo>) -> Boundary {
        Boundary {
            instrument: "toy".to_string(),
            inputs,
            outputs: Vec::new(),
            dark_inputs: Vec::new(),
            dark_outputs: Vec::new(),
            warnings: Vec::new(),
            channels: Vec::new(),
        }
    }

    fn doc(controls: &str) -> SurfaceDoc {
        SurfaceDoc::parse(&format!(
            r#"{{"surface_version":1,"instrument":"toy","controls":{controls}}}"#
        ))
        .expect("a valid surface doc")
    }

    fn args(message: Option<ControlSendMessage>) -> Vec<serde_json::Value> {
        message.expect("a message").args
    }

    #[test]
    fn a_generated_panel_has_one_control_per_playable_input() {
        let panel = Panel::generated(&boundary(vec![
            PortInfo {
                unit: "Hz".to_string(),
                curve: Some("exponential".to_string()),
                ..ranged("cutoff", "value", 800.0, 20.0, 20000.0)
            },
            ranged("steps", "int", 16.0, 1.0, 16.0),
            ranged("position", "signal", 0.0, 0.0, 1.0),
            PortInfo {
                default: Some(json!("Tukey")),
                variants: vec!["Hann".to_string(), "Tukey".to_string()],
                ..port("window", "enum")
            },
            port("notes", "message"),
            port("audio", "signal"),
            PortInfo {
                channel: Some(0),
                ..port("mic", "signal")
            },
            port("chords", "harmony"),
        ]));

        let kinds: Vec<(&str, &Kind)> = panel
            .controls
            .iter()
            .map(|c| (c.bind.as_str(), &c.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (
                    "cutoff",
                    &Kind::Value {
                        shape: Shape::Fader,
                        min: Some(20.0),
                        max: Some(20000.0),
                        rest: 800.0,
                        integer: false,
                        exponential: true,
                        unit: "Hz".to_string(),
                    }
                ),
                (
                    "steps",
                    &Kind::Value {
                        shape: Shape::Fader,
                        min: Some(1.0),
                        max: Some(16.0),
                        rest: 16.0,
                        integer: true,
                        exponential: false,
                        unit: String::new(),
                    }
                ),
                (
                    "position",
                    &Kind::Value {
                        shape: Shape::Fader,
                        min: Some(0.0),
                        max: Some(1.0),
                        rest: 0.0,
                        integer: false,
                        exponential: false,
                        unit: String::new(),
                    }
                ),
                (
                    "window",
                    &Kind::Choice {
                        variants: vec!["Hann".to_string(), "Tukey".to_string()],
                        rest: 1,
                    }
                ),
                ("notes", &Kind::Keyboard),
            ]
        );
        assert_eq!(panel.warnings.len(), 3, "{:?}", panel.warnings);
        for skipped in ["audio", "mic", "chords"] {
            assert!(
                panel.warnings.iter().any(|w| w.contains(skipped)),
                "{skipped}: {:?}",
                panel.warnings
            );
        }
    }

    #[test]
    fn a_surface_control_takes_its_presentation_from_the_doc_and_its_range_from_the_input() {
        let panel = Panel::from_surface(
            &doc(
                r#"[{"bind":"spray","label":"Scatter","widget":"radial","max":500},
                    {"bind":"spray"}]"#,
            ),
            &boundary(vec![PortInfo {
                unit: "ms".to_string(),
                ..ranged("spray", "value", 40.0, 0.0, 1000.0)
            }]),
        );
        assert_eq!(panel.warnings, Vec::<String>::new());
        assert_eq!(
            panel.controls,
            vec![
                Control {
                    bind: "spray".to_string(),
                    label: "Scatter".to_string(),
                    cells: Cells::new([0, 0], [1, 1]),
                    kind: Kind::Value {
                        shape: Shape::Radial,
                        min: Some(0.0),
                        max: Some(500.0),
                        rest: 40.0,
                        integer: false,
                        exponential: false,
                        unit: "ms".to_string(),
                    },
                },
                Control {
                    bind: "spray".to_string(),
                    label: "Spray".to_string(),
                    cells: Cells::new([1, 0], [1, 2]),
                    kind: Kind::Value {
                        shape: Shape::Fader,
                        min: Some(0.0),
                        max: Some(1000.0),
                        rest: 40.0,
                        integer: false,
                        exponential: false,
                        unit: "ms".to_string(),
                    },
                },
            ]
        );
    }

    #[test]
    fn a_selector_on_an_enum_resolves_to_the_choice_the_generated_panel_gives_it() {
        let inputs = boundary(vec![PortInfo {
            default: Some(json!("Tukey")),
            variants: vec!["Hann".to_string(), "Tukey".to_string()],
            ..port("window", "enum")
        }]);
        let generated = Panel::generated(&inputs);
        for controls in [
            r#"[{"bind":"window","widget":"selector"}]"#,
            r#"[{"bind":"window"}]"#,
        ] {
            let panel = Panel::from_surface(&doc(controls), &inputs);
            assert_eq!(panel.controls, generated.controls, "{controls}");
            assert!(
                panel.warnings.is_empty(),
                "{controls}: {:?}",
                panel.warnings
            );
        }
    }

    #[test]
    fn a_narrowed_range_cannot_widen_the_input_and_the_rest_value_stays_inside_it() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"level","min":-2,"max":0.25}]"#),
            &boundary(vec![ranged("level", "value", 0.8, 0.0, 1.0)]),
        );
        let Kind::Value { min, max, rest, .. } = &panel.controls[0].kind else {
            panic!("a value control");
        };
        assert_eq!((*min, *max, *rest), (Some(0.0), Some(0.25), 0.25));
        assert_eq!(panel.warnings.len(), 1, "{:?}", panel.warnings);
        assert!(panel.warnings[0].contains("min -2"), "{:?}", panel.warnings);
    }

    #[test]
    fn a_narrowed_range_with_min_above_max_is_ignored_with_a_warning() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"level","min":0.8,"max":0.2}]"#),
            &boundary(vec![ranged("level", "value", 0.5, 0.0, 1.0)]),
        );
        let Kind::Value { min, max, .. } = &panel.controls[0].kind else {
            panic!("a value control");
        };
        assert_eq!((*min, *max), (Some(0.0), Some(1.0)));
        assert_eq!(panel.warnings.len(), 1, "{:?}", panel.warnings);
        assert!(
            panel.warnings[0].contains("above max"),
            "{:?}",
            panel.warnings
        );
    }

    #[test]
    fn unresolvable_surface_controls_are_skipped_with_a_warning_each() {
        let panel = Panel::from_surface(
            &SurfaceDoc::parse(
                r#"{"surface_version":1,"instrument":"other","controls":[
                    {"bind":"gone"},
                    {"bind":"notes"},
                    {"bind":"level","widget":"xy-pad"},
                    {"bind":"notes","widget":"note-toggle"},
                    {"bind":"notes","widget":"chord-button"},
                    {"bind":"level"}]}"#,
            )
            .expect("a valid surface doc"),
            &boundary(vec![
                ranged("level", "value", 0.5, 0.0, 1.0),
                port("notes", "message"),
            ]),
        );
        assert_eq!(panel.controls.len(), 1);
        assert_eq!(panel.controls[0].bind, "level");
        assert_eq!(panel.warnings.len(), 6, "{:?}", panel.warnings);
        for (warning, names) in panel.warnings.iter().zip([
            "`other`",
            "`gone`",
            "no `widget`",
            "`xy-pad`",
            "no `note`",
            "no `degree`",
        ]) {
            assert!(warning.contains(names), "{names}: {warning}");
        }
    }

    #[test]
    fn a_widget_that_does_not_fit_its_inputs_kind_is_skipped_with_the_checks_reason() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"notes","widget":"fader"},
                    {"bind":"level","widget":"keyboard"},
                    {"bind":"level"}]"#),
            &boundary(vec![
                ranged("level", "value", 0.5, 0.0, 1.0),
                port("notes", "message"),
            ]),
        );
        assert_eq!(panel.controls.len(), 1);
        assert_eq!(panel.controls[0].bind, "level");
        assert_eq!(
            panel.warnings,
            vec![
                "surface control `Notes` (input `notes`) is a `fader`, which cannot drive a \
                 message input — skipped",
                "surface control `Level` (input `level`) is a `keyboard`, which cannot drive a \
                 value input — skipped",
            ]
        );
    }

    #[test]
    fn the_button_widgets_resolve_with_their_payloads() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"step","widget":"param-toggle"},
                    {"bind":"notes","widget":"note-toggle","note":60,"velocity":0.5},
                    {"bind":"notes","widget":"chord-button","degree":4},
                    {"bind":"notes","widget":"keyboard"}]"#),
            &boundary(vec![
                ranged("step", "value", 1.0, 0.0, 1.0),
                port("notes", "message"),
            ]),
        );
        assert_eq!(panel.warnings, Vec::<String>::new());
        let kinds: Vec<&Kind> = panel.controls.iter().map(|c| &c.kind).collect();
        assert_eq!(
            kinds,
            vec![
                &Kind::Toggle { rest: true },
                &Kind::NoteToggle {
                    note: 60.0,
                    velocity: 0.5
                },
                &Kind::ChordButton { degree: 4 },
                &Kind::Keyboard,
            ]
        );
    }

    fn placed(panel: &Panel) -> Vec<(&str, Cells)> {
        (panel.controls.iter())
            .map(|c| (c.label.as_str(), c.cells))
            .collect()
    }

    #[test]
    fn a_generated_panel_places_each_control_in_the_first_free_cell() {
        let panel = Panel::generated(&boundary(vec![
            ranged("cutoff", "value", 800.0, 20.0, 20000.0),
            port("notes", "message"),
            PortInfo {
                variants: vec!["Hann".to_string()],
                ..port("window", "enum")
            },
        ]));
        assert_eq!(
            placed(&panel),
            [
                ("Cutoff", Cells::new([0, 0], [1, 2])),
                ("Window", Cells::new([1, 0], [1, 1])),
                ("Notes", Cells::new([0, 2], [4, 1])),
            ]
        );
        assert_eq!(panel.rows(), 3);
    }

    #[test]
    fn a_surface_panel_reads_row_by_row_whatever_the_list_order() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"level","label":"Low","at":[0,1]},
                    {"bind":"level","label":"Right","widget":"radial","at":[3,0]},
                    {"bind":"level","label":"Left","widget":"radial","at":[0,0]},
                    {"bind":"level","label":"Wide","widget":"radial","at":[1,1],"span":[2,2]}]"#),
            &boundary(vec![ranged("level", "value", 0.5, 0.0, 1.0)]),
        );
        assert_eq!(panel.warnings, Vec::<String>::new());
        assert_eq!(
            placed(&panel),
            [
                ("Left", Cells::new([0, 0], [1, 1])),
                ("Right", Cells::new([3, 0], [1, 1])),
                ("Low", Cells::new([0, 1], [1, 2])),
                ("Wide", Cells::new([1, 1], [2, 2])),
            ]
        );
        assert_eq!(panel.rows(), 3);
        assert_eq!(panel.cols, 4);
    }

    #[test]
    fn a_control_overlapping_one_before_it_is_skipped_with_a_warning() {
        let panel = Panel::from_surface(
            &doc(r#"[{"bind":"level","at":[0,0]},
                    {"bind":"level","label":"Under","widget":"radial","at":[0,1]}]"#),
            &boundary(vec![ranged("level", "value", 0.5, 0.0, 1.0)]),
        );
        assert_eq!(panel.controls.len(), 1);
        assert_eq!(panel.warnings.len(), 1, "{:?}", panel.warnings);
        assert!(
            panel.warnings[0].contains("`Under`") && panel.warnings[0].contains("overlaps"),
            "{:?}",
            panel.warnings
        );
    }

    #[test]
    fn every_message_goes_to_the_inputs_in_port() {
        let control = Control {
            bind: "cutoff".to_string(),
            label: "Cutoff".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind: Kind::Keyboard,
        };
        assert_eq!(control.address(), "/cutoff/in");
    }

    #[test]
    fn a_control_on_a_mixer_slots_input_draws_from_it_and_sends_to_it() {
        let mut mixer = boundary(vec![ranged("master", "value", 1.0, 0.0, 4.0)]);
        mixer.channels = vec![reuben_api::authoring::ChannelSlots {
            address: "/vox".to_string(),
            slots: vec![
                reuben_api::authoring::SlotInputs::default(),
                reuben_api::authoring::SlotInputs {
                    inputs: vec![ranged("tone", "value", 0.5, 0.0, 1.0)],
                    ..Default::default()
                },
            ],
        }];
        let panel = Panel::from_surface(&doc(r#"[{"bind":"/vox/s1/tone"}]"#), &mixer);
        assert!(panel.warnings.is_empty(), "{:?}", panel.warnings);
        let control = &panel.controls[0];
        assert_eq!(control.label, "Vox S1 Tone");
        assert!(matches!(control.kind, Kind::Value { rest, .. } if rest == 0.5));
        let message = control.message(Gesture::Set(0.25)).expect("a message");
        assert_eq!(message.address, "/vox/s1/tone/in");
    }

    #[test]
    fn a_value_is_sent_as_a_float_clamped_to_the_controls_range() {
        let value = |integer| Control {
            bind: "v".to_string(),
            label: "V".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind: Kind::Value {
                shape: Shape::Fader,
                min: Some(1.0),
                max: Some(16.0),
                rest: 4.0,
                integer,
                exponential: false,
                unit: String::new(),
            },
        };
        assert_eq!(args(value(false).message(Gesture::Set(2.4))), [json!(2.4)]);
        assert_eq!(
            args(value(false).message(Gesture::Set(99.0))),
            [json!(16.0)]
        );
        // A whole value still travels as a float: an integer atom would be a scale degree on a
        // note input, and a float is what every input kind accepts.
        let whole = args(value(true).message(Gesture::Set(2.6)));
        assert_eq!(whole, [json!(3.0)]);
        assert!(whole[0].is_f64());
        assert!(value(false).message(Gesture::Switch(true)).is_none());
    }

    #[test]
    fn switches_and_choices_send_their_payloads() {
        let control = |kind| Control {
            bind: "b".to_string(),
            label: "B".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind,
        };
        let toggle = control(Kind::Toggle { rest: false });
        assert_eq!(args(toggle.message(Gesture::Switch(true))), [json!(1.0)]);
        assert_eq!(args(toggle.message(Gesture::Switch(false))), [json!(0.0)]);

        let choice = control(Kind::Choice {
            variants: vec!["Hann".to_string(), "Rect".to_string()],
            rest: 0,
        });
        assert_eq!(args(choice.message(Gesture::Pick(1))), [json!("Rect")]);
        assert!(choice.message(Gesture::Pick(2)).is_none());
    }

    #[test]
    fn a_note_is_pitch_then_velocity_and_velocity_zero_releases_it() {
        let control = |kind| Control {
            bind: "notes".to_string(),
            label: "Notes".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind,
        };
        let keyboard = control(Kind::Keyboard);
        let down = args(keyboard.message(Gesture::Key {
            midi: 69,
            down: true,
        }));
        assert_eq!(down, [json!(69.0), json!(1.0)]);
        assert!(down[0].is_f64(), "an absolute pitch is a float atom");
        let up = args(keyboard.message(Gesture::Key {
            midi: 69,
            down: false,
        }));
        assert_eq!(up, [json!(69.0), json!(0.0)]);

        let held = control(Kind::NoteToggle {
            note: 60.0,
            velocity: 0.5,
        });
        assert_eq!(
            args(held.message(Gesture::Switch(true))),
            [json!(60.0), json!(0.5)]
        );
        assert_eq!(
            args(held.message(Gesture::Switch(false))),
            [json!(60.0), json!(0.0)]
        );

        let chord = control(Kind::ChordButton { degree: 4 });
        let pressed = args(chord.message(Gesture::Switch(true)));
        assert_eq!(pressed, [json!(4), json!(1.0)]);
        assert!(pressed[0].is_i64(), "a scale degree is an integer atom");
        assert_eq!(
            args(chord.message(Gesture::Switch(false))),
            [json!(4), json!(0.0)]
        );
    }

    #[test]
    fn the_unit_mapping_follows_the_curve_and_inverts() {
        assert_eq!(to_unit(5.0, 0.0, 10.0, false), 0.5);
        assert_eq!(from_unit(0.5, 0.0, 10.0, false), 5.0);
        let mid = from_unit(0.5, 20.0, 20000.0, true);
        assert!((mid - 632.455).abs() < 0.01, "{mid}");
        assert!((to_unit(mid, 20.0, 20000.0, true) - 0.5).abs() < 1e-9);
        // An exponential curve from zero has no logarithm to follow.
        assert_eq!(from_unit(0.5, 0.0, 10.0, true), 5.0);
        assert_eq!(to_unit(3.0, 4.0, 4.0, false), 0.0);
    }

    #[test]
    fn the_keyboard_lays_black_keys_over_the_gaps_they_sit_above() {
        let keys = keys(60, 8);
        let midi: Vec<u8> = keys.iter().map(|k| k.midi).collect();
        assert_eq!(midi, (60..=72).collect::<Vec<u8>>());
        assert_eq!(keys.iter().filter(|k| !k.black).count(), 8);

        assert_eq!(key_at(&keys, 0.5, 0.9), Some(60));
        assert_eq!(key_at(&keys, 0.9, 0.9), Some(60));
        assert_eq!(key_at(&keys, 0.9, 0.2), Some(61));
        assert_eq!(key_at(&keys, 1.1, 0.2), Some(61));
        assert_eq!(key_at(&keys, 1.5, 0.2), Some(62));
        // E to F has no black key between.
        assert_eq!(key_at(&keys, 3.0, 0.2), Some(65));
        assert_eq!(key_at(&keys, 7.5, 0.9), Some(72));
        assert_eq!(key_at(&keys, 8.0, 0.9), None);
        assert_eq!(key_at(&keys, -0.1, 0.9), None);
    }

    #[test]
    fn an_audio_input_with_a_gain_input_is_set_by_that_gain_and_not_warned_about() {
        let panel = Panel::generated(&boundary(vec![
            PortInfo {
                channel: Some(0),
                ..port("mic", "signal")
            },
            ranged("mic_gain", "value", 1.0, 0.0, 4.0),
            PortInfo {
                channel: Some(1),
                ..port("line", "signal")
            },
        ]));
        let binds: Vec<&str> = panel.controls.iter().map(|c| c.bind.as_str()).collect();
        assert_eq!(binds, ["mic_gain"]);
        assert_eq!(
            panel.warnings,
            ["input `line` reads an audio input channel and has no control"]
        );
    }
}
