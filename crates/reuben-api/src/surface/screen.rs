//! Checking a screen-surface control against the instrument's interface inputs, and placing a
//! screen doc's controls on its grid: the half of reading a screen doc that does not depend on how
//! a client draws.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::authoring::{Boundary, PortInfo, COLS_AT_LEAST_ONE, NAMES_NO_CONTROL, TOO_NARROW};
use crate::surface::grid::{footprint, lay_out, reflow, Cells, Item, Misplaced, Unplaceable};
use crate::surface::slot::{bound_input, split_slot_bind};
use crate::surface::{SurfaceControl, SurfaceDoc};

/// How a reader's message for a control it skips for having no place on the grid ends.
pub const SKIPPED: &str = " — skipped";

/// What every refusal of a control with no place on the grid says.
pub const NO_PLACE_ON_THE_GRID: &str = "has no place on the grid";

/// Whether `message` is a control refused for having no place on the grid.
pub fn is_no_place_on_the_grid(message: &str) -> bool {
    message.contains(NO_PLACE_ON_THE_GRID)
}

/// What every refusal says of an edit that moves nothing onto another control, but would let a
/// control a reader skips now take a cell first and so leave a control with no place.
pub const SKIPPED_TAKES_A_CELL: &str = "a control that is skipped now would take a cell first";

/// Whether `message` refuses an edit for letting a skipped control take a cell first. Such a
/// refusal also quotes the [`NO_PLACE_ON_THE_GRID`] reason of the control it leaves with no place,
/// so test this first.
pub fn is_skipped_takes_a_cell(message: &str) -> bool {
    message.contains(SKIPPED_TAKES_A_CELL)
}

/// Every widget kind the surface schema names, drawn or reserved.
const WIDGETS: [&str; 10] = [
    "fader",
    "radial",
    "param-toggle",
    "note-toggle",
    "chord-button",
    "xy-pad",
    "grid",
    "visualizer",
    "keyboard",
    "selector",
];

/// One screen control checked against its interface input, with the defaults filled in and the
/// narrowing clamped into the input's range.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenControl {
    pub bind: String,
    pub label: String,
    pub widget: String,
    /// The narrowed range of a `fader` or `radial`, falling back to the input's own; `None` for
    /// every other widget.
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub note: Option<i64>,
    pub velocity: f64,
    pub degree: Option<i32>,
}

/// One control of a screen doc checked against its interface input and placed on the grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub control: ScreenControl,
    pub cells: Cells,
    /// A warning for each adjustment made to the control.
    pub adjusted: Vec<String>,
}

/// The default label for an input: underscores become spaces and each word's first letter is
/// uppercased (`kick_step1` -> `Kick Step1`). A slot input's address reads as its channel, slot and
/// input (`/vox/s1/tone` -> `Vox S1 Tone`). Every surface-doc reader derives it the same way, so
/// the labels match across surfaces.
pub fn default_label(name: &str) -> String {
    if let Some((channel, index, input)) = split_slot_bind(name) {
        let channel = channel.trim_start_matches('/').replace('/', " ");
        return default_label(&format!("{channel} s{index} {input}"));
    }
    name.replace('_', " ")
        .split(' ')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// `value` held inside whichever of `min`/`max` are set.
pub fn clamp(value: f64, min: Option<f64>, max: Option<f64>) -> f64 {
    let value = min.map_or(value, |min| value.max(min));
    max.map_or(value, |max| value.min(max))
}

/// Whether a `selector` can drive this input: an enum with at least one variant to pick.
pub fn picks_a_variant(port: &PortInfo) -> bool {
    port.kind == "enum" && !port.variants.is_empty()
}

/// Whether a value control can drive this input: a held scalar, an integer, or a signal with a
/// declared range. A signal with none is audio.
pub fn takes_a_value(port: &PortInfo) -> bool {
    match port.kind.as_str() {
        "value" | "int" => true,
        "signal" => port.min.is_some() && port.max.is_some(),
        _ => false,
    }
}

/// Whether a `widget` from [`WIDGETS`] can drive `port`. A value widget sends a number and a note
/// widget sends a note, so each needs the input kind that takes one. A `grid` is a field of cells
/// that are steps or pads, so it takes either; a `visualizer` shows its input and sends nothing.
/// A `selector` sends one of an enum's variants, so it needs an enum that has some.
fn fits(widget: &str, port: &PortInfo) -> bool {
    match widget {
        "fader" | "radial" | "param-toggle" | "xy-pad" => takes_a_value(port),
        "note-toggle" | "chord-button" | "keyboard" => port.kind == "message",
        "grid" => takes_a_value(port) || port.kind == "message",
        "visualizer" => true,
        "selector" => picks_a_variant(port),
        // Unreachable while every widget in `WIDGETS` has an arm above: an unknown widget is
        // refused before this. A widget added there without one fits nothing until it gets one.
        _ => false,
    }
}

/// The widget a control with none drives `port` with: a fader for a value with no device channel,
/// a selector for an enum with variants; `None` for every other input.
fn default_widget(port: &PortInfo) -> Option<&'static str> {
    if port.channel.is_none() && takes_a_value(port) {
        Some("fader")
    } else if picks_a_variant(port) {
        Some("selector")
    } else {
        None
    }
}

