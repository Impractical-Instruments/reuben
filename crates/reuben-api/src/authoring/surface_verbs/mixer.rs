//! The mixer surface's read and edit. A mixer surface is presentation only, so an edit is checked
//! against nothing but its `expect` guard, and nothing the instrument plays changes.
//!
//! An edit never creates one: a mixer surface turns on the rule that every edit of its instrument
//! must keep it a mixer, which a presentation write must not do by the way.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::args::{DescribeInstrumentMixerSurface, SetInstrumentMixerSurface};
use super::super::result::{EditResult, MixerSurfaceView, Report};
use super::super::verbs::{edit_summary, expect_miss, Answer, Refusal};
use super::{diag, locate_any, not_written};
use crate::resources::{ResolveError, Resources};
use crate::surface::{mixer_surface_hash, render_mixer_surface, MixerSurface, SurfaceKind};

/// What every refusal of a mixer read or edit of an instrument with no mixer surface says.
pub const NO_MIXER_SURFACE: &str = "has no mixer surface";

/// Whether `message` refuses a mixer read or edit of an instrument with no mixer surface.
pub fn is_no_mixer_surface(message: &str) -> bool {
    message.contains(NO_MIXER_SURFACE)
}

/// What a mixer surface's source holds.
enum Stored {
    Missing,
    Unparsed { error: String },
    Parsed(MixerSurface),
}

fn read(at: &str, resources: &dyn Resources) -> Result<Stored, Refusal> {
    match resources.read_text(at) {
        Err(ResolveError::NotFound(_)) => Ok(Stored::Missing),
        Err(e) => Err(Refusal::new(format!("could not read `{at}`: {e}"))),
        Ok(text) => Ok(match MixerSurface::parse(&text) {
            Ok(doc) => Stored::Parsed(doc),
            Err(e) => Stored::Unparsed {
                error: format!("at `{at}` {e}"),
            },
        }),
    }
}

/// Read an instrument's mixer surface. A surface that does not parse is an answer with `error`
/// set, not a refusal: the caller still needs its `source` to say which file is broken.
pub fn describe_instrument_mixer_surface(
    args: &DescribeInstrumentMixerSurface,
    resources: &dyn Resources,
) -> Result<Answer<MixerSurfaceView>, Refusal> {
    let at = locate_any(&args.source, SurfaceKind::Mixer, resources)?;
    let mut view = MixerSurfaceView {
        source: at.clone(),
        exists: false,
        hash: None,
        instrument: None,
        order: Vec::new(),
        channels: Default::default(),
        advanced: false,
        error: None,
    };
    let summary = match read(&at, resources)? {
        Stored::Missing => format!("`{}` has no mixer surface", args.source),
        Stored::Unparsed { error } => {
            let summary = format!("the mixer surface {error}");
            view.exists = true;
            view.error = Some(error);
            summary
        }
        Stored::Parsed(doc) => {
            let hash = mixer_surface_hash(&doc);
            let summary = format!(
                "{} channel(s) ordered (content_hash {hash})",
                doc.order.len()
            );
            view.exists = true;
            view.hash = Some(hash);
            view.instrument = Some(doc.instrument);
            view.order = doc.order;
            view.channels = doc.channels;
            view.advanced = doc.advanced;
            summary
        }
    };
    Ok(Answer {
        output: view,
        summary,
    })
}

