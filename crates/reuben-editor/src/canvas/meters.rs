//! The level meter on a node's box: which engine node and port each bar reads, and painting the
//! bars. The levels themselves come from the meter strip's poll.

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, accesskit, Painter, Rect, Stroke, StrokeKind, Visuals};
use reuben_api::authoring::WireSource;
use reuben_api::engine::{PortLevel, ProbeLevels, MAX_PROBES};

use super::graph::{Graph, Item, Port, PortKind};
use crate::meter_strip::{self, SCALE_FLOOR_DBFS};
use crate::session::{Session, Tree, CHANNEL};
use crate::theme;

const BAR_WIDTH: f32 = 4.0;
const BAR_GAP: f32 = 2.0;

/// How many patches deep a subpatch's output is followed to the node feeding it: an arbitrary bound
/// against a pathological tree, past which the output gets no bar.
const DEEPEST: usize = 16;

/// What one bar of a box reads: the engine node at `path`, its output `port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tap {
    pub path: Vec<String>,
    pub port: String,
    /// The box's own output the bar stands for.
    pub output: String,
}

/// The width the bars of `bars` outputs take, in canvas units.
pub fn width(bars: usize) -> f32 {
    match bars {
        0 => 0.0,
        n => n as f32 * BAR_WIDTH + (n - 1) as f32 * BAR_GAP,
    }
}

/// What each of `graph`'s boxes meters, indexed as its boxes: a [`Tap`] per Signal output of a
/// node. A `subpatch` node is spliced away in the Plan, so its box reads the inner node feeding
/// each of its outputs instead, followed down through nested patches; an output fed straight from
/// one of the patch's own inputs has no node to read and no bar. A `channel` node is spliced away
/// too: its strip's outputs read the strip at `<node>/strip`, and the rest are its last slot's.
pub fn taps(graph: &Graph, session: &Session) -> Vec<Vec<Tap>> {
    let viewed = session.viewed();
    let slots = |address: &str| {
        let structure = viewed.read.as_ref().ok()?;
        let node = structure.nodes.iter().find(|n| n.address == address)?;
        (node.type_name == CHANNEL).then_some(node.slots.len())
    };
    (graph.boxes.iter())
        .map(|b| {
            let Item::Node(address) = &b.item else {
                return Vec::new();
            };
            let mut at = session.probe_path(address);
            let mut patch = viewed.nested(address).filter(|_| !viewed.hosts(address));
            let channel = slots(address);
            if let Some(last) = channel.and_then(|n| n.checked_sub(1)) {
                let slot = format!("{address}/s{last}");
                patch = viewed.nested(&slot);
                at = session.probe_path(&slot);
            }
            (b.outputs.iter())
                .filter(|output| output.kind == PortKind::Signal)
                .filter_map(|output| {
                    let strip = channel.is_some() && strip_output(&output.name);
                    let (path, port) = match patch {
                        _ if strip => {
                            let mut path = session.probe_path(address);
                            path.last_mut()?.push_str("/strip");
                            (path, output.name.clone())
                        }
                        Some(source) => {
                            through(session.tree(), source, at.clone(), &output.name, DEEPEST)?
                        }
                        None => (at.clone(), output.name.clone()),
                    };
                    Some(Tap {
                        path,
                        port,
                        output: output.name.clone(),
                    })
                })
                .collect()
        })
        .collect()
}

/// Whether a `channel` node's face output `name` is its strip's: `post_*` and `main*`.
fn strip_output(name: &str) -> bool {
    name.starts_with("post_") || name.starts_with("main")
}

/// The node and port feeding output `output` of the patch at `source`, spliced in at `at`.
fn through(
    tree: &Tree,
    source: &str,
    mut at: Vec<String>,
    output: &str,
    depth: usize,
) -> Option<(Vec<String>, String)> {
    let document = tree.document(source)?;
    let structure = document.read.as_ref().ok()?;
    let pipe = structure.outputs.iter().find(|pipe| pipe.name == output)?;
    let WireSource::NodeOutput { node, port } = &pipe.from else {
        return None;
    };
    at.last_mut()?.push_str(node);
    match document.nested(node) {
        Some(inner) if !document.hosts(node) => {
            through(tree, inner, at, port, depth.checked_sub(1)?)
        }
        _ => Some((at, port.clone())),
    }
}