/// Whether `port`'s kind is no reason to skip `control`: its widget, or the default one, can drive
/// it. A widget the schema does not name is a reason of its own, not the input's.
pub(crate) fn drives(control: &SurfaceControl, port: &PortInfo) -> bool {
    match control.widget.as_deref() {
        Some(widget) if !WIDGETS.contains(&widget) => true,
        Some(widget) => fits(widget, port),
        None => default_widget(port).is_some(),
    }
}

/// Checks one control of a screen doc against `boundary`. `Err` is why the control cannot be used;
/// `Ok` carries the resolved control and a warning for each adjustment made to it.
pub fn check_screen_control(
    control: &SurfaceControl,
    boundary: &Boundary,
) -> Result<(ScreenControl, Vec<String>), String> {
    let bind = &control.bind;
    let port = bound_input(boundary, bind)
        .map_err(|why| format!("surface control binds `{bind}`, {why} — skipped"))?;
    let label = control.label.clone().unwrap_or_else(|| default_label(bind));
    let widget = match control.widget.as_deref().or_else(|| default_widget(port)) {
        Some(widget) => widget,
        None => {
            return Err(format!(
                "surface control `{label}` binds `{bind}` ({}) with no `widget`, and that input \
                 has no default widget — skipped",
                port.kind
            ))
        }
    };
    if !WIDGETS.contains(&widget) {
        return Err(format!(
            "surface control `{label}` (input `{bind}`) names an unknown `{widget}` widget — skipped"
        ));
    }
    if !fits(widget, port) {
        return Err(format!(
            "surface control `{label}` (input `{bind}`) is a `{widget}`, which cannot drive a {} \
             input — skipped",
            port.kind
        ));
    }
    let mut adjusted = Vec::new();
    let (mut min, mut max) = (None, None);
    let mut note = None;
    let mut degree = None;
    match widget {
        "fader" | "radial" => {
            let mut narrow = |name: &str, given: Option<f64>, declared: Option<f64>| {
                let Some(given) = given else { return declared };
                let inside = clamp(given, port.min, port.max);
                if inside != given {
                    adjusted.push(format!(
                        "surface control `{label}`: {name} {given} is outside the input's range \
                         — using {inside}"
                    ));
                }
                Some(inside)
            };
            let low = narrow("min", control.min, port.min);
            let high = narrow("max", control.max, port.max);
            // A range with nothing in it clamps every send to one value while the widget still
            // shows travel; the input's own range is the honest fallback.
            (min, max) = match (low, high) {
                (Some(low), Some(high)) if low > high => {
                    adjusted.push(format!(
                        "surface control `{label}`: min {low} is above max {high} — using the \
                         input's own range"
                    ));
                    (port.min, port.max)
                }
                range => range,
            };
        }
        "note-toggle" => {
            note = Some(control.note.ok_or_else(|| {
                format!("note-toggle `{label}` (input `{bind}`) has no `note` — skipped")
            })?);
        }
        "chord-button" => {
            degree = Some(
                control
                    .degree
                    .and_then(|degree| i32::try_from(degree).ok())
                    .ok_or_else(|| {
                        format!("chord-button `{label}` (input `{bind}`) has no `degree` — skipped")
                    })?,
            );
        }
        _ => {}
    }
    Ok((
        ScreenControl {
            bind: bind.clone(),
            label,
            widget: widget.to_string(),
            min,
            max,
            note,
            velocity: control.velocity.unwrap_or(1.0),
            degree,
        },
        adjusted,
    ))
}

