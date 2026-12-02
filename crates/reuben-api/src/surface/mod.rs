//! A surface doc: the presentation layer over an instrument's interface inputs, in the format
//! `surfaces/surface.schema.json` defines. One doc shape serves both kinds of control surface: a
//! screen doc (`<stem>.json`) and a MIDI map (`<stem>.midi.json`). The third kind, a mixer surface
//! (`<stem>.mixer.json`), has a shape of its own: see [`mixer`].
//!
//! A surface doc names inputs and says how to present or drive them — on a mixer's screen doc or
//! MIDI map, its channel slots' inputs too ([`slot`]); it carries no ranges or defaults of its own
//! beyond an optional narrowing. Checking a screen control against the instrument is
//! [`screen::check_screen_control`].

pub mod grid;
pub mod midi;
pub mod mixer;
pub mod pattern;
pub mod screen;
pub mod slot;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use reuben_document::text_hash;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use grid::{Cells, DEFAULT_COLS};
pub use midi::{check_midi_control, MidiKind, MidiRoute, MidiSource, Scale};
pub use mixer::{
    mixer_surface_hash, render_mixer_surface, ChannelLook, MixerSurface, MIXER_TEMPLATE,
};
pub use pattern::{NumberPattern, NumberSet, PatternError};
pub use screen::{
    check_screen_control, check_screen_doc, clamp, default_label, is_covers_no_cell,
    is_no_place_on_the_grid, is_past_the_right_edge, is_skipped_takes_a_cell, picks_a_variant,
    place, set_cols, takes_a_value, Moved, Placed, Placement, Resized, ScreenControl,
    COVERS_NO_CELL, NO_PLACE_ON_THE_GRID, PAST_THE_RIGHT_EDGE, SKIPPED_TAKES_A_CELL,
};
pub use slot::{
    bindable_inputs, bound_input, input_address, rebind, relocate, slot_bind, split_slot_bind,
    undone, SlotChange,
};

/// The one `surface_version` this reader knows.
const SURFACE_VERSION: i64 = 1;

/// Which of an instrument's surface docs an edit or read addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    Screen,
    Midi,
    Mixer,
}

impl SurfaceKind {
    pub const ALL: [SurfaceKind; 3] = [Self::Screen, Self::Midi, Self::Mixer];

    /// What this kind appends to the instrument's stem, before `.json`.
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Screen => "",
            Self::Midi => ".midi",
            Self::Mixer => ".mixer",
        }
    }
}

/// The content hash and the rendered lines of `text` read as a surface doc of `kind`, or `None`
/// when it is not one.
pub fn surface_view(text: &str, kind: SurfaceKind) -> Option<(String, String)> {
    match kind {
        SurfaceKind::Mixer => {
            let doc = MixerSurface::parse(text).ok()?;
            Some((mixer_surface_hash(&doc), render_mixer_surface(&doc)))
        }
        SurfaceKind::Screen | SurfaceKind::Midi => {
            let doc = SurfaceDoc::parse(text).ok()?;
            Some((surface_hash(&doc), render_surface(&doc, kind)))
        }
    }
}

/// A parsed surface doc. Unknown keys are ignored, as the other readers of this format ignore them.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct SurfaceDoc {
    /// The instrument the doc was written for.
    pub instrument: String,
    /// A screen doc's grid width, in cells; 4 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<usize>,
    #[serde(default)]
    pub controls: Vec<SurfaceControl>,
}

/// One entry of a surface doc's `controls`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct SurfaceControl {
    /// The interface input's name; on a mixer's screen doc or MIDI map, a channel slot input's
    /// address, `/<channel>/s<i>/<input>`, too.
    pub bind: String,
    /// The name shown; defaults to the input's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    // A string, not an enum: a kind this reader does not know is a skipped control, not a doc
    // that fails to parse.
    /// The widget: `fader`, `radial`, `param-toggle`, `note-toggle`, `chord-button`, `xy-pad`,
    /// `grid`, `visualizer`, `keyboard` or `selector`. Omit for a value input's default fader or
    /// an enum input's default selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widget: Option<String>,
    /// The grid cell its top-left corner sits in, `[col, row]`, both from 0. A control with none
    /// is placed in the first free cell its footprint fits, after every control that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<[usize; 2]>,
    /// How many grid cells it covers, `[w, h]`. Omit for its widget's default: a `fader` is 1x2, a
    /// `keyboard` the grid's full width by 1, and every other widget 1x1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<[usize; 2]>,
    /// A narrower minimum than the input's own, clamped into its range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// A narrower maximum than the input's own, clamped into its range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// The MIDI note a `note-toggle` holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<i64>,
    /// The velocity a `note-toggle` plays at, 0 to 1; defaults to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub velocity: Option<f64>,
    /// The scale degree a `chord-button` plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degree: Option<i64>,
    /// The MIDI messages that drive this input, such as `{"kind": "cc", "channel": 1, "cc": 74}`;
    /// read only from a MIDI map.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "midi_source"
    )]
    pub midi: Option<MidiSource>,
}