/// Replace each of the mixer surface's `order`, `channels` and `advanced` that `args` gives. One
/// write, so one step to undo.
pub fn set_instrument_mixer_surface(
    args: &SetInstrumentMixerSurface,
    resources: &dyn Resources,
) -> Result<Answer<EditResult>, Refusal> {
    let at = locate_any(&args.source, SurfaceKind::Mixer, resources)?;
    let mut doc = match read(&at, resources)? {
        Stored::Missing => {
            return Err(Refusal::new(format!(
                "`{}` {NO_MIXER_SURFACE} to edit",
                args.source
            )))
        }
        Stored::Unparsed { error } => {
            let message = format!("the mixer surface {error}; it is left as it is");
            return Ok(not_written(
                String::new(),
                diag(None, message),
                String::new(),
            ));
        }
        Stored::Parsed(doc) => doc,
    };
    let hash = mixer_surface_hash(&doc);
    if let Some(expected) = args.expect.as_ref().filter(|expected| **expected != hash) {
        return Ok(expect_miss(hash, expected, render_mixer_surface(&doc)));
    }
    if let Some(order) = &args.order {
        doc.order.clone_from(order);
    }
    if let Some(channels) = &args.channels {
        doc.channels.clone_from(channels);
    }
    if let Some(advanced) = args.advanced {
        doc.advanced = advanced;
    }
    resources
        .write_text(&at, &doc.to_file_text())
        .map_err(|e| Refusal::new(format!("could not write `{at}`: {e}")))?;
    let output = EditResult {
        report: Report {
            ok: true,
            errors: Vec::new(),
            warnings: Vec::new(),
        },
        pre_existing: Vec::new(),
        written: true,
        hash: mixer_surface_hash(&doc),
        notes: Vec::new(),
        zoom: render_mixer_surface(&doc),
        beside: Vec::new(),
        beside_changed: Vec::new(),
    };
    let summary = edit_summary(&output);
    Ok(Answer { output, summary })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::string::ToString;
    use alloc::vec;
    use core::cell::RefCell;

    #[derive(Default)]
    struct Store(RefCell<BTreeMap<String, String>>);

    impl Resources for Store {
        fn read_samples(
            &self,
            source: &str,
        ) -> Result<crate::resources::SampleBuffer, ResolveError> {
            Err(ResolveError::NotFound(source.to_string()))
        }
        fn read_text(&self, source: &str) -> Result<String, ResolveError> {
            (self.0.borrow().get(source).cloned())
                .ok_or_else(|| ResolveError::NotFound(source.to_string()))
        }
        fn write_text(&self, source: &str, text: &str) -> Result<(), ResolveError> {
            self.0.borrow_mut().insert(source.into(), text.into());
            Ok(())
        }
        fn surface_source(&self, instrument: &str, surface: SurfaceKind) -> Option<String> {
            Some(format!("surfaces/{instrument}{}.json", surface.suffix()))
        }
    }

    fn set(expect: Option<String>) -> SetInstrumentMixerSurface {
        SetInstrumentMixerSurface {
            source: "desk".into(),
            order: Some(vec!["/b".into(), "/a".into()]),
            channels: None,
            advanced: Some(true),
            expect,
        }
    }

    #[test]
    fn a_set_replaces_only_the_fields_it_gives() {
        let store = Store::default();
        let mut doc = MixerSurface::new("desk");
        doc.channels.insert("/a".into(), Default::default());
        store
            .write_text("surfaces/desk.mixer.json", &doc.to_file_text())
            .unwrap();
        let answer = set_instrument_mixer_surface(&set(Some(mixer_surface_hash(&doc))), &store)
            .expect("written");
        assert!(answer.output.written, "{:?}", answer.output);
        let read = describe_instrument_mixer_surface(
            &DescribeInstrumentMixerSurface {
                source: "desk".into(),
            },
            &store,
        )
        .unwrap()
        .output;
        assert_eq!(read.order, ["/b", "/a"]);
        assert!(read.advanced);
        assert!(read.channels.contains_key("/a"));
        assert_eq!(read.hash.as_deref(), Some(answer.output.hash.as_str()));
    }

    #[test]
    fn a_stale_expect_writes_nothing_and_a_missing_surface_is_never_made() {
        let store = Store::default();
        let refusal = set_instrument_mixer_surface(&set(None), &store).unwrap_err();
        assert!(is_no_mixer_surface(&refusal.message), "{refusal}");
        assert!(store.0.borrow().is_empty());

        let doc = MixerSurface::new("desk");
        store
            .write_text("surfaces/desk.mixer.json", &doc.to_file_text())
            .unwrap();
        let answer = set_instrument_mixer_surface(&set(Some("stale".into())), &store).unwrap();
        assert!(!answer.output.written);
        assert_eq!(
            store.0.borrow()["surfaces/desk.mixer.json"],
            doc.to_file_text()
        );
    }
}