/// Checks every control of a screen doc against `boundary` and places it on the doc's grid, in doc
/// order. `Err` is why a control is skipped.
///
/// A control that fails its own check takes no cells. Of the rest, those with an `at` are placed
/// first, in doc order, and one that runs off the grid or overlaps one placed before it is
/// skipped; then each with no `at` takes the first free cell its footprint fits.
pub fn check_screen_doc(doc: &SurfaceDoc, boundary: &Boundary) -> Vec<Result<Placed, String>> {
    let cols = doc.grid_cols();
    let checked: Vec<Result<(ScreenControl, Vec<String>), String>> = (doc.controls.iter())
        .map(|control| check_screen_control(control, boundary))
        .collect();
    let items: Vec<Option<Item>> = (doc.controls.iter().zip(&checked))
        .map(|(control, checked)| {
            let (screen, _) = checked.as_ref().ok()?;
            Some(Item {
                at: control.at,
                span: footprint(control.span, &screen.widget, cols),
            })
        })
        .collect();
    let laid = lay_out(&items, cols);
    let screens: Vec<Option<&ScreenControl>> = (checked.iter())
        .map(|checked| checked.as_ref().ok().map(|(screen, _)| screen))
        .collect();
    (checked.iter().zip(&items).zip(laid))
        .map(|((checked, item), laid)| {
            let (control, adjusted) = checked.clone()?;
            let item = item.expect("a checked control has an item");
            match laid.expect("a checked control is laid out") {
                Ok(cells) => Ok(Placed {
                    control,
                    cells,
                    adjusted,
                }),
                Err(why) => Err(no_place(&control, item, why, &screens, cols)),
            }
        })
        .collect()
}

/// Why `control`, the layout's `item`, has no place on a grid `cols` wide, as a reader skipping it
/// says it. A refusal that skips nothing drops the [`SKIPPED`] ending.
fn no_place(
    control: &ScreenControl,
    item: Item,
    why: Misplaced,
    screens: &[Option<&ScreenControl>],
    cols: usize,
) -> String {
    let [w, h] = item.span;
    let placed = match item.at {
        Some([col, row]) => format!("at {col},{row} spanning {w}x{h}"),
        None => format!("spanning {w}x{h}"),
    };
    let reason = match why {
        Misplaced::Empty => "it spans no cell".to_string(),
        Misplaced::OffGrid if item.at.is_some() => {
            format!("{placed}, it runs past the grid's {cols} column(s)")
        }
        Misplaced::OffGrid => format!("{placed}, it is wider than the grid's {cols} column(s)"),
        Misplaced::Overlaps(index) => {
            let other = screens[index].expect("only a placed control is overlapped");
            format!(
                "{placed}, it overlaps `{}` (input `{}`)",
                other.label, other.bind
            )
        }
    };
    format!(
        "surface control `{}` (input `{}`) {NO_PLACE_ON_THE_GRID}: {reason}{SKIPPED}",
        control.label, control.bind
    )
}

/// What every refusal of a place whose footprint would run past the grid's width says.
pub const PAST_THE_RIGHT_EDGE: &str = "runs past the grid's right edge";

/// Whether `message` refuses a place for running past the grid's width.
pub fn is_past_the_right_edge(message: &str) -> bool {
    message.contains(PAST_THE_RIGHT_EDGE)
}