/// The message a `midi` written as an address string, the shape before `{kind, channel, cc}`, is
/// refused with.
pub const MIDI_IS_AN_OBJECT: &str = "`midi` is now an object: `{kind, channel, cc}`";

/// A control's `midi`, refusing the address string it once was by naming the shape that replaced
/// it, rather than serde's generic "invalid type".
fn midi_source<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<MidiSource>, D::Error> {
    // A visitor rather than a detour through `serde_json::Value`, so an error inside the object
    // keeps the line and column the parser puts on it.
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Option<MidiSource>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object `{kind, channel, cc}`")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Err(E::custom(MIDI_IS_AN_OBJECT))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            MidiSource::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
    }

    deserializer.deserialize_any(Visitor)
}

/// Why a surface doc could not be used.
#[derive(Debug)]
pub enum SurfaceError {
    Parse(serde_json::Error),
    /// The doc declares a `surface_version` other than the one this reader knows.
    Version(serde_json::Value),
    /// The doc's `template` is not the one this reader reads: a control surface has none, and a
    /// mixer surface's is [`MIXER_TEMPLATE`].
    Template(serde_json::Value),
}

impl fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "is not a surface doc: {e}"),
            Self::Version(found) => write!(
                f,
                "declares surface_version {found}; only version {SURFACE_VERSION} is read"
            ),
            Self::Template(found) => write!(f, "is a surface of template {found}, not this one"),
        }
    }
}

impl SurfaceDoc {
    /// The grid's width in cells: `cols`, else [`grid::DEFAULT_COLS`]. A grid is never narrower
    /// than one cell.
    pub fn grid_cols(&self) -> usize {
        self.cols.unwrap_or(grid::DEFAULT_COLS).max(1)
    }

    pub fn parse(text: &str) -> Result<Self, SurfaceError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(SurfaceError::Parse)?;
        // Checked before the shape: a newer version may have a shape this reader would misreport
        // as malformed.
        let version = value.get("surface_version").cloned().unwrap_or_default();
        if version.as_i64() != Some(SURFACE_VERSION) {
            return Err(SurfaceError::Version(version));
        }
        // Unknown keys are otherwise ignored, so without this a mixer surface would read as a doc
        // with no controls, and a rewrite would drop everything it holds.
        if let Some(template) = value.get("template") {
            return Err(SurfaceError::Template(template.clone()));
        }
        // Read again from the text, not from `value`, so a shape error carries its line and
        // column.
        serde_json::from_str(text).map_err(SurfaceError::Parse)
    }

    /// The canonical bytes a write puts on disk, less the trailing newline. `surface_version`
    /// leads because a reader checks it before the shape. A rewrite drops keys the parser ignores;
    /// the schema forbids unknown keys, so nothing valid is lost.
    pub fn to_json_pretty(&self) -> String {
        #[derive(Serialize)]
        struct Wire<'a> {
            surface_version: i64,
            #[serde(flatten)]
            doc: &'a SurfaceDoc,
        }
        serde_json::to_string_pretty(&Wire {
            surface_version: SURFACE_VERSION,
            doc: self,
        })
        .expect("a surface doc is plain data")
    }

    /// The whole text a write puts on disk: [`to_json_pretty`](Self::to_json_pretty) and its
    /// trailing newline.
    pub fn to_file_text(&self) -> String {
        let mut text = self.to_json_pretty();
        text.push('\n');
        text
    }
}

/// The identity of a surface doc: a hash over its [`SurfaceDoc::to_json_pretty`] bytes, so two
/// spellings of one doc agree. An opaque token, compared for equality only.
pub fn surface_hash(doc: &SurfaceDoc) -> String {
    text_hash(doc.to_json_pretty().as_bytes())
}

