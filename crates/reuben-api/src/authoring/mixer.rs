//! An instrument read as a mixer, with its mixer surface's presentation laid over the reader's
//! model.

use alloc::format;
use alloc::vec::Vec;

mod plan;

use reuben_core::Registry;
use reuben_document::mixer::{read_mixer, RouteTarget};
use reuben_document::{content_hash, NormalizedDoc};

use super::args::DescribeMixer;
use super::result::{
    MixerChannel, MixerNonconformance, MixerRoute, MixerRouteTarget, MixerSource, MixerView,
};
use super::surface_verbs::NO_MIXER_SURFACE;
use super::verbs::{Answer, Refusal};
use crate::resources::{Adapter, Resources};
use crate::surface::{mixer_surface_hash, MixerSurface, SurfaceKind};

/// What the refusal of an edit that would leave a mixer unreadable as one says, before its
/// reasons, each `<at>: <why>`.
pub use reuben_document::mixer::BREAKS_THE_MIXER;

/// Whether `message` refuses an edit that would leave a mixer unreadable as one.
pub fn is_breaks_the_mixer(message: &str) -> bool {
    message.contains(BREAKS_THE_MIXER)
}

/// Read `source` as a mixer, its channels in its mixer surface's order and shown by its labels and
/// colours. One that does not read as a mixer is an answer listing every reason, not a refusal;
/// one with no mixer surface is a refusal, since nothing holds it to the shape.
pub fn describe_mixer(
    args: &DescribeMixer,
    resources: &dyn Resources,
) -> Result<Answer<MixerView>, Refusal> {
    let surface_at = resources
        .surface_source(&resources.canonical(&args.source, None), SurfaceKind::Mixer)
        .ok_or_else(|| Refusal::new("this store keeps no surface docs"))?;
    let surface = match resources.read_text(&surface_at) {
        Ok(text) => MixerSurface::parse(&text)
            .map_err(|e| Refusal::new(format!("the mixer surface at `{surface_at}` {e}")))?,
        Err(_) => {
            return Err(Refusal::new(format!(
                "`{}` {NO_MIXER_SURFACE}, so it is not read as a mixer",
                args.source
            )))
        }
    };
    let json = resources.read_text(&args.source).map_err(|e| {
        Refusal::new(format!(
            "could not read instrument source `{}`: {e}",
            args.source
        ))
    })?;
    let registry = Registry::builtin();
    let resolver = Adapter(resources);
    let doc = NormalizedDoc::from_json(&json, &registry, Some(&resolver))
        .map_err(|e| Refusal::new(format!("`{}` is not a document: {e}", args.source)))?;
    let mut view = MixerView {
        hash: content_hash(&doc),
        surface_hash: mixer_surface_hash(&surface),
        width: 0,
        advanced: surface.advanced,
        channels: Vec::new(),
        sources: Vec::new(),
        nonconformance: Vec::new(),
        warnings: Vec::new(),
    };
    let summary = match read_mixer(&doc, &registry, &resolver) {
        Err(reasons) => {
            view.nonconformance = (reasons.into_iter())
                .map(|r| MixerNonconformance {
                    at: r.at,
                    why: r.why,
                })
                .collect();
            format!(
                "not a mixer: {} reason(s) it does not read as one",
                view.nonconformance.len()
            )
        }
        Ok(model) => {
            let mut channels = model.channels;
            let no_channel =
                |address: &&alloc::string::String| !channels.iter().any(|c| c.address == **address);
            view.warnings = (surface.order.iter().filter(|a| no_channel(a)))
                .map(|a| format!("the mixer surface orders `{a}`, which is no channel"))
                .chain(
                    (surface.channels.keys().filter(|a| no_channel(a)))
                        .map(|a| format!("the mixer surface styles `{a}`, which is no channel")),
                )
                .collect();
            // Stable, so the channels the surface does not order keep their document order.
            channels.sort_by_key(|c| {
                (surface.order.iter().position(|a| *a == c.address)).unwrap_or(usize::MAX)
            });
            view.width = model.width;
            view.channels = (channels.into_iter())
                .map(|c| {
                    let look = surface
                        .channels
                        .get(&c.address)
                        .cloned()
                        .unwrap_or_default();
                    MixerChannel {
                        label: look.label,
                        colour: look.colour,
                        slots: c.slots,
                        routes: (c.routes.into_iter())
                            .map(|r| MixerRoute {
                                output: r.output,
                                to: target(r.to),
                            })
                            .collect(),
                        custom: c.custom,
                        address: c.address,
                    }
                })
                .collect();
            view.sources = (model.sources.into_iter())
                .map(|s| MixerSource {
                    pipe: s.pipe,
                    to: s.to,
                })
                .collect();
            format!(
                "{} channel(s), {} main channel(s) (content_hash {})",
                view.channels.len(),
                view.width,
                view.hash
            )
        }
    };
    Ok(Answer {
        output: view,
        summary,
    })
}

fn target(to: RouteTarget) -> MixerRouteTarget {
    match to {
        RouteTarget::Main => MixerRouteTarget::Main,
        RouteTarget::Channel(address) => MixerRouteTarget::Channel { address },
        RouteTarget::Nowhere => MixerRouteTarget::Nowhere,
        RouteTarget::Custom(to) => MixerRouteTarget::Custom { to },
    }
}