/// The paths `taps` read, each once, in box order. Cut at [`MAX_PROBES`], since the engine refuses
/// a larger set whole: the boxes past the cut show no meter rather than every box showing none.
pub fn probe_set(taps: &[Vec<Tap>]) -> Vec<Vec<String>> {
    let mut seen = HashSet::new();
    (taps.iter().flatten())
        .filter(|tap| seen.insert(&tap.path))
        .map(|tap| tap.path.clone())
        .take(MAX_PROBES)
        .collect()
}

/// A probe reply indexed by node path, so each lookup is one hash rather than a scan of the reply.
pub struct Reported<'a>(HashMap<&'a [String], &'a ProbeLevels>);

impl<'a> Reported<'a> {
    pub fn new(probes: &'a [ProbeLevels]) -> Self {
        Self(probes.iter().map(|p| (p.path.as_slice(), p)).collect())
    }
}

/// The level of each of `taps` that `reported` has, named by the box's output it stands for.
pub fn read(taps: &[Tap], reported: &Reported) -> Vec<PortLevel> {
    (taps.iter())
        .filter_map(|tap| {
            let node = reported.0.get(tap.path.as_slice())?;
            let port = node.ports.iter().find(|p| p.port == tap.port)?;
            Some(PortLevel {
                port: tap.output.clone(),
                level: port.level,
            })
        })
        .collect()
}

/// One column of a box's meter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot<'a> {
    /// The box's Signal output the column stands for.
    pub output: &'a str,
    /// The level read for it; `None` while none is, and the column shows an empty track.
    pub level: Option<&'a PortLevel>,
}

/// One slot per Signal output of a box, in output order, so a bar stays in its own output's
/// column whether or not the others are read.
pub fn slots<'a>(outputs: &'a [Port], levels: &'a [PortLevel]) -> Vec<Slot<'a>> {
    (outputs.iter())
        .filter(|output| output.kind == PortKind::Signal)
        .map(|output| Slot {
            output: &output.name,
            level: levels.iter().find(|level| level.port == output.name),
        })
        .collect()
}

/// The level at the top of a box bar's scale. Above full scale, since a signal inside the graph is
/// f32 and carries on past it; the room shows how far over a hot signal runs.
pub const BOX_TOP_DBFS: f32 = 12.0;

/// Full scale, the line between a box bar's cool fill and its hot fill, and the top of the RMS
/// range the bolts follow.
const FULL_SCALE_DBFS: f32 = 0.0;

/// How far up a box bar `dbfs` reaches, `0.0` at [`SCALE_FLOOR_DBFS`] to `1.0` at [`BOX_TOP_DBFS`].
pub fn box_fraction(dbfs: f32) -> f32 {
    ((dbfs - SCALE_FLOOR_DBFS) / (BOX_TOP_DBFS - SCALE_FLOOR_DBFS)).clamp(0.0, 1.0)
}

/// A level's fill on a box bar, as the fractions of the bar it reaches: the cool fill up to full
/// scale, and the hot fill from there to the level. The hot span is empty at or under full scale.
pub fn fill_split(dbfs: f32) -> (f32, f32) {
    let cool = box_fraction(dbfs.min(FULL_SCALE_DBFS));
    (cool, box_fraction(dbfs).max(cool))
}

/// The RMS level a box's bolts start above: under it the box reads as silent.
pub const SOUNDING_DBFS: f32 = -48.0;

/// The most bolts a box throws off.
pub const MAX_BOLTS: usize = 3;

/// The size of the quietest bolt, as a share of the largest: small enough to read as quieter than
/// a full fan, large enough to still read as a bolt.
pub const LEAST_BOLT: f32 = 0.6;

/// How fast a box's drive falls back once its level drops, in drive per second: a full fan dies
/// away in a second, and a short loud hit's three largest bolts hold for a third of one, about the
/// meter strip's own peak hold, so it neither flickers nor vanishes before it is seen.
pub const RELEASE_PER_SEC: f32 = 1.0;

/// How loud a box reads to its bolts: `0.0` silent, up to `1.0` at full-scale RMS.
#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd)]
pub struct Drive(pub f32);