/// The controls of `doc`, one per line, as every surface edit and restore answers with. A MIDI
/// map shows what drives each input; a screen doc shows how each is drawn, and where: `at col,row`
/// and `span wxh` when the control sets them. A narrowed range is appended as `min..max`, with the
/// unset end left blank.
pub fn render_surface(doc: &SurfaceDoc, surface: SurfaceKind) -> String {
    let mut lines = Vec::with_capacity(doc.controls.len());
    for (index, control) in doc.controls.iter().enumerate() {
        let mut line = match surface {
            SurfaceKind::Midi => match &control.midi {
                Some(midi) => format!("{index} {} \u{2190} {midi}", control.bind),
                None => format!("{index} {} \u{2190} ?", control.bind),
            },
            // A mixer surface holds no controls; its own renderer is `render_mixer_surface`.
            SurfaceKind::Screen | SurfaceKind::Mixer => format!(
                "{index} {} {} {}",
                control.bind,
                control.widget.as_deref().unwrap_or("-"),
                control
                    .label
                    .clone()
                    .unwrap_or_else(|| default_label(&control.bind))
            ),
        };
        if surface == SurfaceKind::Screen {
            if let Some([col, row]) = control.at {
                line.push_str(&format!(" at {col},{row}"));
            }
            if let Some([w, h]) = control.span {
                line.push_str(&format!(" span {w}x{h}"));
            }
        }
        if control.min.is_some() || control.max.is_some() {
            let end = |v: Option<f64>| v.map(|v| v.to_string()).unwrap_or_default();
            line.push_str(&format!(" {}..{}", end(control.min), end(control.max)));
        }
        lines.push(line);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn a_doc_parses_with_only_its_required_keys() {
        let doc = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"toy","controls":[{"bind":"level"}]}"#,
        )
        .expect("parses");
        assert_eq!(doc.instrument, "toy");
        assert_eq!(doc.cols, None);
        assert_eq!(doc.controls.len(), 1);
        assert_eq!(doc.controls[0].bind, "level");
        assert_eq!(doc.controls[0].widget, None);
    }

    #[test]
    fn a_doc_keeps_every_presentation_key() {
        let doc = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"toy","cols":7,"controls":[
                {"bind":"n","label":"C","widget":"note-toggle","at":[2,3],"span":[2,1],"note":60,
                 "velocity":0.5,"min":0,"max":1,"degree":2}]}"#,
        )
        .expect("parses");
        assert_eq!(doc.cols, Some(7));
        assert_eq!(
            doc.controls[0],
            SurfaceControl {
                bind: "n".to_string(),
                label: Some("C".to_string()),
                widget: Some("note-toggle".to_string()),
                at: Some([2, 3]),
                span: Some([2, 1]),
                min: Some(0.0),
                max: Some(1.0),
                note: Some(60),
                velocity: Some(0.5),
                degree: Some(2),
                midi: None,
            }
        );
    }

    #[test]
    fn a_retired_group_key_is_ignored() {
        let doc = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"toy","controls":[
                {"bind":"level","group":"mix"}]}"#,
        )
        .expect("parses");
        assert_eq!(doc.controls[0].bind, "level");
        assert!(!doc.to_json_pretty().contains("group"));
    }

    #[test]
    fn the_grid_is_cols_wide_else_four_and_never_narrower_than_one() {
        let doc = |cols| SurfaceDoc {
            cols,
            ..SurfaceDoc::default()
        };
        assert_eq!(doc(None).grid_cols(), grid::DEFAULT_COLS);
        assert_eq!(grid::DEFAULT_COLS, 4);
        assert_eq!(doc(Some(16)).grid_cols(), 16);
        assert_eq!(doc(Some(0)).grid_cols(), 1);
    }

    #[test]
    fn parses_a_midi_control() {
        let doc = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"x","controls":[
                {"bind":"cutoff","midi":{"kind":"cc","channel":1,"cc":74},"min":200,"max":8000}]}"#,
        )
        .expect("parses");
        assert_eq!(
            doc.controls[0].midi,
            Some(MidiSource {
                kind: MidiKind::Cc,
                channel: NumberPattern::Number(1),
                cc: Some(NumberPattern::Number(74)),
            })
        );
        assert_eq!(doc.controls[0].min, Some(200.0));
    }

    #[test]
    fn a_midi_address_string_is_refused_naming_the_object_it_became() {
        let error = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"x","controls":[
                {"bind":"cutoff","midi":"/midi/1/cc/74"}]}"#,
        )
        .expect_err("a string `midi`");
        assert!(matches!(error, SurfaceError::Parse(_)), "{error}");
        assert!(error.to_string().contains(MIDI_IS_AN_OBJECT), "{error}");
        assert!(error.to_string().contains("line 2 column"), "{error}");
        assert_eq!(
            MIDI_IS_AN_OBJECT,
            "`midi` is now an object: `{kind, channel, cc}`"
        );
        // Inside the object, serde's own message is kept.
        let error = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"x","controls":[
                {"bind":"cutoff","midi":{"kind":"cc"}}]}"#,
        )
        .expect_err("no channel");
        assert!(error.to_string().contains("`channel`"), "{error}");
        assert!(error.to_string().contains("line 2 column"), "{error}");
    }

    #[test]
    fn another_version_is_refused_by_number() {
        for (text, found) in [
            (
                r#"{"surface_version":2,"instrument":"t","controls":[]}"#,
                "2",
            ),
            (r#"{"instrument":"t","controls":[]}"#, "null"),
        ] {
            let error = SurfaceDoc::parse(text).expect_err("refused");
            assert!(matches!(error, SurfaceError::Version(_)), "{error}");
            assert!(
                error.to_string().contains(&format!("version {found}")),
                "{error}"
            );
        }
    }

    #[test]
    fn malformed_docs_are_parse_errors() {
        for text in [
            "{",
            r#"{"surface_version":1,"controls":[]}"#,
            r#"{"surface_version":1,"instrument":"t","controls":[{"label":"no bind"}]}"#,
            r#"{"surface_version":1,"instrument":"t","controls":[{"bind":"x","min":"low"}]}"#,
        ] {
            let error = SurfaceDoc::parse(text).expect_err("refused");
            assert!(matches!(error, SurfaceError::Parse(_)), "{text}: {error}");
        }
    }

    #[test]
    fn to_json_pretty_round_trips() {
        let doc = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"toy","cols":3,"controls":[
                {"bind":"cutoff","midi":{"kind":"cc","channel":"1-4","cc":74},"min":200,"max":8000},
                {"bind":"n","label":"C","widget":"note-toggle","note":60}]}"#,
        )
        .expect("parses");
        let text = doc.to_json_pretty();
        assert!(text.starts_with("{\n  \"surface_version\": 1"), "{text}");
        assert_eq!(SurfaceDoc::parse(&text).expect("reparses"), doc);
    }

    #[test]
    fn to_json_pretty_leaves_unset_fields_out() {
        let doc = SurfaceDoc {
            instrument: "toy".to_string(),
            cols: None,
            controls: vec![SurfaceControl {
                bind: "level".to_string(),
                ..SurfaceControl::default()
            }],
        };
        let value: serde_json::Value = serde_json::from_str(&doc.to_json_pretty()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "surface_version": 1,
                "instrument": "toy",
                "controls": [{"bind": "level"}]
            })
        );
    }

    #[test]
    fn hash_ignores_formatting() {
        let compact = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"t","controls":[{"bind":"a"}]}"#,
        )
        .unwrap();
        let spread = SurfaceDoc::parse(
            "{\n \"controls\": [ {\"bind\": \"a\"} ],\n \"instrument\": \"t\",\n \"surface_version\": 1 }",
        )
        .unwrap();
        assert_eq!(surface_hash(&compact), surface_hash(&spread));
    }

    #[test]
    fn render_surface_lists_each_control_by_index() {
        let midi = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"t","controls":[
                {"bind":"cutoff","midi":{"kind":"cc","channel":1,"cc":74},"min":200,"max":8000},
                {"bind":"level","midi":{"kind":"cc","channel":"*","cc":7}},
                {"bind":"keys","midi":{"kind":"note","channel":"1-4"}},
                {"bind":"none"}]}"#,
        )
        .unwrap();
        assert_eq!(
            render_surface(&midi, SurfaceKind::Midi),
            "0 cutoff \u{2190} cc 74 on channel 1 200..8000\n\
             1 level \u{2190} cc 7 on channel *\n\
             2 keys \u{2190} note on channel 1-4\n\
             3 none \u{2190} ?"
        );
        let screen = SurfaceDoc::parse(
            r#"{"surface_version":1,"instrument":"t","controls":[
                {"bind":"cutoff","label":"Cut","widget":"fader","min":0.2},
                {"bind":"level","at":[1,0],"span":[2,1]}]}"#,
        )
        .unwrap();
        assert_eq!(
            render_surface(&screen, SurfaceKind::Screen),
            "0 cutoff fader Cut 0.2..\n\
             1 level - Level at 1,0 span 2x1"
        );
        assert_eq!(SurfaceKind::Midi.suffix(), ".midi");
        assert_eq!(SurfaceKind::Screen.suffix(), "");
    }
}