/// What every refusal of a place whose `span` has a side of zero says.
pub const COVERS_NO_CELL: &str = "covers no cell";

/// Whether `message` refuses a place for a `span` that covers no cell.
pub fn is_covers_no_cell(message: &str) -> bool {
    message.contains(COVERS_NO_CELL)
}

/// One control a place moved: its index, the cell its top-left corner was on (`None` for a control
/// that had no place and no `at`), and the cell it is on now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    pub index: usize,
    pub from: Option<[usize; 2]>,
    pub to: [usize; 2],
}

/// A screen doc with one control placed on its grid, and every control whose cell that changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub doc: SurfaceDoc,
    pub moved: Vec<Moved>,
}

/// `doc` with the control at `index` placed at `at`, reflowing what it lands on, as
/// [`grid::reflow`](crate::surface::grid::reflow) moves it. `span`, when given, becomes the
/// control's span; left out, the control keeps its footprint. `Err` says why it cannot be placed.
///
/// The controls are laid out as a reader places them, against `boundary`, and only a control the
/// reflow moves is written with a new `at`, or one with no `at` that would otherwise fall into a
/// cell the place frees: every other control is written as it was. A place that would let a skipped
/// control take a cell first, leaving another control with no place, is refused.
pub fn place(
    doc: &SurfaceDoc,
    boundary: &Boundary,
    index: usize,
    at: [usize; 2],
    span: Option<[usize; 2]>,
) -> Result<Placement, String> {
    let cols = doc.grid_cols();
    let len = doc.controls.len();
    let Some(control) = doc.controls.get(index) else {
        return Err(format!(
            "index {index} {NAMES_NO_CONTROL}: the surface doc has {len} control(s)"
        ));
    };
    let (screen, _) = check_screen_control(control, boundary)
        .map_err(|why| format!("control {index} cannot be placed: {}", unskipped(&why)))?;
    let given = span;
    let span = given.unwrap_or_else(|| footprint(control.span, &screen.widget, cols));
    let before = check_screen_doc(doc, boundary);
    let cells: Vec<Option<Cells>> = (before.iter())
        .map(|placed| placed.as_ref().ok().map(|placed| placed.cells))
        .collect();
    let [w, h] = span;
    let laid = reflow(&cells, cols, index, at, span).map_err(|why| match why {
        Unplaceable::NoControl => unreachable!("the index names a control"),
        Unplaceable::Empty => {
            format!("span {w}x{h} {COVERS_NO_CELL}: a span is at least one cell each way")
        }
        Unplaceable::OffGrid => format!(
            "control {index} at {},{} spanning {w}x{h} {PAST_THE_RIGHT_EDGE}: the grid is {cols} \
             column(s) wide",
            at[0], at[1]
        ),
    })?;

    let mut placed = doc.clone();
    placed.controls[index].at = Some(at);
    // A span left out stays left out, so a default footprint keeps following the widget.
    if given.is_some() {
        placed.controls[index].span = given;
    }
    let mut moved = Vec::new();
    for (other, (was, now)) in cells.iter().zip(&laid).enumerate() {
        let Some(now) = now else { continue };
        let to = [now.col, now.row];
        let from = was.map(|was| [was.col, was.row]).or(doc.controls[other].at);
        if from == Some(to) {
            continue;
        }
        placed.controls[other].at = Some(to);
        moved.push(Moved {
            index: other,
            from,
            to,
        });
    }
    let wanted: Vec<Option<[usize; 2]>> = (laid.iter())
        .map(|cells| cells.map(|cells| [cells.col, cells.row]))
        .collect();
    // The reflow can leave a control with no `at` to fall into a cell the place freed.
    pin_unplaced(&mut placed, boundary, &wanted);
    // The reflow moves every placed control clear, so only a skipped one can take a cell first.
    match displaced(&placed, &before, index, boundary) {
        Some(why) => Err(format!("{SKIPPED_TAKES_A_CELL}, so {why}")),
        None => Ok(Placement { doc: placed, moved }),
    }
}