/// How loud the loudest of `slots` is, from `0.0` at or under [`SOUNDING_DBFS`] RMS to `1.0` at
/// full-scale RMS: its RMS on a straight line in dB between the two. The peak does not count, so a
/// full-scale oscillator, which peaks at exactly full scale, is not a full fan. A box with no
/// Signal output, or none read yet, is at `0.0`.
pub fn drive(slots: &[Slot]) -> Drive {
    let loudest = (slots.iter())
        .filter_map(|slot| slot.level)
        .map(|port| {
            ((port.level.rms_dbfs - SOUNDING_DBFS) / (FULL_SCALE_DBFS - SOUNDING_DBFS))
                .clamp(0.0, 1.0)
        })
        .fold(0.0, f32::max);
    Drive(loudest)
}

/// The bolts a box throws off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bolts {
    /// How many, up to [`MAX_BOLTS`].
    pub count: usize,
    /// Each one's size, as a share of the largest.
    pub scale: f32,
}

/// The bolts of a box at `drive`: none at `0.0`, then one, two and three over equal steps of it,
/// each growing with it from [`LEAST_BOLT`] of the largest size to all of it at `1.0`.
pub fn bolts(Drive(drive): Drive) -> Bolts {
    let drive = drive.clamp(0.0, 1.0);
    Bolts {
        count: ((drive * MAX_BOLTS as f32).ceil() as usize).min(MAX_BOLTS),
        scale: LEAST_BOLT + (1.0 - LEAST_BOLT) * drive,
    }
}

/// A box's drive as its bolts show it: up at once with the level, and back down no faster than
/// [`RELEASE_PER_SEC`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Release {
    drive: Drive,
    /// When `drive` was last taken, in seconds on the caller's clock.
    at: f64,
}

impl Release {
    /// Take `target`, the drive read at `now`, and return the drive to show.
    pub fn follow(&mut self, Drive(target): Drive, now: f64) -> Drive {
        let since = (now - self.at).max(0.0) as f32;
        let fallen = self.drive.0 - RELEASE_PER_SEC * since;
        self.drive = Drive(target.max(fallen).max(0.0));
        self.at = now;
        self.drive
    }
}

/// Where the bars of `ports` sit within a node box at `rect`, in its own units: in the header's
/// right-hand corner, `pad` in from the edge, `height` tall.
pub fn place(rect: Rect, ports: usize, pad: f32, height: f32) -> Rect {
    let right = rect.right() - pad;
    let top = rect.top() + pad / 2.0;
    Rect::from_min_max(
        egui::pos2(right - width(ports), top),
        egui::pos2(right, top + height),
    )
}

/// Paint one upright bar per slot across `rect`, on screen: the track outlined in ink, and over it
/// the RMS level filled over the peak level faded, on the box scale. The part of a fill above full
/// scale is the theme's hot colour, with a tick across the bar at full scale.
pub fn paint(painter: &Painter, rect: Rect, slots: &[Slot], visuals: &Visuals) {
    let tick = Stroke::new(1.0, visuals.strong_text_color());
    let scheme = theme::scheme(visuals);
    let (meter, hot, ink) = (scheme.meter, scheme.warn, Stroke::new(1.0, scheme.strong));
    let full_scale = Stroke::new(1.0, scheme.strong.gamma_multiply(0.5));
    let at = |column: Rect, fraction: f32| column.bottom() - column.height() * fraction;
    for (column, slot) in columns(rect, slots.len()).zip(slots) {
        painter.rect_filled(column, 0.0, visuals.extreme_bg_color);
        painter.rect_stroke(column, 0.0, ink, StrokeKind::Outside);
        let Some(port) = slot.level else {
            continue;
        };
        let fill = |dbfs: f32, fade: f32| {
            let (cool, over) = fill_split(dbfs);
            let mut cooled = column;
            cooled.set_top(at(column, cool));
            painter.rect_filled(cooled, 0.0, meter.gamma_multiply(fade));
            let mut heated = column;
            heated.set_top(at(column, over));
            heated.set_bottom(at(column, cool));
            painter.rect_filled(heated, 0.0, hot.gamma_multiply(fade));
        };
        fill(port.level.peak_dbfs, 0.4);
        fill(port.level.rms_dbfs, 1.0);
        painter.hline(
            column.x_range(),
            at(column, box_fraction(FULL_SCALE_DBFS)),
            full_scale,
        );
        if port.level.peak_dbfs > SCALE_FLOOR_DBFS {
            painter.hline(
                column.x_range(),
                at(column, box_fraction(port.level.peak_dbfs)),
                tick,
            );
        }
    }
}

