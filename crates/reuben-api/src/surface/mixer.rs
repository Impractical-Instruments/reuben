//! A mixer surface (`<stem>.mixer.json`): how the mixer view presents an instrument — channel
//! order, each channel's label and colour, whether advanced routing is shown — and, by existing at
//! all, the switch that holds every edit of the instrument to the mixer shape.
//!
//! It holds no controls and nothing that changes what plays, so it shares only its version key
//! with the other surface docs.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use reuben_document::text_hash;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{SurfaceError, SURFACE_VERSION};

/// The `template` every mixer surface carries.
pub const MIXER_TEMPLATE: &str = "mixer";

/// A parsed mixer surface. Unknown keys are refused: a rewrite would otherwise drop them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MixerSurface {
    /// Always [`MIXER_TEMPLATE`].
    pub template: String,
    pub surface_version: i64,
    /// The instrument the surface was written for.
    pub instrument: String,
    /// Channel node addresses, in the order the view shows them. A channel not named here follows
    /// the named ones, in document order.
    #[serde(default)]
    pub order: Vec<String>,
    /// How each channel, by node address, is shown.
    #[serde(default)]
    pub channels: BTreeMap<String, ChannelLook>,
    /// Whether the view shows advanced routing.
    #[serde(default)]
    pub advanced: bool,
}

/// How the mixer view shows one channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelLook {
    /// The name shown; the channel's address when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// A CSS colour, such as `#ff8800`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<String>,
}

impl MixerSurface {
    /// An empty surface for `instrument`.
    pub fn new(instrument: &str) -> Self {
        MixerSurface {
            template: MIXER_TEMPLATE.into(),
            surface_version: SURFACE_VERSION,
            instrument: instrument.into(),
            order: Vec::new(),
            channels: BTreeMap::new(),
            advanced: false,
        }
    }

    pub fn parse(text: &str) -> Result<Self, SurfaceError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(SurfaceError::Parse)?;
        let version = value.get("surface_version").cloned().unwrap_or_default();
        if version.as_i64() != Some(SURFACE_VERSION) {
            return Err(SurfaceError::Version(version));
        }
        let template = value.get("template").cloned().unwrap_or_default();
        if template.as_str() != Some(MIXER_TEMPLATE) {
            return Err(SurfaceError::Template(template));
        }
        // Read again from the text, not from `value`, so a shape error carries its line and
        // column.
        serde_json::from_str(text).map_err(SurfaceError::Parse)
    }

    /// The canonical bytes a write puts on disk, less the trailing newline.
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).expect("a mixer surface is plain data")
    }

    /// The whole text a write puts on disk: [`to_json_pretty`](Self::to_json_pretty) and its
    /// trailing newline.
    pub fn to_file_text(&self) -> String {
        let mut text = self.to_json_pretty();
        text.push('\n');
        text
    }
}

/// The identity of a mixer surface: a hash over its [`MixerSurface::to_json_pretty`] bytes.
pub fn mixer_surface_hash(doc: &MixerSurface) -> String {
    text_hash(doc.to_json_pretty().as_bytes())
}

/// `doc` one line per channel it names, in its order and then the rest it styles, with the
/// advanced flag last: what every mixer surface edit and restore answers with.
pub fn render_mixer_surface(doc: &MixerSurface) -> String {
    let unordered = (doc.channels.keys()).filter(|address| !doc.order.contains(address));
    let mut lines: Vec<String> = (doc.order.iter().chain(unordered))
        .map(|address| {
            let look = doc.channels.get(address).cloned().unwrap_or_default();
            let mut line = address.clone();
            if let Some(label) = look.label {
                line.push_str(&format!(" \"{label}\""));
            }
            if let Some(colour) = look.colour {
                line.push_str(&format!(" {colour}"));
            }
            line
        })
        .collect();
    lines.push(format!("advanced {}", doc.advanced));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::SurfaceDoc;
    use alloc::string::ToString;

    const DESK: &str = r##"{"template":"mixer","surface_version":1,"instrument":"desk",
        "order":["/vox","/gtr"],
        "channels":{"/vox":{"label":"Vox","colour":"#ff8800"},"/gtr":{}},
        "advanced":true}"##;

    #[test]
    fn mixer_surface_round_trips() {
        let doc = MixerSurface::parse(DESK).expect("parses");
        assert_eq!(doc.instrument, "desk");
        assert_eq!(doc.order, ["/vox", "/gtr"]);
        assert_eq!(doc.channels["/vox"].label.as_deref(), Some("Vox"));
        assert_eq!(doc.channels["/vox"].colour.as_deref(), Some("#ff8800"));
        assert_eq!(doc.channels["/gtr"], ChannelLook::default());
        assert!(doc.advanced);
        let text = doc.to_json_pretty();
        assert!(text.starts_with("{\n  \"template\": \"mixer\""), "{text}");
        assert_eq!(MixerSurface::parse(&text).expect("reparses"), doc);
        assert_eq!(
            mixer_surface_hash(&doc),
            mixer_surface_hash(&MixerSurface::parse(&text).unwrap())
        );
    }

    #[test]
    fn a_doc_of_another_template_or_version_is_refused() {
        let other = DESK.replace("\"mixer\"", "\"launcher\"");
        let error = MixerSurface::parse(&other).expect_err("another template");
        assert!(error.to_string().contains("launcher"), "{error}");
        let newer = DESK.replace("\"surface_version\":1", "\"surface_version\":2");
        let error = MixerSurface::parse(&newer).expect_err("another version");
        assert!(matches!(error, SurfaceError::Version(_)), "{error}");
    }

    #[test]
    fn an_unknown_key_is_refused_rather_than_dropped() {
        let text = DESK.replace("\"advanced\":true", "\"advanced\":true,\"mute\":[]");
        let error = MixerSurface::parse(&text).expect_err("an unknown key");
        assert!(error.to_string().contains("mute"), "{error}");
    }

    #[test]
    fn a_control_surface_reader_refuses_a_mixer_surface() {
        let error = SurfaceDoc::parse(DESK).expect_err("a mixer surface holds no controls");
        assert!(error.to_string().contains("mixer"), "{error}");
    }
}