/// Write the cell it is wanted on as the `at` of each control of `doc` that has none and that a
/// reader would lay elsewhere (`wanted[i]` is control `i`'s cell, `None` for one with no wish), and
/// return the indexes written.
///
/// A control with no `at` takes the first free cell after every placed one, so writing one `at` can
/// move another. Each pass writes the `at` of at least one such control, and a control with an `at`
/// is laid where it says, so this ends.
pub(crate) fn pin_unplaced(
    doc: &mut SurfaceDoc,
    boundary: &Boundary,
    wanted: &[Option<[usize; 2]>],
) -> Vec<usize> {
    let mut pinned = Vec::new();
    loop {
        let relaid = check_screen_doc(doc, boundary);
        let before = pinned.len();
        for (index, (want, got)) in wanted.iter().zip(&relaid).enumerate() {
            let Some(want) = want else { continue };
            let control = &mut doc.controls[index];
            let stays = got
                .as_ref()
                .is_ok_and(|got| [got.cells.col, got.cells.row] == *want);
            if control.at.is_none() && !stays {
                control.at = Some(*want);
                pinned.push(index);
            }
        }
        if pinned.len() == before {
            return pinned;
        }
    }
}

/// A screen doc with its grid width set, and each control that was written an `at` to stay put.
#[derive(Debug, Clone, PartialEq)]
pub struct Resized {
    pub doc: SurfaceDoc,
    /// Each control with no `at` that the new width would have laid out elsewhere, with the cell it
    /// stays on; `from` is `None`, since the doc never named one.
    pub pinned: Vec<Moved>,
}

/// `doc` with its grid `cols` wide. `Err` says why it cannot be.
///
/// No control moves. A control that has no `at` is laid out by the grid's width, so one that the
/// new width would put elsewhere is written the `at` of the cell it is on. A default-span
/// keyboard is as wide as the grid and follows it. A control placed now whose footprint at the new
/// width runs past it refuses the change, naming each by its `bind`; a control a reader already
/// skips is not named and blocks nothing.
pub fn set_cols(doc: &SurfaceDoc, boundary: &Boundary, cols: usize) -> Result<Resized, String> {
    if cols < 1 {
        return Err(format!(
            "{COLS_AT_LEAST_ONE}: a grid is at least one cell wide"
        ));
    }
    let before = check_screen_doc(doc, boundary);
    let sticking_out: Vec<String> = (before.iter().zip(&doc.controls))
        .filter_map(|(placed, control)| {
            let placed = placed.as_ref().ok()?;
            let span = footprint(control.span, &placed.control.widget, cols);
            let cells = Cells::new([placed.cells.col, placed.cells.row], span);
            let needs = cells.col.saturating_add(cells.w);
            (!cells.fits(cols)).then(|| format!("`{}` (needs {needs})", control.bind))
        })
        .collect();
    if !sticking_out.is_empty() {
        return Err(format!(
            "a grid {cols} column(s) wide {TOO_NARROW}: {} would run off its right edge",
            sticking_out.join(", ")
        ));
    }
    let mut resized = doc.clone();
    resized.cols = Some(cols);
    let wanted: Vec<Option<[usize; 2]>> = (before.iter())
        .map(|placed| placed.as_ref().ok().map(|p| [p.cells.col, p.cells.row]))
        .collect();
    let pinned = (pin_unplaced(&mut resized, boundary, &wanted).into_iter())
        .map(|index| Moved {
            index,
            from: None,
            to: wanted[index].expect("a pinned control is wanted"),
        })
        .collect();
    // Nothing placed moves, so only a skipped control the new width fits can take a cell first.
    if let Some(why) = left_without_place(&check_screen_doc(&resized, boundary), &before, None) {
        return Err(format!("{SKIPPED_TAKES_A_CELL}, so {why}"));
    }
    Ok(Resized {
        doc: resized,
        pinned,
    })
}