/// Tell AccessKit about each bar of the box of the node at `address`, painted across `rect`: a
/// progress indicator labelled `"<address> level"`, or `"<address>.<output> level"` when `named`
/// (the box has more than one Signal output), whose value is its RMS level in dBFS. A column with
/// no level read says so, and has no numeric value.
pub fn describe(ctx: &egui::Context, rect: Rect, address: &str, slots: &[Slot], named: bool) {
    for (column, slot) in columns(rect, slots.len()).zip(slots) {
        let label = match named {
            false => format!("{address} level"),
            true => format!("{address}.{} level", slot.output),
        };
        let id = egui::Id::new(("node meter", address, slot.output));
        ctx.accesskit_node_builder(id, |node| {
            node.set_role(accesskit::Role::ProgressIndicator);
            node.set_label(label);
            match slot.level {
                Some(port) => {
                    node.set_value(format!(
                        "peak {}, RMS {}",
                        meter_strip::db(port.level.peak_dbfs),
                        meter_strip::db(port.level.rms_dbfs)
                    ));
                    node.set_numeric_value(f64::from(port.level.rms_dbfs));
                }
                None => node.set_value("no level"),
            }
            node.set_min_numeric_value(f64::from(SCALE_FLOOR_DBFS));
            node.set_max_numeric_value(f64::from(BOX_TOP_DBFS));
            node.set_bounds(accesskit::Rect {
                x0: column.left().into(),
                y0: column.top().into(),
                x1: column.right().into(),
                y1: column.bottom().into(),
            });
        });
    }
}

/// The on-screen column of each of `bars` bars across `rect`, left to right, keeping the canvas's
/// proportion of bar to gap.
fn columns(rect: Rect, bars: usize) -> impl Iterator<Item = Rect> {
    let scale = rect.width() / width(bars).max(f32::EPSILON);
    (0..bars).map(move |i| {
        let left = rect.left() + i as f32 * (BAR_WIDTH + BAR_GAP) * scale;
        Rect::from_x_y_ranges(left..=left + BAR_WIDTH * scale, rect.y_range())
    })
}

#[cfg(test)]
mod tests {
    use reuben_api::engine::ChannelLevel;
    use reuben_native::test_support::{start_headless, within};

    use super::*;
    use crate::session::test_support::{probed, Rig, Scratch};

    fn level(rms_dbfs: f32) -> PortLevel {
        PortLevel {
            port: "out".into(),
            level: ChannelLevel {
                rms_dbfs,
                peak_dbfs: rms_dbfs,
            },
        }
    }

    fn slot(level: &PortLevel) -> Slot<'_> {
        Slot {
            output: "out",
            level: Some(level),
        }
    }

    fn at(rms_dbfs: f32, peak_dbfs: f32) -> PortLevel {
        PortLevel {
            port: "out".into(),
            level: ChannelLevel {
                rms_dbfs,
                peak_dbfs,
            },
        }
    }

    #[test]
    fn a_box_is_driven_by_its_loudest_bar() {
        let (quiet, loud) = (level(-80.0), level(-24.0));
        let slots = [slot(&quiet), slot(&loud)];
        assert_eq!(drive(&slots), drive(&[slot(&loud)]));
        assert!(drive(&slots) > Drive(0.0));
    }

    #[test]
    fn a_box_with_no_reading_or_at_the_floor_is_silent() {
        let unread = Slot {
            output: "a",
            level: None,
        };
        assert_eq!(drive(&[unread, unread]), Drive(0.0));
        assert_eq!(drive(&[]), Drive(0.0));
        let floor = level(SOUNDING_DBFS);
        assert_eq!(drive(&[slot(&floor)]), Drive(0.0));
        assert_eq!(bolts(Drive(0.0)).count, 0);
    }

    #[test]
    fn the_peak_does_not_drive_the_bolts() {
        let oscillator = at(-3.0, 0.0);
        let quiet_peak = at(-3.0, -40.0);
        assert_eq!(drive(&[slot(&oscillator)]), drive(&[slot(&quiet_peak)]));
        let over = at(-40.0, 6.0);
        assert_eq!(drive(&[slot(&over)]), drive(&[slot(&at(-40.0, -40.0))]));
        assert!(drive(&[slot(&oscillator)]) < Drive(1.0));
        let full = at(0.0, 0.0);
        assert_eq!(drive(&[slot(&full)]), Drive(1.0));
    }

    #[test]
    fn the_box_scale_has_headroom_above_full_scale() {
        assert_eq!(box_fraction(SCALE_FLOOR_DBFS), 0.0);
        assert_eq!(box_fraction(BOX_TOP_DBFS), 1.0);
        assert_eq!(box_fraction(BOX_TOP_DBFS + 20.0), 1.0, "clamped at the top");
        let (zero, six, one) = (box_fraction(0.0), box_fraction(6.0), box_fraction(1.0));
        assert!(zero > 0.0 && zero < one && one < six && six < 1.0);
    }

    #[test]
    fn the_hot_fill_starts_at_full_scale() {
        let (cool, over) = fill_split(-20.0);
        assert_eq!(cool, over, "no hot fill under full scale");
        let (cool, over) = fill_split(0.0);
        assert_eq!((cool, over), (box_fraction(0.0), box_fraction(0.0)));
        let (cool6, over6) = fill_split(6.0);
        let (cool1, over1) = fill_split(1.0);
        assert_eq!(cool6, box_fraction(0.0));
        assert_eq!(cool1, cool6, "the split point does not move");
        assert_eq!(over6, box_fraction(6.0));
        assert!(over6 - cool6 > over1 - cool1 && over1 > cool1);
    }

    #[test]
    fn quieter_is_fewer_and_smaller_bolts_up_to_three_at_the_largest_at_full_scale_rms() {
        let just_sounding = level(SOUNDING_DBFS + 1.0);
        assert_eq!(bolts(drive(&[slot(&just_sounding)])).count, 1);
        let shown: Vec<Bolts> = [-40.0, -30.0, -20.0, -10.0, -1.0]
            .map(|dbfs| bolts(drive(&[slot(&level(dbfs))])))
            .to_vec();
        for pair in shown.windows(2) {
            assert!(pair[0].count <= pair[1].count, "{shown:?}");
            assert!(pair[0].scale < pair[1].scale, "{shown:?}");
        }
        assert_eq!(
            shown.iter().map(|b| b.count).collect::<Vec<_>>(),
            [1, 2, 2, 3, 3]
        );
        let full = at(0.0, 0.0);
        assert_eq!(
            bolts(drive(&[slot(&full)])),
            Bolts {
                count: MAX_BOLTS,
                scale: 1.0
            }
        );
        assert!(
            shown[4].scale < 1.0,
            "the largest bolts are full-scale RMS's"
        );
    }

    #[test]
    fn a_drive_rises_at_once_and_falls_back_at_the_release_rate() {
        let mut release = Release::default();
        assert_eq!(release.follow(Drive(1.0), 10.0), Drive(1.0), "up at once");
        let held = release.follow(Drive(0.0), 10.25);
        assert!((held.0 - 0.75).abs() < 1e-6, "{held:?}");
        assert_eq!(bolts(held).count, MAX_BOLTS, "a loud hit holds a moment");
        let follow = |release: &mut Release, target, now| release.follow(Drive(target), now).0;
        assert_eq!(
            follow(&mut release, 0.5, 10.25),
            0.75,
            "a lower level waits"
        );
        assert_eq!(
            follow(&mut release, 0.9, 10.25),
            0.9,
            "a higher one does not"
        );
        assert_eq!(follow(&mut release, 0.0, 12.0), 0.0, "and dies away");
        assert_eq!(
            follow(&mut release, 0.0, 11.0),
            0.0,
            "a clock that went back"
        );
    }

    fn path(segments: &[&str]) -> Vec<String> {
        segments.iter().map(|s| s.to_string()).collect()
    }

    /// Every box of the viewed document's meter taps, by the box's title.
    fn tapped(session: &Session) -> Vec<(String, Vec<Tap>)> {
        let viewed = session.viewed().read.as_ref().expect("the document reads");
        let graph = Graph::from_structure(viewed);
        (graph.boxes.iter().map(|b| b.title.clone()))
            .zip(taps(&graph, session))
            .filter(|(_, taps)| !taps.is_empty())
            .collect()
    }

    #[test]
    fn a_subpatch_box_meters_the_inner_node_feeding_each_signal_output() {
        let scratch = Scratch::new("node_taps");
        let top = probed(&scratch);
        let mut rig = Rig::on(scratch, top.clone());
        let session = &mut rig.session;
        let tap = |p: &[&str], port: &str, output: &str| Tap {
            path: path(p),
            port: port.to_string(),
            output: output.to_string(),
        };
        let top_level = tapped(session);
        assert_eq!(
            top_level,
            [
                ("/osc".to_string(), vec![tap(&["/osc"], "audio", "audio")]),
                (
                    "/bass".to_string(),
                    vec![tap(&["/bass/filter"], "audio", "audio")]
                ),
                (
                    "/kick_v".to_string(),
                    vec![tap(&["/kick_v"], "audio", "audio")]
                ),
                ("/mix".to_string(), vec![tap(&["/mix"], "out", "out")]),
                (
                    "/wrap".to_string(),
                    vec![tap(&["/wrap/inner/filter"], "audio", "audio")]
                ),
                ("/mix2".to_string(), vec![tap(&["/mix2"], "out", "out")]),
            ]
        );
        session.enter("/kick_v").expect("a voicer");
        assert_eq!(
            tapped(session),
            [(
                "/osc".to_string(),
                vec![tap(&["/kick_v", "/osc"], "audio", "audio")]
            )]
        );

        // Each names a node of the Plan the engine built from these files.
        let paths: Vec<Vec<String>> = (top_level.into_iter())
            .flat_map(|(_, taps)| taps)
            .map(|tap| tap.path)
            .collect();
        within(crate::engine::test_support::HANG_SECS, move || {
            let played = start_headless(crate::engine::test_support::config(top))
                .expect("the engine starts");
            let resolved = played.channel().set_probes(paths.clone());
            reuben_native::diagnostics::log_snapshot(&played.shutdown());
            assert_eq!(resolved.expect("set_probes"), paths);
        });
    }

    /// A `channel` node `/ch` with one slot.
    fn channelled(scratch: &Scratch) -> std::path::PathBuf {
        let lib = scratch.path("lib");
        std::fs::create_dir_all(&lib).expect("create the library directory");
        let patch = serde_json::json!({
            "format_version": 4, "instrument": "fx",
            "interface": {
                "inputs": {"in": {"type": "f32_buffer"}},
                "outputs": {"out": {"from": "/sat.audio"}}
            },
            "nodes": [
                {"type": "saturator", "address": "/sat", "inputs": {"audio": {"from": "/in"}}}
            ]
        });
        std::fs::write(lib.join("fx.json"), patch.to_string()).expect("write the patch");
        let top = lib.join("strip.json");
        let doc = serde_json::json!({
            "format_version": 4, "instrument": "strip",
            "resources": {"fx": "fx.json"},
            "interface": {"outputs": {"main": {"from": "/ch.post_l"}}},
            "nodes": [{"type": "channel", "address": "/ch", "slots": [{"patch": "fx"}]}]
        });
        std::fs::write(&top, doc.to_string()).expect("write the instrument");
        top
    }

    #[test]
    fn a_channel_box_meters_its_strip() {
        let scratch = Scratch::new("node_taps_channel");
        let top = channelled(&scratch);
        let rig = Rig::on(scratch, top.clone());
        let tap = |p: &str, port: &str| Tap {
            path: path(&[p]),
            port: port.to_string(),
            output: port.to_string(),
        };
        let strip = |port| tap("/ch/strip", port);
        let tapped = tapped(&rig.session);
        assert_eq!(
            tapped,
            [(
                "/ch".to_string(),
                vec![
                    strip("post_l"),
                    strip("post_r"),
                    strip("main1"),
                    strip("main2"),
                ]
            )]
        );
        let paths = probe_set(&[tapped[0].1.clone()]);
        within(crate::engine::test_support::HANG_SECS, move || {
            let played = start_headless(crate::engine::test_support::config(top))
                .expect("the engine starts");
            let resolved = played.channel().set_probes(paths.clone());
            reuben_native::diagnostics::log_snapshot(&played.shutdown());
            assert_eq!(resolved.expect("set_probes"), paths);
        });
    }

    #[test]
    fn a_level_with_more_nodes_than_the_engine_takes_still_sends_a_set_it_takes() {
        let tap = |n: usize| Tap {
            path: path(&[&format!("/n{n}")]),
            port: "audio".to_string(),
            output: "audio".to_string(),
        };
        // Two outputs of one node read one path, which is sent once.
        let taps: Vec<Vec<Tap>> = (0..MAX_PROBES + 10).map(|n| vec![tap(n), tap(n)]).collect();
        let set = probe_set(&taps);
        assert_eq!(set.len(), MAX_PROBES);
        assert_eq!(set[0], path(&["/n0"]), "the first boxes keep theirs");
        assert_eq!(
            set[MAX_PROBES - 1],
            path(&[&format!("/n{}", MAX_PROBES - 1)])
        );
        within(crate::engine::test_support::HANG_SECS, move || {
            let scratch = Scratch::new("node_taps_cap");
            let played = start_headless(crate::engine::test_support::config(probed(&scratch)))
                .expect("the engine starts");
            let answer = played.channel().set_probes(set);
            reuben_native::diagnostics::log_snapshot(&played.shutdown());
            assert!(answer.is_ok(), "{answer:?}");
        });
    }

    #[test]
    fn a_playing_voicer_and_subpatch_report_a_level_on_the_port_their_bar_reads() {
        let scratch = Scratch::new("node_taps_levels");
        let top = probed(&scratch);
        let rig = Rig::on(scratch, top.clone());
        let taps: Vec<(String, Vec<Tap>)> = (tapped(&rig.session).into_iter())
            .filter(|(title, _)| ["/kick_v", "/bass", "/wrap"].contains(&title.as_str()))
            .collect();
        assert_eq!(taps.len(), 3);
        within(crate::engine::test_support::HANG_SECS, move || {
            let played = start_headless(crate::engine::test_support::config(top))
                .expect("the engine starts");
            let channel = played.channel();
            let all: Vec<Vec<Tap>> = taps.iter().map(|(_, taps)| taps.clone()).collect();
            channel.set_probes(probe_set(&all)).expect("set_probes");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let quiet = loop {
                let probes = channel.get_meters().expect("meters").probes;
                let quiet: Vec<String> = (taps.iter())
                    .filter(|(_, taps)| {
                        let levels = read(taps, &Reported::new(&probes));
                        levels.len() != taps.len()
                            || levels.iter().any(|l| l.level.rms_dbfs <= SCALE_FLOOR_DBFS)
                    })
                    .map(|(title, _)| title.clone())
                    .collect();
                if quiet.is_empty() || std::time::Instant::now() >= deadline {
                    break quiet;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            reuben_native::diagnostics::log_snapshot(&played.shutdown());
            assert!(quiet.is_empty(), "no level on the bars of {quiet:?}");
        });
    }

    #[test]
    fn an_unreported_output_keeps_its_column_empty() {
        let port = |name: &str| Port {
            name: name.to_string(),
            kind: PortKind::Signal,
        };
        let reported = |name: &str| PortLevel {
            port: name.to_string(),
            level: ChannelLevel {
                peak_dbfs: -6.0,
                rms_dbfs: -9.0,
            },
        };
        let outputs = [port("left"), port("through"), port("right")];
        let levels = [reported("left"), reported("right")];
        let slots: Vec<_> = (slots(&outputs, &levels).into_iter())
            .map(|slot| (slot.output, slot.level))
            .collect();
        assert_eq!(slots.len(), 3, "a column per Signal output");
        assert_eq!(slots[0], ("left", Some(&levels[0])));
        assert_eq!(
            slots[1],
            ("through", None),
            "the unreported output's column is empty"
        );
        assert_eq!(
            slots[2],
            ("right", Some(&levels[1])),
            "right stays in its own column"
        );
    }

    #[test]
    fn a_bar_reads_its_port_by_path_and_name_and_one_unreported_is_left_out() {
        let level = |peak_dbfs| ChannelLevel {
            peak_dbfs,
            rms_dbfs: peak_dbfs - 3.0,
        };
        let taps = [
            Tap {
                path: path(&["/bass/filter"]),
                port: "audio".to_string(),
                output: "out".to_string(),
            },
            Tap {
                path: path(&["/gone"]),
                port: "audio".to_string(),
                output: "other".to_string(),
            },
        ];
        let probes = [ProbeLevels {
            path: path(&["/bass/filter"]),
            ports: vec![PortLevel {
                port: "audio".to_string(),
                level: level(-6.0),
            }],
        }];
        assert_eq!(
            read(&taps, &Reported::new(&probes)),
            [PortLevel {
                port: "out".to_string(),
                level: level(-6.0),
            }]
        );
        assert!(read(&taps, &Reported::new(&[])).is_empty());
    }
}