/// `why` a reader skips a control, as a refusal says it: a refusal writes nothing, so it skips
/// nothing, and the reader's ending is dropped.
fn unskipped(why: &str) -> String {
    why.strip_suffix(SKIPPED).unwrap_or(why).to_string()
}

/// Why the control at `index` of `doc`, just written, cannot stay: it has no place on the grid,
/// or it leaves a control placed in `before` with none. `None` when it can.
pub(crate) fn displaced(
    doc: &SurfaceDoc,
    before: &[Result<Placed, String>],
    index: usize,
    boundary: &Boundary,
) -> Option<String> {
    let after = check_screen_doc(doc, boundary);
    if let Err(why) = &after[index] {
        return Some(unskipped(why));
    }
    left_without_place(&after, before, Some(index))
}

/// Why a control placed in `before` has no place in `after`, the same doc read again; `except`, a
/// control the edit wrote itself, is not looked at. `None` when every one kept a place.
fn left_without_place(
    after: &[Result<Placed, String>],
    before: &[Result<Placed, String>],
    except: Option<usize>,
) -> Option<String> {
    (after.iter().enumerate())
        .filter(|(other, _)| Some(*other) != except)
        .find_map(|(other, placed)| match (before.get(other), placed) {
            (Some(Ok(_)), Err(why)) => Some(format!(
                "it would leave another control with no place: {}",
                unskipped(why)
            )),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authoring::{Boundary, PortInfo};
    use crate::surface::SurfaceControl;

    #[test]
    fn default_labels_uppercase_each_word_and_nothing_else() {
        assert_eq!(default_label("kick_step1"), "Kick Step1");
        assert_eq!(default_label("mix2out"), "Mix2out");
        assert_eq!(default_label("tempo"), "Tempo");
        assert_eq!(default_label("/vox/s1/low_cut"), "Vox S1 Low Cut");
    }

    fn value_port(name: &str) -> PortInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "kind": "value", "min": 0.0, "max": 1.0, "default": 0.5
        }))
        .expect("a port")
    }

    fn boundary() -> Boundary {
        serde_json::from_value(serde_json::json!({
            "instrument": "toy",
            "inputs": [
                value_port("level"),
                {"name": "notes", "kind": "message"},
                {"name": "mode", "kind": "enum", "variants": ["a", "b"]},
                {"name": "audio", "kind": "signal"},
                {"name": "blank", "kind": "enum"},
            ],
            "outputs": [],
        }))
        .expect("a boundary")
    }

    fn control(json: &str) -> SurfaceControl {
        serde_json::from_str(json).expect("a control")
    }

    #[test]
    fn the_widgets_are_the_ones_the_surface_schema_allows() {
        let text = include_str!("../../../../surfaces/surface.schema.json");
        let schema: serde_json::Value = serde_json::from_str(text).expect("the schema parses");
        let allowed = schema
            .pointer("/$defs/control/properties/widget/enum")
            .and_then(serde_json::Value::as_array)
            .expect("the schema lists its widgets");
        let allowed: Vec<&str> = allowed
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(allowed, WIDGETS);
    }

    #[test]
    fn every_widget_fits_some_input() {
        let inputs = boundary().inputs;
        for widget in WIDGETS {
            assert!(inputs.iter().any(|port| fits(widget, port)), "{widget}");
        }
    }

    #[test]
    fn screen_accepts_reserved_widgets() {
        for (bind, widget) in [
            ("level", "xy-pad"),
            ("level", "grid"),
            ("notes", "grid"),
            ("level", "visualizer"),
            ("notes", "keyboard"),
        ] {
            let c = control(&format!(r#"{{"bind":"{bind}","widget":"{widget}"}}"#));
            let (screen, _) = check_screen_control(&c, &boundary()).expect(widget);
            assert_eq!(screen.widget, widget);
        }
    }

    #[test]
    fn screen_refuses_a_widget_that_does_not_fit_its_inputs_kind() {
        for (bind, widget, kind) in [
            ("notes", "fader", "message"),
            ("notes", "radial", "message"),
            ("notes", "param-toggle", "message"),
            ("notes", "xy-pad", "message"),
            ("mode", "fader", "enum"),
            ("audio", "fader", "signal"),
            ("level", "keyboard", "value"),
            ("level", "note-toggle", "value"),
            ("level", "chord-button", "value"),
            ("mode", "grid", "enum"),
            ("level", "selector", "value"),
            ("notes", "selector", "message"),
            ("audio", "selector", "signal"),
            ("blank", "selector", "enum"),
        ] {
            let c = control(&format!(
                r#"{{"bind":"{bind}","widget":"{widget}","note":60,"degree":1}}"#
            ));
            let error = check_screen_control(&c, &boundary()).expect_err(widget);
            assert!(
                error.contains(&format!("`{widget}`, which cannot drive a {kind} input")),
                "{bind} {widget}: {error}"
            );
        }
    }

    #[test]
    fn screen_accepts_each_shipped_widget_on_the_kind_it_fits() {
        for json in [
            r#"{"bind":"level","widget":"fader"}"#,
            r#"{"bind":"level","widget":"radial"}"#,
            r#"{"bind":"level","widget":"param-toggle"}"#,
            r#"{"bind":"notes","widget":"note-toggle","note":60}"#,
            r#"{"bind":"notes","widget":"chord-button","degree":2}"#,
            r#"{"bind":"mode","widget":"selector"}"#,
        ] {
            check_screen_control(&control(json), &boundary()).expect(json);
        }
    }

    #[test]
    fn an_enum_control_with_no_widget_is_a_selector_with_no_range_or_payload() {
        let c = control(r#"{"bind":"mode","min":0,"max":1,"note":60,"degree":1}"#);
        let (screen, warnings) = check_screen_control(&c, &boundary()).expect("ok");
        assert_eq!(screen.widget, "selector");
        assert_eq!(screen.label, "Mode");
        assert_eq!((screen.min, screen.max), (None, None));
        assert_eq!((screen.note, screen.degree), (None, None));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn an_enum_with_no_variants_has_no_default_widget() {
        let error = check_screen_control(&control(r#"{"bind":"blank"}"#), &boundary())
            .expect_err("no variant to pick");
        assert!(error.contains("no default widget"), "{error}");
    }

    #[test]
    fn screen_refuses_unknown_bind_and_missing_payloads() {
        for json in [
            r#"{"bind":"nope"}"#,
            r#"{"bind":"notes","widget":"note-toggle"}"#,
            r#"{"bind":"notes","widget":"chord-button"}"#,
            r#"{"bind":"level","widget":"sparkle"}"#,
        ] {
            let error = check_screen_control(&control(json), &boundary()).expect_err(json);
            assert!(
                error.contains("nope") || error.contains("level") || error.contains("notes"),
                "{json}: {error}"
            );
        }
    }

    fn doc(cols: Option<usize>, controls: serde_json::Value) -> SurfaceDoc {
        serde_json::from_value(serde_json::json!({
            "instrument": "toy", "cols": cols, "controls": controls
        }))
        .expect("a doc")
    }

    fn cells(found: &[Result<Placed, String>]) -> Vec<Result<Cells, &str>> {
        (found.iter())
            .map(|f| f.as_ref().map(|p| p.cells).map_err(String::as_str))
            .collect()
    }

    #[test]
    fn a_doc_places_each_control_at_its_footprint() {
        let found = check_screen_doc(
            &doc(
                None,
                serde_json::json!([
                    {"bind": "level", "at": [0, 0]},
                    {"bind": "level", "widget": "radial", "at": [1, 0], "span": [2, 2]},
                    {"bind": "notes", "widget": "keyboard", "at": [0, 2]},
                    {"bind": "mode", "at": [3, 0]}
                ]),
            ),
            &boundary(),
        );
        assert_eq!(
            cells(&found),
            [
                Ok(Cells::new([0, 0], [1, 2])),
                Ok(Cells::new([1, 0], [2, 2])),
                Ok(Cells::new([0, 2], [4, 1])),
                Ok(Cells::new([3, 0], [1, 1])),
            ]
        );
        let placed = found[0].as_ref().expect("placed");
        assert_eq!(placed.control.widget, "fader");
        assert!(placed.adjusted.is_empty());
    }

    #[test]
    fn a_later_control_overlapping_an_earlier_one_is_skipped_with_a_warning() {
        let found = check_screen_doc(
            &doc(
                None,
                serde_json::json!([
                    {"bind": "level", "label": "First", "at": [0, 0]},
                    {"bind": "mode", "label": "Second", "at": [0, 1]},
                    {"bind": "mode", "at": [3, 0], "span": [2, 1]},
                    {"bind": "level", "widget": "radial", "at": [1, 0], "span": [0, 1]}
                ]),
            ),
            &boundary(),
        );
        assert!(found[0].is_ok());
        let overlap = found[1].as_ref().expect_err("overlaps the fader");
        assert_eq!(
            overlap,
            "surface control `Second` (input `mode`) has no place on the grid: at 0,1 spanning \
             1x1, it overlaps `First` (input `level`) — skipped"
        );
        let off = found[2].as_ref().expect_err("off the grid");
        assert!(
            off.contains("at 3,0 spanning 2x1, it runs past the grid's 4 column(s)"),
            "{off}"
        );
        let empty = found[3].as_ref().expect_err("spans nothing");
        assert!(empty.contains("it spans no cell"), "{empty}");
        for why in [overlap, off, empty] {
            assert!(is_no_place_on_the_grid(why), "{why}");
        }
    }

    #[test]
    fn a_hand_edited_control_at_or_spanning_the_largest_index_is_skipped_with_a_warning() {
        let found = check_screen_doc(
            &doc(
                None,
                serde_json::json!([
                    {"bind": "mode", "label": "Far", "at": [usize::MAX, 0]},
                    {"bind": "mode", "label": "Wide", "at": [0, 0], "span": [usize::MAX, 1]},
                    {"bind": "mode", "at": [0, 0]}
                ]),
            ),
            &boundary(),
        );
        for (index, label) in [(0, "Far"), (1, "Wide")] {
            let why = found[index].as_ref().expect_err(label);
            assert!(why.contains(&format!("`{label}`")), "{why}");
            assert!(why.contains("runs past the grid"), "{why}");
        }
        assert!(found[2].is_ok());
    }

    #[test]
    fn a_control_with_no_at_is_placed_after_every_placed_one() {
        let found = check_screen_doc(
            &doc(
                Some(2),
                serde_json::json!([
                    {"bind": "mode"},
                    {"bind": "nope", "at": [0, 0]},
                    {"bind": "level", "at": [0, 0]},
                    {"bind": "notes", "widget": "keyboard"},
                    {"bind": "mode", "span": [3, 1]}
                ]),
            ),
            &boundary(),
        );
        assert_eq!(
            found[0].as_ref().map(|p| p.cells),
            Ok(Cells::new([1, 0], [1, 1]))
        );
        assert!(found[1].as_ref().is_err_and(|why| why.contains("nope")));
        assert_eq!(
            found[2].as_ref().map(|p| p.cells),
            Ok(Cells::new([0, 0], [1, 2]))
        );
        assert_eq!(
            found[3].as_ref().map(|p| p.cells),
            Ok(Cells::new([0, 2], [2, 1]))
        );
        let wide = found[4].as_ref().expect_err("wider than the grid");
        assert!(
            wide.contains("spanning 3x1, it is wider than the grid's 2 column(s)"),
            "{wide}"
        );
    }

    #[test]
    fn screen_clamps_narrowing_with_a_warning() {
        let c = control(r#"{"bind":"level","min":-5}"#);
        let (screen, warnings) = check_screen_control(&c, &boundary()).expect("ok");
        assert_eq!(screen.min, Some(0.0));
        assert_eq!(screen.widget, "fader");
        assert_eq!(screen.label, "Level");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}
