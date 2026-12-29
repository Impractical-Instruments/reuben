//! The canvas: the open document drawn as boxes and wires, and the gestures that edit it.
//!
//! Everything drawn comes from the server's structured read of the document, handed to
//! [`Canvas::reload`] whenever the session reads it. A box the document stores a position for is
//! drawn there; every other box is placed by [`place`](place::place)'s rule, until a gesture moves
//! or renames a box, adds a node or changes the wiring: that edit stores where every box is
//! drawn, so none jumps.
//!
//! Dragging empty canvas pans. Scrolling pans too, and zooms about the pointer when it is a pinch
//! or has the zoom modifier held. A click selects the box or wire under it, or nothing; with shift
//! held it adds a box to the selection or takes it out. A double-click on empty canvas brings the
//! whole document back into view; on a node that references a voice or a patch, it asks for that
//! document to be opened, which [`Canvas::take_entered`] hands the caller.
//!
//! Each finished gesture is one [`Gesture`], which the caller makes through [`Gesture::apply`];
//! nothing here writes. Dragging a box moves the selection with it. Dragging from an output port
//! draws a wire, and only the inputs whose type takes it are marked; dropping on one wires it.
//! An output pipe's input is one of them: dropping on it feeds the pipe from the wire's output in
//! place of what fed it. Delete removes the selected node or interface pipe or unwires the
//! selected wire, F2 renames the selected node, and right-click offers the same, or the add-node
//! palette on empty canvas: an Operator, or an instrument the server offers to play in a `subpatch`.
//! A node added there goes where the click was; one added from the button above the canvas goes at
//! the centre of the view, or the nearest spot free of other boxes.
//!
//! A node box with a Signal output carries a level meter, a bar per output, read from the engine
//! through the probe set [`Canvas::probe_paths`] names.

mod camera;
mod geometry;
mod gesture;
mod graph;
mod meters;
pub(crate) mod palette;
mod place;
mod view;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use eframe::egui::{self, Pos2, Rect, Sense, Vec2};
use reuben_agent_tools::names;
use reuben_api::authoring::{
    describe_operators, Boundary, DescribeBoundary, DescribeOperators, Diag, EditResult,
    InstrumentStructure, LayoutPosition, LayoutTarget, PortInfo, Refusal, WireCompatibility,
    WireVerdicts,
};
use reuben_api::engine::{call_tool, Channel, PortLevel, ProbeLevels};

use self::camera::Camera;
pub use self::gesture::{typed_address, Gesture};
pub use self::graph::Item;
pub(crate) use self::graph::PortKind;
use self::graph::{Graph, NodeBox, Port, PortRef, Problem};
use self::meters::Tap;
use self::palette::{Palette, Pick};
#[cfg(test)]
pub(crate) use self::view::last_card_path;
use crate::names::lexical;
use crate::session::Session;
use crate::theme;

/// How near a port's dot a press or drop must be to take it, in canvas units: half a port row,
/// so a press never takes the port of the row next to it.
const PORT_REACH: f32 = geometry::LINE / 2.0;

/// How near a wire a click must be to select it, in points on screen.
const WIRE_REACH: f32 = 6.0;

/// How near a wire's unwobbled curve a click at `zoom` must be to select it, in canvas units:
/// [`WIRE_REACH`] past the edge of the widest ink a cable is drawn in, so the whole of a fat cable
/// zoomed in is clickable.
fn wire_reach(zoom: f32) -> f32 {
    WIRE_REACH / zoom + view::cable_reach(zoom)
}

/// A document's graph and where each of its boxes is, in canvas units.
#[derive(Debug)]
struct Document {
    graph: Graph,
    /// Indexed as `graph.boxes`.
    rects: Vec<Rect>,
}

impl Document {
    fn of(graph: Graph) -> Self {
        let rects = place::place(&graph);
        Self { graph, rects }
    }

    /// The view that shows the whole document in `area`.
    fn fitted(&self, area: Rect) -> Camera {
        match geometry::bounds(self.rects.iter().copied()) {
            Some(bounds) => Camera::fit(bounds, area.size()),
            None => Camera {
                offset: egui::Vec2::ZERO,
                zoom: 1.0,
            },
        }
    }
}

fn load(read: &Result<InstrumentStructure, String>) -> Result<Document, String> {
    let structure = read.as_ref().map_err(String::clone)?;
    Ok(Document::of(Graph::from_structure(structure)))
}

/// A drag under way.
#[derive(Debug, Clone, PartialEq)]
enum Drag {
    Pan,
    /// The boxes `boxes`, moved `by` canvas units so far.
    Move {
        boxes: Vec<usize>,
        by: Vec2,
    },
    /// A wire from the output `from`, its loose end at `to`.
    Wire {
        from: PortRef,
        to: Pos2,
        /// Per input the wire could land on, `None` when its type takes the wire and why not when
        /// it does not. An input not listed is not a target at all.
        verdicts: BTreeMap<PortRef, Option<String>>,
    },
    /// A move or a wire the document changed under: its box and port indices may name other boxes
    /// now, so the rest of the drag does nothing.
    Dropped,
}

/// What is under a point.
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Box(Item),
    /// A wire, by its index in the graph.
    Wire(usize),
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
struct Renaming {
    from: String,
    text: String,
    /// Why the text as entered is not a name, until it is changed.
    refused: Option<String>,
}

/// The canvas of the open instrument, with how it is being looked at and what is selected.
pub struct Canvas {
    /// The server's name for the document drawn, while one is drawn.
    instrument: Option<String>,
    loaded: Option<Result<Document, String>>,
    /// `None` until the first frame, when the size of the area to fit the document into is known.
    camera: Option<Camera>,
    selection: Option<Item>,
    /// Boxes selected besides `selection`, with shift held; they move with it.
    also: Vec<Item>,
    /// The selected wire, by its index in the graph; a wire and boxes are never selected together.
    wire: Option<usize>,
    drag: Option<Drag>,
    /// What the open context menu was opened on.
    menu: Option<Target>,
    /// Where the open context menu was opened, in canvas units.
    menu_at: Pos2,
    renaming: Option<Renaming>,
    palette: Palette,
    /// The documents the drawn one is nested in, as the session's tree spells them.
    above: Vec<String>,
    /// Why the last gesture did not change the document, until the next one does.
    notice: Option<String>,
    /// The node whose voice or patch was asked to be opened, until the caller takes it.
    entered: Option<String>,
    /// Whether a box was picked by hand since the caller last asked: a selection the canvas
    /// changes itself, following a rename or a reload, is no pick.
    picked: bool,
    /// What each box's meter reads, indexed as the drawn document's boxes; empty until
    /// [`tap`](Self::tap) is called on what was last drawn.
    taps: Vec<Vec<Tap>>,
    /// The paths `taps` read, each once, as [`probe_paths`](Self::probe_paths) answers them.
    probes: Vec<Vec<String>>,
    /// Each node box's drive as its bolts last showed it, by address, so a box's bolts fall back
    /// across a reload of the same document rather than going out with it.
    released: HashMap<String, meters::Release>,
}

impl Canvas {
    /// A canvas drawing nothing, until [`reload`](Self::reload) hands it a document.
    pub fn empty() -> Self {
        Self {
            instrument: None,
            loaded: None,
            camera: None,
            selection: None,
            also: Vec::new(),
            wire: None,
            drag: None,
            menu: None,
            menu_at: Pos2::ZERO,
            renaming: None,
            palette: Palette::new(),
            above: Vec::new(),
            notice: None,
            entered: None,
            picked: false,
            taps: Vec::new(),
            probes: Vec::new(),
            released: HashMap::new(),
        }
    }

    /// Draw `read`, the document the server names `instrument` as just read, keeping the view.
    ///
    /// The selection is kept while the document still has the boxes it names. A selected wire and
    /// an open menu are let go, and a move or a wire being drawn is dropped for the rest of its
    /// drag, since the indices they hold may name something else now. A pan carries on.
    pub fn reload(&mut self, instrument: &str, read: &Result<InstrumentStructure, String>) {
        let loaded = load(read);
        if let Ok(doc) = &loaded {
            if (self.selection.as_ref()).is_some_and(|item| doc.graph.index_of(item).is_none()) {
                self.selection = None;
            }
            self.also.retain(|item| doc.graph.index_of(item).is_some());
            if self.selection.is_none() && !self.also.is_empty() {
                self.selection = Some(self.also.remove(0));
            }
        }
        // Another document's box at a shared address is another node, and does not take up its fall.
        if self.instrument.as_deref() != Some(instrument) {
            self.released.clear();
        }
        self.instrument = Some(instrument.to_string());
        self.loaded = Some(loaded);
        self.taps.clear();
        self.probes.clear();
        self.wire = None;
        if matches!(self.drag, Some(Drag::Move { .. } | Drag::Wire { .. })) {
            self.drag = Some(Drag::Dropped);
        }
        self.menu = None;
    }

    /// Name the documents the drawn one is nested in. Neither they nor the drawn one is offered to
    /// add as a `subpatch`: each already holds the drawn one, so it would hold itself.
    pub fn nested_in(&mut self, above: Vec<String>) {
        self.above = above;
    }

    /// The documents a `subpatch` added to the drawn one could not play, as the palette compares
    /// them.
    fn unnestable(&self) -> Vec<PathBuf> {
        (self.instrument.iter().chain(&self.above))
            .map(|source| lexical(Path::new(source)))
            .collect()
    }

    /// Resolve what each drawn box meters, `session` viewing the document drawn: where the trail
    /// puts its nodes in the engine's Plan, and what feeds each output of a `subpatch` node.
    pub fn tap(&mut self, session: &Session) {
        self.taps = match self.doc() {
            Some(doc) => meters::taps(&doc.graph, session),
            None => Vec::new(),
        };
        self.probes = meters::probe_set(&self.taps);
    }

    /// The engine paths of the nodes the drawn boxes meter, each once, in box order and no more
    /// than the engine takes in one set.
    pub fn probe_paths(&self) -> &[Vec<String>] {
        &self.probes
    }

    /// Whether the drawn document has a box for `item`.
    #[cfg(test)]
    pub(crate) fn draws(&self, item: &Item) -> bool {
        self.doc()
            .is_some_and(|doc| doc.graph.index_of(item).is_some())
    }

    /// Where each box of the drawn document is, in canvas units, by what it stands for.
    #[cfg(test)]
    pub(crate) fn drawn(&self) -> Vec<(Item, Rect)> {
        self.doc().map_or_else(Vec::new, |doc| {
            (doc.graph.boxes.iter().map(|b| b.item.clone()))
                .zip(doc.rects.iter().copied())
                .collect()
        })
    }

    /// Move the view by `delta` points, as a scroll does.
    #[cfg(test)]
    pub(crate) fn pan_by(&mut self, delta: Vec2) {
        self.pan(delta);
    }

    /// Ask for the voice or patch of the node at `address` to be opened, as a double-click on it
    /// does.
    #[cfg(test)]
    pub(crate) fn open_nested(&mut self, address: &str) {
        self.entered = Some(address.to_string());
    }

    /// The server's name for the document drawn, while one is.
    pub fn instrument(&self) -> Option<&str> {
        self.instrument.as_deref()
    }

    /// The address of the node whose voice or patch was asked to be opened since the last call.
    pub fn take_entered(&mut self) -> Option<String> {
        self.entered.take()
    }

    /// Whether a box was picked by hand since the last call, even one already selected.
    pub fn take_picked(&mut self) -> bool {
        std::mem::take(&mut self.picked)
    }

    /// Say why what was asked of the canvas did not happen, until the next edit lands.
    pub fn refuse(&mut self, why: String) {
        self.notice = Some(why);
    }

    /// The address of the node at `point`, in canvas units, when it references a voice or patch.
    fn nested_at(&self, point: Pos2) -> Option<String> {
        let doc = self.doc()?;
        let b = &doc.graph.boxes[geometry::hit(&doc.rects, point)?];
        match (&b.item, &b.nested) {
            (Item::Node(address), Some(_)) => Some(address.clone()),
            _ => None,
        }
    }

    /// The box selected first: the one the inspector shows.
    pub fn selection(&self) -> Option<&Item> {
        self.selection.as_ref()
    }

    fn doc(&self) -> Option<&Document> {
        self.loaded.as_ref().and_then(|loaded| loaded.as_ref().ok())
    }

    /// Every selected box, the first-selected first.
    fn selected(&self) -> Vec<&Item> {
        self.selection.iter().chain(&self.also).collect()
    }

    /// What is at `point`, in canvas units, seen at `zoom`.
    fn at(&self, point: Pos2, zoom: f32) -> Target {
        let Some(doc) = self.doc() else {
            return Target::Nothing;
        };
        if let Some(i) = geometry::hit(&doc.rects, point) {
            return Target::Box(doc.graph.boxes[i].item.clone());
        }
        match geometry::wire_at(&doc.graph, &doc.rects, point, wire_reach(zoom)) {
            Some(wire) => Target::Wire(wire),
            None => Target::Nothing,
        }
    }

    /// Select what is at `point`, in canvas units, seen at `zoom`. With `shift`, add the box there
    /// to the selection, or take it out.
    fn click(&mut self, point: Pos2, zoom: f32, shift: bool) {
        match (self.at(point, zoom), shift) {
            (Target::Box(item), true) if self.wire.is_none() => self.picked |= self.toggle(item),
            (Target::Box(item), _) => self.pick(item),
            (Target::Wire(_), true) => {}
            (Target::Wire(wire), false) => {
                self.select(None);
                self.wire = Some(wire);
            }
            (Target::Nothing, true) => {}
            (Target::Nothing, false) => self.select(None),
        }
    }

    /// Select `item` alone, as a click on its box does. A UI test selects through it too: the
    /// canvas paints its boxes, so there is no widget to click.
    pub(crate) fn select(&mut self, item: Option<Item>) {
        self.selection = item;
        self.also.clear();
        self.wire = None;
    }

    /// Select `item` alone by hand, as a click on its box does.
    pub(crate) fn pick(&mut self, item: Item) {
        self.select(Some(item));
        self.picked = true;
    }

    /// Add `item` to the selection, or take it out. Returns whether it was added.
    fn toggle(&mut self, item: Item) -> bool {
        if self.selection.as_ref() == Some(&item) {
            self.selection = (!self.also.is_empty()).then(|| self.also.remove(0));
        } else if let Some(i) = self.also.iter().position(|a| a == &item) {
            self.also.remove(i);
        } else if self.selection.is_none() {
            self.selection = Some(item);
            return true;
        } else {
            self.also.push(item);
            return true;
        }
        false
    }

    /// Begin a drag pressed at `point`, in canvas units: a wire from the output port there, else a
    /// move of the box there and the rest of the selection with it, else a pan. Which inputs take
    /// a wire is asked of the server through `channel`.
    fn press(&mut self, point: Pos2, shift: bool, channel: &dyn Fn() -> Option<Channel>) {
        let Some(doc) = self.doc() else {
            self.drag = Some(Drag::Pan);
            return;
        };
        if let Some(from) = geometry::output_at(&doc.graph, &doc.rects, point, PORT_REACH) {
            let verdicts = self.verdicts(from, channel).unwrap_or_else(|why| {
                self.notice = Some(why);
                BTreeMap::new()
            });
            self.drag = Some(Drag::Wire {
                from,
                to: point,
                verdicts,
            });
            return;
        }
        let Some(i) = geometry::hit(&doc.rects, point) else {
            self.drag = Some(Drag::Pan);
            return;
        };
        // No pick: moving boxes about is not asking to inspect one. The click that ends a press
        // with no drag picks.
        let item = doc.graph.boxes[i].item.clone();
        if !self.selected().contains(&&item) {
            if shift && self.wire.is_none() {
                self.toggle(item);
            } else {
                self.select(Some(item));
            }
        }
        let Some(doc) = self.doc() else {
            unreachable!("checked above")
        };
        let boxes = (self.selected().into_iter())
            .filter_map(|item| doc.graph.index_of(item))
            .collect();
        self.drag = Some(Drag::Move {
            boxes,
            by: Vec2::ZERO,
        });
    }

    /// Carry the drag on to `point`, `by` canvas units further than the last call.
    fn drag_to(&mut self, point: Pos2, by: Vec2) {
        match &mut self.drag {
            Some(Drag::Move { by: moved, .. }) => *moved += by,
            Some(Drag::Wire { to, .. }) => *to = point,
            Some(Drag::Pan | Drag::Dropped) | None => {}
        }
    }

    /// Carry the drag on by `delta` points on screen, the pointer now at `point` in canvas units.
    fn dragged(&mut self, point: Pos2, delta: Vec2) {
        let zoom = self.camera.map_or(1.0, |camera| camera.zoom);
        match &self.drag {
            Some(Drag::Pan) | None => self.pan(delta),
            Some(Drag::Dropped) => {}
            Some(Drag::Move { .. } | Drag::Wire { .. }) => self.drag_to(point, delta / zoom),
        }
    }

    /// End the drag at `point`, in canvas units, with the edit it makes, if any.
    fn release(&mut self, point: Pos2) -> Option<Gesture> {
        let drag = self.drag.take()?;
        let doc = self.doc()?;
        match drag {
            Drag::Pan | Drag::Dropped => None,
            Drag::Move { boxes, by } => {
                (by != Vec2::ZERO).then(|| Gesture::Move(moved(doc, &boxes, by)))
            }
            Drag::Wire { from, verdicts, .. } => {
                let to = geometry::input_at(&doc.graph, &doc.rects, point, PORT_REACH)?;
                match verdicts.get(&to)? {
                    Some(why) => {
                        self.notice = Some(why.clone());
                        None
                    }
                    None => {
                        let source = gesture::wire_source(&doc.graph, from)?;
                        gesture::wire_to(&doc.graph, &source, to)
                    }
                }
            }
        }
    }

    /// Ask the server which inputs, and which output pipes, of the document drawn take a wire from
    /// `from`.
    fn verdicts(
        &self,
        from: PortRef,
        channel: &dyn Fn() -> Option<Channel>,
    ) -> Result<BTreeMap<PortRef, Option<String>>, String> {
        let (Some(name), Some(doc)) = (&self.instrument, self.doc()) else {
            return Ok(BTreeMap::new());
        };
        let Some(source) = gesture::wire_source(&doc.graph, from) else {
            return Ok(BTreeMap::new());
        };
        let Some(channel) = channel() else {
            return Err("no engine is running to say which inputs take the wire".to_string());
        };
        let args = WireCompatibility {
            source: name.clone(),
            from: source,
            to: None,
        };
        let answer = call_tool(names::WIRE_COMPATIBILITY, &args, &channel)
            .map_err(|refusal| refusal.message)?;
        let answer: WireVerdicts = serde_json::from_value(answer.output)
            .map_err(|e| format!("the server's wire verdicts could not be read: {e}"))?;
        Ok((answer.verdicts.into_iter())
            .filter_map(|verdict| {
                let at = gesture::target_ref(&doc.graph, &verdict.target)?;
                Some((at, verdict.reason.filter(|_| !verdict.ok)))
            })
            .collect())
    }

    /// The edit the Delete key makes: unwire the selected wire, or remove the selected node or
    /// interface pipe.
    fn delete(&self) -> Option<Gesture> {
        match (self.wire, &self.selection) {
            (Some(wire), _) => self.unwire(wire),
            (None, Some(item)) => remove(item),
            (None, None) => None,
        }
    }

    /// The edit the context menu's Delete or Unwire makes, on what the menu was opened on.
    fn menu_delete(&self) -> Option<Gesture> {
        match self.menu.as_ref()? {
            Target::Box(item) => remove(item),
            Target::Wire(wire) => self.unwire(*wire),
            Target::Nothing => None,
        }
    }

    /// Unwire wire `wire` at its input end. `None` for the wire into an output pipe.
    fn unwire(&self, wire: usize) -> Option<Gesture> {
        let graph = &self.doc()?.graph;
        let (address, input) = gesture::input_end(graph, graph.wires.get(wire)?.to)?;
        Some(Gesture::Unwire { address, input })
    }

    /// Open the rename field on the selected node, as F2 does.
    fn rename_selected(&mut self) {
        if let Some(item) = self.selection.clone() {
            self.rename(&item);
        }
    }

    /// Open the rename field on the node the context menu was opened on.
    fn rename_menu_target(&mut self) {
        if let Some(Target::Box(item)) = self.menu.clone() {
            self.rename(&item);
        }
    }

    fn rename(&mut self, item: &Item) {
        if let Item::Node(address) = item {
            self.renaming = Some(Renaming {
                from: address.clone(),
                text: address.clone(),
                refused: None,
            });
        }
    }

    /// The rename the entered text asks for, closing the field. Text that names nothing is refused
    /// with the field left open.
    fn commit_rename(&mut self) -> Option<Gesture> {
        let renaming = self.renaming.as_mut()?;
        let to = gesture::typed_address(&renaming.text);
        if to == "/" {
            renaming.refused = Some("A node needs a name.".to_string());
            return None;
        }
        let from = self.renaming.take()?.from;
        (to != from).then_some(Gesture::Rename { from, to })
    }

    /// Open the context menu on what is at `point`, in canvas units, seen at `zoom`, selecting it
    /// unless it is a box already selected.
    fn open_menu(&mut self, point: Pos2, zoom: f32) {
        let target = self.at(point, zoom);
        match &target {
            Target::Box(item) if !self.selected().contains(&item) => {
                self.select(Some(item.clone()))
            }
            Target::Wire(wire) => {
                self.select(None);
                self.wire = Some(*wire);
            }
            _ => {}
        }
        self.menu = Some(target);
        self.menu_at = point;
    }

    /// Take in how `gesture` went: the selection follows a node added or renamed. An edit that did
    /// not land is the session's [`Feedback`](crate::feedback::Feedback) to say, not the canvas's.
    pub fn applied(&mut self, gesture: &Gesture, result: &Result<EditResult, Refusal>) {
        self.notice = None;
        if !matches!(result, Ok(edit) if edit.written) {
            return;
        }
        let edit = match gesture {
            Gesture::Pinned { edit, .. } => edit,
            _ => gesture,
        };
        match edit {
            Gesture::Add { address, .. } | Gesture::AddSubpatch { address, .. } => {
                self.pick(Item::Node(address.clone()))
            }
            Gesture::Rename { from, to } => {
                for item in self.selection.iter_mut().chain(&mut self.also) {
                    if item == &Item::Node(from.clone()) {
                        *item = Item::Node(to.clone());
                    }
                }
            }
            _ => {}
        }
    }

    /// Draw the canvas over the rest of `ui`, and return the edits the gestures finished this frame
    /// asks for. Draws nothing when no instrument is open.
    ///
    /// `rejected` is what the last edit of the drawn document was turned away with, shown on the
    /// boxes and ports it names beside what the load report says. `levels` is the engine's latest
    /// reading of the probed nodes, drawn on the boxes that meter them. `channel` reaches the
    /// server, which says which inputs take a wire being drawn and lists the instruments the
    /// add-node palette offers. A `read_only` canvas makes no
    /// edit: boxes are picked and opened, and a drag only pans.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rejected: &[Diag],
        levels: &[ProbeLevels],
        channel: &dyn Fn() -> Option<Channel>,
        read_only: bool,
    ) -> Vec<Gesture> {
        let doc = match &self.loaded {
            None => {
                ui.take_available_space();
                return Vec::new();
            }
            Some(Err(e)) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("No canvas: the instrument could not be read. {e}"),
                );
                ui.take_available_space();
                return Vec::new();
            }
            Some(Ok(doc)) => doc,
        };
        for problem in &doc.graph.problems {
            let color = if problem.error {
                ui.visuals().error_fg_color
            } else {
                ui.visuals().warn_fg_color
            };
            ui.colored_label(color, &problem.message);
        }
        if let Some(notice) = &self.notice {
            ui.colored_label(ui.visuals().warn_fg_color, notice);
        }
        let mut gestures = Vec::new();
        let mut picked = None;
        // Wrapped, so a narrow window or a wide face cannot push the canvas under the inspector.
        ui.horizontal_wrapped(|ui| {
            if read_only {
                ui.weak(
                    "Read-only: a mixer is edited in the Mixer view, or copied to an editable \
                     graph · double-click a channel to open its first slot",
                );
                return;
            }
            let unnestable = self.unnestable();
            ui.menu_button("Add node", |ui| {
                picked = self.palette.ui(ui, channel, &unnestable);
            });
            ui.weak(
                "Drag from an output to wire it · Delete removes the selection · F2 renames · \
                 right-click for more",
            );
        });

        let (response, painter) = ui.allocate_painter(ui.available_size(), Sense::click_and_drag());
        let area = response.rect;
        if self.camera.is_none() {
            self.camera = self.doc().map(|doc| doc.fitted(area));
        }
        let Some(camera) = self.camera else {
            unreachable!("a loaded document has a view")
        };
        let to_canvas = |p: Pos2| camera.to_canvas(area.min, p);
        if let Some(pick) = picked {
            let view = Rect::from_min_max(to_canvas(area.min), to_canvas(area.max));
            gestures.extend(self.add_in_view(pick, view, channel));
        }
        let pointer = response.hover_pos();
        let shift = ui.input(|i| i.modifiers.shift);

        let primary = egui::PointerButton::Primary;
        if response.drag_started_by(primary) && read_only {
            self.drag = Some(Drag::Pan);
        } else if response.drag_started_by(primary) {
            if let Some(origin) = ui.input(|i| i.pointer.press_origin()) {
                self.press(to_canvas(origin), shift, channel);
            }
        } else if response.drag_started() {
            self.drag = Some(Drag::Pan);
        }
        if response.dragged() {
            let at = (response.interact_pointer_pos()).map_or(Pos2::ZERO, to_canvas);
            self.dragged(at, response.drag_delta());
        }
        if let Some(pointer) = pointer {
            let (scroll, zoom) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
            self.pan(scroll);
            if zoom != 1.0 {
                if let Some(camera) = &mut self.camera {
                    camera.zoom_about(pointer - area.min, zoom);
                }
            }
        }
        if response.double_clicked() {
            let at = pointer.map(to_canvas);
            match at.and_then(|p| self.nested_at(p)) {
                Some(address) => self.entered = Some(address),
                None if !at.is_some_and(|p| self.at_box(p)) => {
                    self.camera = self.doc().map(|doc| doc.fitted(area));
                }
                None => {}
            }
        }
        if response.clicked() || response.drag_started_by(primary) {
            response.request_focus();
        }
        if response.clicked() {
            if let Some(p) = response.interact_pointer_pos() {
                self.click(to_canvas(p), camera.zoom, shift);
            }
        }
        if response.secondary_clicked() {
            if let Some(p) = response.interact_pointer_pos() {
                self.open_menu(to_canvas(p), camera.zoom);
            }
        }
        response.context_menu(|ui| {
            if let Some(edit) = self.menu_ui(ui, channel, read_only) {
                gestures.push(edit);
            }
        });
        let (delete, rename, escape) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                i.key_pressed(egui::Key::F2),
                i.key_pressed(egui::Key::Escape),
            )
        });
        let editing = response.has_focus() && !read_only;
        if editing && delete {
            gestures.extend(self.delete());
        }
        if editing && rename {
            self.rename_selected();
        }
        // egui lets go of the focused widget on Escape before the frame is drawn, so the canvas
        // sees the Escape that lost it its focus rather than holding focus.
        if escape && (response.has_focus() || response.lost_focus()) {
            self.select(None);
        }

        // A rejected edit's report is the whole document's, so it repeats any load error already
        // on the box.
        let extra: Vec<(usize, Problem)> = (self.doc().into_iter())
            .flat_map(|doc| {
                (rejected.iter())
                    .flat_map(|diag| doc.graph.pin(diag, true))
                    .filter(|(i, problem)| !doc.graph.boxes[*i].problems.contains(problem))
            })
            .collect();
        // Painted before a released drag is let go, so the frame it ends on still shows where the
        // boxes were dropped rather than where they were.
        let now = ui.input(|i| i.time);
        self.paint(&painter, ui.visuals(), area, &extra, levels, now);
        if response.drag_stopped() {
            let at = (response.interact_pointer_pos())
                .or(pointer)
                .map_or(Pos2::ZERO, to_canvas);
            gestures.extend(self.release(at));
        }
        let idle = !response.dragged() && !response.drag_stopped();
        if idle && matches!(self.drag, Some(Drag::Pan | Drag::Dropped)) {
            self.drag = None;
        }
        let said: Vec<String> = (pointer.zip(self.doc()))
            .and_then(|(p, doc)| geometry::hit(&doc.rects, to_canvas(p)).map(|i| (i, doc)))
            .map(|(i, doc)| {
                let pinned = (extra.iter()).filter(move |(j, _)| *j == i).map(|(_, p)| p);
                doc.graph.boxes[i].problems.iter().chain(pinned)
            })
            .into_iter()
            .flatten()
            .map(Problem::said)
            .collect();
        if !said.is_empty() {
            response.on_hover_text_at_pointer(said.join("\n"));
        }
        gestures.extend(self.rename_ui(ui, area));
        (gestures.into_iter())
            .map(|gesture| self.pinned(gesture))
            .collect()
    }

    /// `gesture`, first fixing every box the document stores no position for where it is drawn,
    /// when it changes how wide a box is, as a rename does with the title, or
    /// when it changes how the boxes are wired: the placement rule would lay them all out again
    /// around the new wiring, and boxes the gesture never touched would jump. An add is fixed by
    /// [`add_at`](Self::add_at), which knows where its node goes.
    fn pinned(&self, gesture: Gesture) -> Gesture {
        let disturbs = match gesture {
            Gesture::Wire { .. }
            | Gesture::Unwire { .. }
            | Gesture::Feed { .. }
            | Gesture::Remove { .. }
            | Gesture::RemoveInput { .. }
            | Gesture::RemoveOutput { .. }
            | Gesture::Rename { .. } => true,
            Gesture::Move(_)
            | Gesture::Add { .. }
            | Gesture::AddSubpatch { .. }
            | Gesture::Pinned { .. } => false,
        };
        let positions = match self.doc() {
            Some(doc) if disturbs => moved(doc, &[], Vec2::ZERO),
            _ => Vec::new(),
        };
        if positions.is_empty() {
            return gesture;
        }
        Gesture::Pinned {
            positions,
            edit: Box::new(gesture),
        }
    }

    fn at_box(&self, point: Pos2) -> bool {
        self.doc()
            .is_some_and(|doc| geometry::hit(&doc.rects, point).is_some())
    }

    fn pan(&mut self, delta: Vec2) {
        if let Some(camera) = &mut self.camera {
            camera.pan(delta);
        }
    }

    /// The edit adding a node of what was picked, at a free address, with its top-left corner at
    /// `at`, in canvas units. It also fixes every box the document stores no position for where it
    /// is drawn, or the placement rule would lay them out again below the new node.
    fn add_at(&self, pick: Pick, at: Pos2) -> Option<Gesture> {
        let doc = self.doc()?;
        let address = new_address(&doc.graph, &pick);
        let mut positions = moved(doc, &[], Vec2::ZERO);
        positions.push(LayoutPosition {
            target: gesture::layout_target(&Item::Node(address.clone())),
            x: at.x,
            y: at.y,
        });
        let edit = match pick {
            Pick::Operator(type_name) => Gesture::Add { address, type_name },
            Pick::Instrument(patch) => Gesture::AddSubpatch { address, patch },
        };
        Some(Gesture::Pinned {
            positions,
            edit: Box::new(edit),
        })
    }

    /// [`add_at`](Self::add_at) the centre of `view`, the part of the canvas on screen in canvas
    /// units, or the nearest spot to it that covers no box. `channel` reaches the server, which
    /// says what ports an instrument picked would have, and so how big its box is.
    fn add_in_view(
        &self,
        pick: Pick,
        view: Rect,
        channel: &dyn Fn() -> Option<Channel>,
    ) -> Option<Gesture> {
        let doc = self.doc()?;
        let size = geometry::size(&new_box(&doc.graph, &pick, channel));
        self.add_at(pick, place::free_spot(size, view, &doc.rects))
    }

    /// The context menu's contents; a `read_only` one offers only to open what a node references.
    /// `channel` reaches the server, which lists the instruments the palette offers.
    fn menu_ui(
        &mut self,
        ui: &mut egui::Ui,
        channel: &dyn Fn() -> Option<Channel>,
        read_only: bool,
    ) -> Option<Gesture> {
        if read_only && !matches!(self.menu, Some(Target::Box(Item::Node(_)))) {
            ui.close();
            return None;
        }
        match self.menu.clone() {
            Some(Target::Box(Item::Input(_) | Item::Output(_))) => {
                if ui.button("Delete").clicked() {
                    ui.close();
                    return self.menu_delete();
                }
                None
            }
            Some(Target::Box(Item::Node(address))) => {
                let nested = self.doc().and_then(|doc| {
                    let b = &doc.graph.boxes[doc.graph.index_of(&Item::Node(address.clone()))?];
                    Path::new(b.nested.as_deref()?)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                });
                if let Some(name) = nested {
                    if ui.button(format!("Open {name}")).clicked() {
                        self.entered = Some(address);
                        ui.close();
                        return None;
                    }
                    if read_only {
                        return None;
                    }
                    ui.separator();
                }
                if read_only {
                    ui.close();
                    return None;
                }
                if ui.button("Rename…").clicked() {
                    self.rename_menu_target();
                    ui.close();
                }
                if ui.button("Delete").clicked() {
                    ui.close();
                    return self.menu_delete();
                }
                None
            }
            Some(Target::Wire(_)) if self.menu_delete().is_some() => {
                if ui.button("Unwire").clicked() {
                    ui.close();
                    return self.menu_delete();
                }
                None
            }
            Some(Target::Nothing) => {
                let pick = self.palette.ui(ui, channel, &self.unnestable())?;
                self.add_at(pick, self.menu_at)
            }
            // The wire feeding an output pipe: a pipe always has a feed, so there is none to take
            // away, only another to drop on it.
            _ => {
                ui.close();
                None
            }
        }
    }

    /// The rename field, over the node being renamed; returns the rename once it is entered.
    /// The rename field, over the node being renamed; returns the rename once it is entered.
    fn rename_ui(&mut self, ui: &egui::Ui, area: Rect) -> Option<Gesture> {
        let renaming = self.renaming.as_mut()?;
        let camera = self.camera?;
        let doc = self.loaded.as_ref()?.as_ref().ok()?;
        let Some(i) = doc.graph.index_of(&Item::Node(renaming.from.clone())) else {
            self.renaming = None;
            return None;
        };
        let at = camera.to_screen(area.min, doc.rects[i].min);
        let mut done = None;
        egui::Window::new("Rename node")
            .collapsible(false)
            .resizable(false)
            .fixed_pos(at)
            .show(ui.ctx(), |ui| {
                let field = theme::field(ui, |ui| ui.text_edit_singleline(&mut renaming.text));
                field.request_focus();
                if field.changed() {
                    renaming.refused = None;
                }
                if let Some(why) = &renaming.refused {
                    ui.colored_label(ui.visuals().error_fg_color, why);
                }
                let (enter, escape) = ui.input(|i| {
                    (
                        i.key_pressed(egui::Key::Enter),
                        i.key_pressed(egui::Key::Escape),
                    )
                });
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() || enter {
                        done = Some(true);
                    }
                    if ui.button("Cancel").clicked() || escape {
                        done = Some(false);
                    }
                });
            });
        match done? {
            true => self.commit_rename(),
            false => {
                self.renaming = None;
                None
            }
        }
    }

    /// `now` is the frame's time in seconds, which the bolts fall back by.
    fn paint(
        &mut self,
        painter: &egui::Painter,
        visuals: &egui::Visuals,
        area: Rect,
        extra: &[(usize, Problem)],
        levels: &[ProbeLevels],
        now: f64,
    ) {
        let reported = meters::Reported::new(levels);
        let meters: Vec<_> = (self.taps.iter())
            .map(|taps| meters::read(taps, &reported))
            .collect();
        let (drives, falling) = self.bolt_drives(&meters, now);
        // At the meter poll's rate, so a fall moves as smoothly as a level does.
        if falling {
            painter
                .ctx()
                .request_repaint_after(crate::meter_strip::EVERY);
        }
        let (Some(doc), Some(camera)) = (self.doc(), self.camera) else {
            return;
        };
        let mut rects = doc.rects.clone();
        if let Some(Drag::Move { boxes, by }) = &self.drag {
            for &i in boxes {
                rects[i] = rects[i].translate(*by);
            }
        }
        let selected = (self.selected().into_iter())
            .filter_map(|item| doc.graph.index_of(item))
            .collect();
        let wiring = match &self.drag {
            Some(Drag::Wire { from, to, verdicts }) => Some(view::Wiring {
                from: *from,
                to: *to,
                verdicts,
            }),
            _ => None,
        };
        view::Scene {
            graph: &doc.graph,
            rects: &rects,
            camera,
            origin: area.min,
            selected,
            wire: self.wire,
            wiring,
            extra,
            meters: &meters,
            drives: &drives,
        }
        .paint(painter, visuals);
    }

    /// What each drawn box's bolts show at `now`, `read` being its levels, indexed as the drawn
    /// document's boxes; and whether any is still falling back. A falling box needs frames of its
    /// own: the meter poll that wakes the window slows once the engine stops.
    fn bolt_drives(&mut self, read: &[Vec<PortLevel>], now: f64) -> (Vec<meters::Drive>, bool) {
        let Some(Ok(doc)) = &self.loaded else {
            self.released.clear();
            return (Vec::new(), false);
        };
        // Rebuilt each frame, so a box gone from the document takes its entry with it.
        let mut last = std::mem::take(&mut self.released);
        let mut falling = false;
        let drives: Vec<meters::Drive> = (doc.graph.boxes.iter().enumerate())
            .map(|(i, b)| {
                let Item::Node(address) = &b.item else {
                    return meters::Drive::default();
                };
                let levels = read.get(i).map_or(&[][..], Vec::as_slice);
                let target = meters::drive(&meters::slots(&b.outputs, levels));
                let mut release = last.remove(address).unwrap_or_default();
                let shown = release.follow(target, now);
                self.released.insert(address.clone(), release);
                falling |= shown > target;
                shown
            })
            .collect();
        (drives, falling)
    }
}

/// A free address for a node of what was picked.
fn new_address(graph: &Graph, pick: &Pick) -> String {
    match pick {
        Pick::Operator(type_name) => gesture::free_address(graph, type_name),
        Pick::Instrument(patch) => gesture::subpatch_address(graph, patch),
    }
}

/// The box a node of what was picked will be drawn as. One whose ports cannot be read has none
/// here: it is still added, and only its size is short.
fn new_box(graph: &Graph, pick: &Pick, channel: &dyn Fn() -> Option<Channel>) -> NodeBox {
    let address = new_address(graph, pick);
    let (type_name, nested, ports) = match pick {
        Pick::Operator(type_name) => (type_name.as_str(), None, operator_ports(type_name)),
        Pick::Instrument(patch) => {
            let ports = channel().and_then(|channel| patch_ports(patch, &channel));
            ("subpatch", Some(patch.clone()), ports)
        }
    };
    let (inputs, outputs) = ports.unwrap_or_default();
    let mut new = NodeBox::node(address, type_name, nested, (&inputs, &outputs));
    if type_name == "channel" {
        // The loader makes a channel's ports from its slots, so its descriptor lists none.
        let signals = |names: [&str; 4]| {
            names
                .map(|name| Port {
                    name: name.to_string(),
                    kind: PortKind::Signal,
                })
                .to_vec()
        };
        new.inputs = signals(["in_l", "in_r", "gain", "pan"]);
        new.outputs = signals(["post_l", "post_r", "main1", "main2"]);
    }
    new
}

/// The inputs and outputs of the Operator `type_name`.
fn operator_ports(type_name: &str) -> Option<(Vec<PortInfo>, Vec<PortInfo>)> {
    let args = DescribeOperators {
        name: Some(type_name.to_string()),
        ..Default::default()
    };
    let operator = (describe_operators(&args).ok()?.output.operators?)
        .into_iter()
        .next()?;
    Some((operator.inputs, operator.outputs))
}

/// The inputs and outputs a `subpatch` playing the instrument the server names `patch` has.
fn patch_ports(patch: &str, channel: &Channel) -> Option<(Vec<PortInfo>, Vec<PortInfo>)> {
    let args = DescribeBoundary {
        source: patch.to_string(),
    };
    let answer = call_tool(names::DESCRIBE_BOUNDARY, &args, channel).ok()?;
    let boundary: Boundary = serde_json::from_value(answer.output).ok()?;
    Some((boundary.inputs, boundary.outputs))
}

/// The edit removing `item`.
fn remove(item: &Item) -> Option<Gesture> {
    Some(match item {
        Item::Node(address) => Gesture::Remove {
            address: address.clone(),
        },
        Item::Input(name) => Gesture::RemoveInput { name: name.clone() },
        Item::Output(name) => Gesture::RemoveOutput { name: name.clone() },
    })
}

/// Where each box goes when `boxes` are dropped `by` canvas units from where they are drawn: those
/// moved, and every box the document stores no position for yet, at the position it is drawn at.
/// A box placed by the rule would otherwise be placed again around the moved ones and jump.
///
/// Boxes at one address, which a document with errors can have, share one target, and a layout
/// naming a target twice is refused: only the box the server sets it on gets a position.
fn moved(doc: &Document, boxes: &[usize], by: Vec2) -> Vec<LayoutPosition> {
    (doc.graph.boxes.iter().zip(&doc.rects).enumerate())
        .filter_map(|(i, (b, rect))| {
            let at = if boxes.contains(&i) {
                rect.min + by
            } else if b.stored.is_none() {
                rect.min
            } else {
                return None;
            };
            let target = gesture::layout_target(&b.item);
            if let LayoutTarget::Node(address) = &target {
                // The first node there, before an input pipe that mints the same address.
                let set = doc.graph.index_of(&Item::Node(address.clone()));
                if set.is_some_and(|set| set != i) {
                    return None;
                }
            }
            Some(LayoutPosition {
                target,
                x: at.x,
                y: at.y,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;
    use reuben_api::authoring::{
        add_instrument_interface_output, add_instrument_node, new_instrument, read_instrument,
        set_instrument_layout, AddInstrumentInterfaceOutput, AddInstrumentNode, NewInstrument,
        ReadInstrument, Report, SetInstrumentLayout,
    };
    use reuben_api::FsResolver;
    use serde_json::json;

    use super::place::{overlaps, place};
    use super::*;
    use crate::config::test_support::TempConfig;
    use crate::edit::{restore, Restored};
    use crate::session::test_support::{Rig, Scratch};
    use crate::session::Direction;

    /// Read the instrument file at `instrument` from disk, as the server's tree read answers it.
    fn read(instrument: &Path) -> Result<InstrumentStructure, String> {
        let source = instrument.display().to_string();
        read_instrument(
            &ReadInstrument {
                source: source.clone(),
            },
            &FsResolver::for_document(&source).stat_only(),
        )
        .map(|answer| answer.output)
        .map_err(|refusal| refusal.message)
    }

    /// A canvas drawing the instrument file at `instrument`.
    fn opened(instrument: &Path) -> Canvas {
        let mut canvas = Canvas::empty();
        canvas.reload(&instrument.display().to_string(), &read(instrument));
        canvas
    }

    #[test]
    fn a_box_gone_quiet_keeps_drawing_while_its_bolts_fall_back() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../instruments/acid-techno.json");
        let mut canvas = opened(&path);
        let graph = &doc(&canvas).graph;
        let (i, output) = (graph.boxes.iter().enumerate())
            .find_map(|(i, b)| {
                let signal = b.outputs.iter().find(|p| p.kind == PortKind::Signal)?;
                matches!(b.item, Item::Node(_)).then(|| (i, signal.name.clone()))
            })
            .expect("a node with a Signal output");
        let at = |peak_dbfs: f32| {
            let mut read = vec![Vec::new(); i + 1];
            read[i].push(PortLevel {
                port: output.clone(),
                level: reuben_api::engine::ChannelLevel {
                    peak_dbfs,
                    rms_dbfs: peak_dbfs,
                },
            });
            read
        };
        let (drives, falling) = canvas.bolt_drives(&at(0.0), 1.0);
        assert_eq!(
            (drives[i].0, falling),
            (1.0, false),
            "full-scale RMS, at once"
        );
        let (drives, falling) = canvas.bolt_drives(&[], 1.5);
        assert!(falling, "still falling back");
        assert!((drives[i].0 - 0.5).abs() < 1e-6, "{:?}", drives[i]);
        assert!(drives.iter().enumerate().all(|(j, d)| j == i || d.0 == 0.0));
        let (drives, falling) = canvas.bolt_drives(&[], 2.5);
        assert_eq!(
            (drives[i].0, falling),
            (0.0, false),
            "gone out, so no more frames"
        );

        // A reload keeps a box's fall where the box is still drawn.
        canvas.bolt_drives(&at(0.0), 3.0);
        canvas.reload(&path.display().to_string(), &read(&path));
        let (drives, falling) = canvas.bolt_drives(&[], 3.25);
        assert!(falling && drives[i].0 > 0.7, "{:?}", drives[i]);

        // Another document's box at the same address starts dark.
        canvas.reload("another", &read(&path));
        let (drives, falling) = canvas.bolt_drives(&[], 3.3);
        assert_eq!((drives[i].0, falling), (0.0, false), "{:?}", drives[i]);
    }

    /// The server a canvas asks while no engine is running.
    fn no_engine() -> Option<Channel> {
        None
    }

    /// The three documents the canvas has to stay legible on.
    const LIBRARY: [&str; 3] = ["acid-techno", "groovebox", "breath-harp"];

    fn library(name: &str) -> Document {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../instruments")
            .join(format!("{name}.json"));
        load(&read(&path)).unwrap_or_else(|e| panic!("{name} reads: {e}"))
    }

    /// `doc`'s graph with every stored position dropped, so the test is of the placement rule
    /// whether or not the library document has since been given a layout.
    fn unplaced(doc: &Document) -> Graph {
        let mut graph = doc.graph.clone();
        for b in &mut graph.boxes {
            b.stored = None;
        }
        graph
    }

    #[test]
    fn the_library_instruments_read_whole_and_clean() {
        for name in LIBRARY {
            let doc = library(name);
            let graph = &doc.graph;
            assert!(graph.problems.is_empty(), "{name}: {:?}", graph.problems);
            for b in &graph.boxes {
                assert!(b.problems.is_empty(), "{name} {:?}", b.problems);
            }
            let nodes = graph.boxes.iter().filter(|b| !b.is_boundary()).count();
            assert!(nodes >= 20, "{name}: {nodes} nodes");
            assert!(graph.wires.len() >= nodes, "{name}");
            assert_eq!(doc.rects.len(), graph.boxes.len());
        }
    }

    #[test]
    fn a_double_click_opens_only_a_node_that_references_a_voice_or_patch() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../instruments/acid-techno.json");
        let canvas = opened(&path);
        let doc = canvas.doc().expect("it reads");
        let centre = |address: &str| {
            doc.rects[doc
                .graph
                .index_of(&Item::Node(address.into()))
                .expect("a node")]
            .center()
        };
        assert_eq!(
            canvas.nested_at(centre("/kick_v")),
            Some("/kick_v".to_string())
        );
        let kick = &doc.graph.boxes[doc.graph.index_of(&Item::Node("/kick_v".into())).unwrap()];
        assert_eq!(kick.subtitle, "voicer › kick-voice");
        assert!(kick
            .nested
            .as_deref()
            .is_some_and(|s| s.ends_with("kick-voice.json")));
        assert_eq!(canvas.nested_at(centre("/pad_pump")), None);
    }

    #[test]
    fn no_two_placed_boxes_of_a_library_instrument_overlap() {
        for name in LIBRARY {
            let rects = place(&unplaced(&library(name)));
            assert!(rects.iter().all(|r| r.is_finite()), "{name}");
            assert_eq!(overlaps(&rects), [], "{name}");
        }
    }

    #[test]
    fn a_library_instrument_is_placed_the_same_on_every_read() {
        for name in LIBRARY {
            let (first, second) = (library(name), library(name));
            assert_eq!(first.graph, second.graph, "{name}");
            assert_eq!(
                place(&unplaced(&first)),
                place(&unplaced(&second)),
                "{name}"
            );
        }
    }

    #[test]
    fn every_wire_of_a_library_instrument_runs_left_to_right() {
        for name in LIBRARY {
            let graph = unplaced(&library(name));
            let rects = place(&graph);
            for wire in &graph.wires {
                let (from, to) = (rects[wire.from.node], rects[wire.to.node]);
                assert!(
                    from.right() < to.left(),
                    "{name}: {:?} → {:?}",
                    graph.boxes[wire.from.node].item,
                    graph.boxes[wire.to.node].item
                );
            }
        }
    }

    #[test]
    fn a_position_stored_in_the_document_is_where_the_box_is_drawn() {
        let temp = TempConfig::new();
        std::fs::create_dir_all(&temp.path).unwrap();
        let path = temp.path.join("seed.json");
        let source = path.display().to_string();
        let store = FsResolver::for_document(&source);
        new_instrument(
            &NewInstrument {
                source: source.clone(),
                name: "seed".into(),
            },
            &store,
        )
        .unwrap();
        let address = "/osc".to_string();
        add_instrument_node(
            &AddInstrumentNode {
                source: source.clone(),
                address: address.clone(),
                type_name: "oscillator".into(),
                ..Default::default()
            },
            &store,
        )
        .unwrap();
        let before = load(&read(&path)).unwrap();
        let unmoved = before.graph.index_of(&Item::Node(address.clone())).unwrap();
        assert_eq!(before.graph.boxes[unmoved].stored, None);
        set_instrument_layout(
            &SetInstrumentLayout {
                source,
                positions: vec![LayoutPosition {
                    target: LayoutTarget::Node(address.clone()),
                    x: 640.0,
                    y: -120.0,
                }],
                expect: None,
            },
            &store,
        )
        .unwrap();

        let after = load(&read(&path)).unwrap();
        let moved = after.graph.index_of(&Item::Node(address)).unwrap();
        assert_eq!(after.rects[moved].min, Pos2::new(640.0, -120.0));
        assert_eq!(overlaps(&after.rects), []);
    }

    #[test]
    fn a_reload_draws_the_file_again_and_keeps_the_view_and_a_selection_that_still_exists() {
        let temp = TempConfig::new();
        std::fs::create_dir_all(&temp.path).unwrap();
        let path = temp.path.join("seed.json");
        let source = path.display().to_string();
        let store = FsResolver::for_document(&source);
        new_instrument(
            &NewInstrument {
                source: source.clone(),
                name: "seed".into(),
            },
            &store,
        )
        .unwrap();
        let add = |address: &str| {
            add_instrument_node(
                &AddInstrumentNode {
                    source: source.clone(),
                    address: address.into(),
                    type_name: "oscillator".into(),
                    ..Default::default()
                },
                &store,
            )
            .unwrap();
        };
        add("/kept");
        let mut canvas = opened(&path);
        let camera = Camera {
            offset: egui::Vec2::new(7.0, -3.0),
            zoom: 0.5,
        };
        canvas.camera = Some(camera);
        canvas.selection = Some(Item::Node("/kept".into()));
        let boxes = |canvas: &Canvas| match &canvas.loaded {
            Some(Ok(doc)) => doc.graph.boxes.len(),
            other => panic!("not loaded: {other:?}"),
        };
        let before = boxes(&canvas);

        add("/added");
        canvas.reload(&path.display().to_string(), &read(&path));
        assert_eq!(boxes(&canvas), before + 1);
        assert_eq!(canvas.camera, Some(camera));
        assert_eq!(canvas.selection, Some(Item::Node("/kept".into())));

        canvas.selection = Some(Item::Node("/gone".into()));
        canvas.reload(&path.display().to_string(), &read(&path));
        assert_eq!(canvas.selection, None);
    }

    #[test]
    fn a_sample_that_does_not_resolve_is_a_warning_on_the_node_that_reads_it() {
        let scratch = crate::session::test_support::Scratch::new("canvas_missing_sample");
        let lib = scratch.library();
        std::fs::remove_file(lib.join("samples/testvox.wav")).expect("the sample is there");
        let doc = load(&read(&lib.join("granular-cloud.json"))).expect("it reads");
        let cloud = doc.graph.index_of(&Item::Node("/cloud".into())).unwrap();
        let problems = &doc.graph.boxes[cloud].problems;
        assert!(
            (problems.iter()).any(|p| !p.error && p.message.contains("testvox.wav")),
            "{problems:?} {:?}",
            doc.graph.problems
        );
    }

    #[test]
    fn a_file_that_is_not_a_document_is_reported_not_drawn() {
        let missing = PathBuf::from("does-not-exist.json");
        assert!(load(&read(&missing)).is_err());
    }

    #[test]
    fn a_click_selects_the_box_under_it_and_a_click_on_nothing_clears() {
        let mut canvas = Canvas::empty();
        canvas.loaded = Some(Ok(library("breath-harp")));
        let (item, inside, outside) = {
            let Some(Ok(doc)) = &canvas.loaded else {
                unreachable!()
            };
            let all = geometry::bounds(doc.rects.iter().copied()).unwrap();
            (
                doc.graph.boxes[3].item.clone(),
                doc.rects[3].center(),
                all.max + egui::Vec2::splat(50.0),
            )
        };
        canvas.click(inside, 1.0, false);
        assert_eq!(canvas.selection, Some(item));
        canvas.click(outside, 1.0, false);
        assert_eq!(canvas.selection, None);
    }

    #[test]
    fn the_selection_shown_is_the_box_selected_first() {
        let mut canvas = Canvas::empty();
        let (first, second) = (Item::Node("/a".into()), Item::Node("/b".into()));
        canvas.select(Some(first.clone()));
        canvas.toggle(second.clone());
        assert_eq!(canvas.selection(), Some(&first));
        canvas.toggle(first);
        assert_eq!(canvas.selection(), Some(&second));
        canvas.select(None);
        assert_eq!(canvas.selection(), None);
    }

    #[test]
    fn no_instrument_has_nothing_to_select() {
        let mut canvas = Canvas::empty();
        canvas.click(Pos2::ZERO, 1.0, false);
        assert_eq!(canvas.selection, None);
    }

    /// An instrument file: `/osc` wired into `/filter`, which feeds the output pipe `main`, and a
    /// `/clock` nothing is wired to. Nothing has a stored position.
    struct Seed {
        _temp: TempConfig,
        path: PathBuf,
    }

    impl Seed {
        fn new() -> Self {
            let temp = TempConfig::new();
            std::fs::create_dir_all(&temp.path).unwrap();
            let path = temp.path.join("seed.json");
            let source = path.display().to_string();
            let store = FsResolver::for_document(&source);
            new_instrument(
                &NewInstrument {
                    source: source.clone(),
                    name: "seed".into(),
                },
                &store,
            )
            .unwrap();
            let node = |address: &str, type_name: &str, inputs: serde_json::Value| {
                let edit = add_instrument_node(
                    &AddInstrumentNode {
                        source: source.clone(),
                        address: address.into(),
                        type_name: type_name.into(),
                        inputs: serde_json::from_value(inputs).unwrap(),
                        ..Default::default()
                    },
                    &store,
                )
                .unwrap()
                .output;
                assert!(edit.written, "{:?}", edit.report);
            };
            node("/osc", "oscillator", json!({}));
            node(
                "/filter",
                "filter",
                json!({ "audio": { "from": "/osc.audio" } }),
            );
            node("/clock", "clock", json!({}));
            let edit = add_instrument_interface_output(
                &AddInstrumentInterfaceOutput {
                    source,
                    name: "main".into(),
                    from: "/filter.audio".into(),
                    ..Default::default()
                },
                &store,
            )
            .unwrap()
            .output;
            assert!(edit.written, "{:?}", edit.report);
            Self { _temp: temp, path }
        }

        fn canvas(&self) -> Canvas {
            opened(&self.path)
        }

        fn reload(&self, canvas: &mut Canvas) {
            canvas.reload(&self.path.display().to_string(), &read(&self.path));
        }

        fn source(&self) -> String {
            self.path.display().to_string()
        }

        /// Change the file's JSON by hand, as no verb would write a document with errors.
        fn rewrite(&self, change: impl FnOnce(&mut serde_json::Value)) {
            let text = std::fs::read_to_string(&self.path).unwrap();
            let mut doc = serde_json::from_str(&text).unwrap();
            change(&mut doc);
            std::fs::write(&self.path, doc.to_string()).unwrap();
        }

        /// A server with the seed open, for a canvas to ask which inputs take a wire.
        fn served(&self, test: &str) -> Rig {
            Rig::on(Scratch::new(test), self.path.clone())
        }
    }

    fn node_of<'a>(doc: &'a mut serde_json::Value, address: &str) -> &'a mut serde_json::Value {
        (doc["nodes"].as_array_mut().unwrap().iter_mut())
            .find(|node| node["address"] == address)
            .unwrap()
    }

    fn doc(canvas: &Canvas) -> &Document {
        canvas.doc().expect("the document loaded")
    }

    fn port(canvas: &Canvas, node: &str, name: &str, output: bool) -> (PortRef, Pos2) {
        let doc = doc(canvas);
        let i = doc.graph.index_of(&Item::Node(node.into())).unwrap();
        let b = &doc.graph.boxes[i];
        let ports = if output { &b.outputs } else { &b.inputs };
        let p = ports.iter().position(|p| p.name == name).unwrap();
        let at = if output {
            geometry::output_pos(b, doc.rects[i], p)
        } else {
            geometry::input_pos(b, doc.rects[i], p)
        };
        (PortRef { node: i, port: p }, at)
    }

    fn middle_of(canvas: &Canvas, item: &Item) -> Pos2 {
        let doc = doc(canvas);
        doc.rects[doc.graph.index_of(item).unwrap()].center()
    }

    /// A point on the wire into `to`, a little way along it so no box is under it.
    fn on_wire(canvas: &Canvas, to: &Item) -> Pos2 {
        let doc = doc(canvas);
        let to = doc.graph.index_of(to).unwrap();
        let wire = doc.graph.wires.iter().find(|w| w.to.node == to).unwrap();
        let [a, b, c, d] = geometry::wire_curve(&doc.graph, &doc.rects, wire);
        ((a.to_vec2() + b.to_vec2() * 3.0 + c.to_vec2() * 3.0 + d.to_vec2()) / 8.0).to_pos2()
    }

    #[test]
    fn a_wire_dragged_from_an_output_marks_the_inputs_that_take_it_and_wires_the_one_dropped_on() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let rig = seed.served("canvas_wire_marks");
        let (from, start) = port(&canvas, "/osc", "audio", true);
        let (cutoff, cutoff_at) = port(&canvas, "/filter", "cutoff", false);
        let (sync, _) = port(&canvas, "/clock", "sync", false);

        canvas.press(start + Vec2::new(2.0, 1.0), false, &rig.channel_source());
        let Some(Drag::Wire {
            from: f, verdicts, ..
        }) = &canvas.drag
        else {
            panic!("not a wire: {:?}", canvas.drag)
        };
        assert_eq!(*f, from);
        assert_eq!(verdicts.get(&cutoff), Some(&None));
        assert!(matches!(verdicts.get(&sync), Some(Some(_))), "{verdicts:?}");

        canvas.drag_to(cutoff_at, Vec2::ZERO);
        assert_eq!(
            canvas.release(cutoff_at + Vec2::new(-2.0, 2.0)),
            Some(Gesture::Wire {
                address: "/filter".into(),
                input: "cutoff".into(),
                from: "/osc.audio".into(),
            })
        );
        assert_eq!(canvas.drag, None);
    }

    #[test]
    fn a_wire_dropped_on_an_input_that_refuses_it_edits_nothing_and_says_why() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let rig = seed.served("canvas_wire_refused");
        let channel = rig.channel_source();
        let (_, start) = port(&canvas, "/osc", "audio", true);
        let (_, sync_at) = port(&canvas, "/clock", "sync", false);
        canvas.press(start, false, &channel);
        assert_eq!(canvas.notice, None, "the server answered");
        assert_eq!(canvas.release(sync_at), None);
        assert!(canvas.notice.is_some());

        canvas.notice = None;
        canvas.press(start, false, &channel);
        assert_eq!(canvas.release(sync_at + Vec2::new(0.0, 400.0)), None);
        assert_eq!(canvas.notice, None, "a drop on nothing is not a refusal");
    }

    #[test]
    fn a_box_dragged_is_moved_and_every_unplaced_box_is_fixed_where_it_is_drawn() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let osc = Item::Node("/osc".into());
        let by = Vec2::new(10.0, 25.0);
        canvas.press(middle_of(&canvas, &osc), false, &no_engine);
        assert_eq!(canvas.selection, Some(osc.clone()));
        canvas.drag_to(Pos2::ZERO, by * 0.5);
        canvas.drag_to(Pos2::ZERO, by * 0.5);
        let Some(Gesture::Move(positions)) = canvas.release(Pos2::ZERO) else {
            panic!("not a move")
        };
        let before = doc(&canvas).rects.clone();
        assert_eq!(positions.len(), before.len(), "{positions:?}");
        let osc_at = doc(&canvas).graph.index_of(&osc).unwrap();

        set_instrument_layout(
            &SetInstrumentLayout {
                source: seed.path.display().to_string(),
                positions,
                expect: None,
            },
            &FsResolver::for_document(&seed.path.display().to_string()),
        )
        .unwrap();
        seed.reload(&mut canvas);
        for (i, (now, was)) in doc(&canvas).rects.iter().zip(&before).enumerate() {
            let expected = if i == osc_at { was.translate(by) } else { *was };
            assert_eq!(*now, expected, "box {i}");
        }
    }

    #[test]
    fn a_box_added_with_shift_moves_with_the_selection_and_a_press_on_nothing_pans() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let (osc, clock) = (Item::Node("/osc".into()), Item::Node("/clock".into()));
        canvas.click(middle_of(&canvas, &osc), 1.0, false);
        canvas.press(middle_of(&canvas, &clock), true, &no_engine);
        assert_eq!(canvas.selected(), [&osc, &clock]);
        canvas.drag_to(Pos2::ZERO, Vec2::new(5.0, 0.0));
        let Some(Gesture::Move(positions)) = canvas.release(Pos2::ZERO) else {
            panic!("not a move")
        };
        let doc = doc(&canvas);
        for item in [&osc, &clock] {
            let was = doc.rects[doc.graph.index_of(item).unwrap()].min;
            let to = positions
                .iter()
                .find(|p| p.target == gesture::layout_target(item))
                .unwrap();
            assert_eq!(Pos2::new(to.x, to.y), was + Vec2::new(5.0, 0.0), "{item:?}");
        }

        let nowhere = geometry::bounds(doc.rects.iter().copied()).unwrap().max + Vec2::splat(500.0);
        canvas.press(nowhere, false, &no_engine);
        assert_eq!(canvas.drag, Some(Drag::Pan));
        assert_eq!(canvas.release(nowhere), None);
    }

    #[test]
    fn only_a_click_that_selects_a_box_is_a_pick() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let (osc, clock) = (Item::Node("/osc".into()), Item::Node("/clock".into()));
        canvas.click(middle_of(&canvas, &osc), 1.0, false);
        assert!(canvas.take_picked());
        assert!(!canvas.take_picked(), "taken once");
        canvas.click(middle_of(&canvas, &osc), 1.0, false);
        assert!(canvas.take_picked(), "even the box already selected");
        canvas.click(middle_of(&canvas, &clock), 1.0, true);
        assert!(canvas.take_picked(), "a box added with shift");
        canvas.click(middle_of(&canvas, &clock), 1.0, true);
        assert!(!canvas.take_picked(), "a box taken out with shift");

        canvas.press(middle_of(&canvas, &clock), false, &no_engine);
        canvas.drag_to(Pos2::ZERO, Vec2::new(5.0, 0.0));
        canvas.release(Pos2::ZERO);
        assert!(!canvas.take_picked(), "a box moved");

        canvas.click(on_wire(&canvas, &Item::Node("/filter".into())), 1.0, false);
        assert!(!canvas.take_picked(), "a wire");
        let doc = doc(&canvas);
        let nowhere = geometry::bounds(doc.rects.iter().copied()).unwrap().max + Vec2::splat(500.0);
        canvas.click(nowhere, 1.0, false);
        assert!(!canvas.take_picked(), "nothing");
    }

    #[test]
    fn a_box_pressed_without_moving_is_no_edit() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        canvas.press(
            middle_of(&canvas, &Item::Node("/osc".into())),
            false,
            &no_engine,
        );
        assert_eq!(canvas.release(Pos2::ZERO), None);
    }

    #[test]
    fn delete_removes_the_selected_node_or_pipe_or_unwires_the_selected_wire() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        assert_eq!(canvas.delete(), None);

        let filter = Item::Node("/filter".into());
        canvas.click(middle_of(&canvas, &filter), 1.0, false);
        assert_eq!(
            canvas.delete(),
            Some(Gesture::Remove {
                address: "/filter".into()
            })
        );

        canvas.click(on_wire(&canvas, &filter), 1.0, false);
        assert_eq!(canvas.selection, None);
        assert!(canvas.wire.is_some());
        assert_eq!(
            canvas.delete(),
            Some(Gesture::Unwire {
                address: "/filter".into(),
                input: "audio".into(),
            })
        );

        // An output pipe always has its feed.
        canvas.click(on_wire(&canvas, &Item::Output("main".into())), 1.0, false);
        assert!(canvas.wire.is_some());
        assert_eq!(canvas.delete(), None);

        canvas.click(middle_of(&canvas, &Item::Output("main".into())), 1.0, false);
        assert_eq!(
            canvas.delete(),
            Some(Gesture::RemoveOutput {
                name: "main".into()
            })
        );
    }

    #[test]
    fn a_wire_dropped_on_an_output_pipe_feeds_it_from_that_output() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let main = Item::Output("main".into());
        let main_at = {
            let doc = doc(&canvas);
            let i = doc.graph.index_of(&main).unwrap();
            geometry::input_pos(&doc.graph.boxes[i], doc.rects[i], 0)
        };
        let (_, start) = port(&canvas, "/osc", "audio", true);
        let rig = seed.served("canvas_wire_feeds_pipe");

        canvas.press(start, false, &rig.channel_source());
        let Some(Drag::Wire { verdicts, .. }) = &canvas.drag else {
            panic!("not a wire: {:?}", canvas.drag)
        };
        let pipe = doc(&canvas).graph.index_of(&main).unwrap();
        assert_eq!(
            verdicts.get(&PortRef {
                node: pipe,
                port: 0
            }),
            Some(&None)
        );
        assert_eq!(
            canvas.release(main_at),
            Some(Gesture::Feed {
                name: "main".into(),
                from: "/osc.audio".into(),
            })
        );
    }

    #[test]
    fn a_node_is_added_at_a_free_address_and_selected_once_it_lands() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let add = canvas
            .add_at(Pick::Operator("oscillator".into()), Pos2::ZERO)
            .unwrap();
        let Gesture::Pinned { edit, .. } = &add else {
            panic!("{add:?}")
        };
        assert_eq!(
            **edit,
            Gesture::Add {
                address: "/oscillator".into(),
                type_name: "oscillator".into(),
            }
        );
        let landed = |written: bool| {
            Ok(EditResult {
                report: Report {
                    ok: written,
                    errors: Vec::new(),
                    warnings: Vec::new(),
                },
                pre_existing: Vec::new(),
                written,
                hash: String::new(),
                notes: Vec::new(),
                zoom: String::new(),
                beside: Vec::new(),
                beside_changed: Vec::new(),
            })
        };
        canvas.applied(&add, &landed(true));
        assert_eq!(canvas.selection, Some(Item::Node("/oscillator".into())));
        assert!(canvas.take_picked(), "an added node is picked");

        let rename = Gesture::Rename {
            from: "/oscillator".into(),
            to: "/lead".into(),
        };
        canvas.applied(&rename, &landed(true));
        assert_eq!(canvas.selection, Some(Item::Node("/lead".into())));
        assert!(
            !canvas.take_picked(),
            "a rename follows the node, picking nothing"
        );

        canvas.applied(&add, &landed(false));
        assert_eq!(canvas.selection, Some(Item::Node("/lead".into())));
        canvas.notice = Some("a refused drop".into());
        canvas.applied(
            &add,
            &Err(Refusal {
                message: "no".into(),
            }),
        );
        assert_eq!(canvas.notice, None, "the session's feedback says it");
    }

    #[test]
    fn renaming_starts_on_the_selected_node_only() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        canvas.rename_selected();
        assert_eq!(canvas.renaming, None);
        canvas.click(middle_of(&canvas, &Item::Output("main".into())), 1.0, false);
        canvas.rename_selected();
        assert_eq!(canvas.renaming, None);
        canvas.click(middle_of(&canvas, &Item::Node("/osc".into())), 1.0, false);
        canvas.rename_selected();
        assert_eq!(
            canvas.renaming,
            Some(Renaming {
                from: "/osc".into(),
                text: "/osc".into(),
                refused: None,
            })
        );
    }

    #[test]
    fn the_context_menu_acts_on_what_was_right_clicked_not_on_the_selection() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let (osc, clock) = (Item::Node("/osc".into()), Item::Node("/clock".into()));
        canvas.click(middle_of(&canvas, &osc), 1.0, false);
        canvas.click(middle_of(&canvas, &clock), 1.0, true);
        assert_eq!(canvas.selected(), [&osc, &clock]);

        canvas.open_menu(middle_of(&canvas, &clock), 1.0);
        assert_eq!(
            canvas.selected(),
            [&osc, &clock],
            "a selected box keeps the selection"
        );
        assert_eq!(
            canvas.menu_delete(),
            Some(Gesture::Remove {
                address: "/clock".into()
            })
        );
        canvas.rename_menu_target();
        assert_eq!(
            canvas.renaming.as_ref().map(|r| r.from.as_str()),
            Some("/clock")
        );

        canvas.renaming = None;
        canvas.open_menu(on_wire(&canvas, &Item::Node("/filter".into())), 1.0);
        canvas.rename_menu_target();
        assert_eq!(canvas.renaming, None, "a wire has no name");
        assert_eq!(
            canvas.menu_delete(),
            Some(Gesture::Unwire {
                address: "/filter".into(),
                input: "audio".into(),
            })
        );

        canvas.open_menu(middle_of(&canvas, &Item::Output("main".into())), 1.0);
        assert_eq!(
            canvas.menu_delete(),
            Some(Gesture::RemoveOutput {
                name: "main".into()
            })
        );
    }

    #[test]
    fn a_rename_to_no_name_is_refused_with_the_field_left_open() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        canvas.click(middle_of(&canvas, &Item::Node("/osc".into())), 1.0, false);
        for nothing in ["", "   ", "/", " / "] {
            canvas.rename_selected();
            canvas.renaming.as_mut().unwrap().text = nothing.into();
            assert_eq!(canvas.commit_rename(), None, "{nothing:?}");
            let renaming = canvas.renaming.as_ref().expect("still open");
            assert!(renaming.refused.is_some(), "{nothing:?}");
        }

        canvas.renaming.as_mut().unwrap().text = "/osc".into();
        assert_eq!(canvas.commit_rename(), None, "an unchanged name is no edit");
        assert_eq!(canvas.renaming, None);

        canvas.rename_selected();
        canvas.renaming.as_mut().unwrap().text = " lead ".into();
        assert_eq!(
            canvas.commit_rename(),
            Some(Gesture::Rename {
                from: "/osc".into(),
                to: "/lead".into(),
            })
        );
        assert_eq!(canvas.renaming, None);
    }

    /// Another writer's edit to the seed: `/filter`'s audio input unwired, so the seed has one wire
    /// fewer.
    fn unwire_elsewhere(seed: &Seed) {
        let edit = reuben_api::authoring::unwire_instrument_input(
            &reuben_api::authoring::UnwireInstrumentInput {
                source: seed.source(),
                address: "/filter".into(),
                input: "audio".into(),
                expect: None,
            },
            &FsResolver::for_document(&seed.source()),
        )
        .unwrap()
        .output;
        assert!(edit.written, "{:?}", edit.report);
    }

    #[test]
    fn a_reload_during_a_move_or_a_wire_drops_it_and_the_rest_of_the_drag_does_nothing() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        let camera = Camera {
            offset: Vec2::new(3.0, 4.0),
            zoom: 1.0,
        };
        canvas.camera = Some(camera);
        let (_, start) = port(&canvas, "/osc", "audio", true);
        let starts = [middle_of(&canvas, &Item::Node("/clock".into())), start];
        unwire_elsewhere(&seed);
        for start in starts {
            canvas.press(start, false, &no_engine);
            assert!(
                matches!(canvas.drag, Some(Drag::Move { .. } | Drag::Wire { .. })),
                "{:?}",
                canvas.drag
            );
            seed.reload(&mut canvas);
            assert_eq!(canvas.drag, Some(Drag::Dropped));
            canvas.dragged(start + Vec2::new(40.0, 0.0), Vec2::new(40.0, 0.0));
            assert_eq!(
                canvas.camera,
                Some(camera),
                "the drag did not turn into a pan"
            );
            assert_eq!(canvas.release(start + Vec2::new(40.0, 0.0)), None);
            assert_eq!(canvas.drag, None);
        }

        canvas.press(Pos2::new(-5000.0, -5000.0), false, &no_engine);
        assert_eq!(canvas.drag, Some(Drag::Pan));
        seed.reload(&mut canvas);
        canvas.dragged(Pos2::ZERO, Vec2::new(10.0, 0.0));
        assert_eq!(
            canvas.camera.map(|c| c.offset),
            Some(Vec2::new(13.0, 4.0)),
            "a pan carries on through a reload"
        );
    }

    #[test]
    fn a_reload_lets_go_of_a_selected_wire_the_document_may_no_longer_have() {
        let seed = Seed::new();
        let mut canvas = seed.canvas();
        // The last wire, so that with one wire fewer its index names nothing.
        let last = doc(&canvas).graph.wires.len() - 1;
        let into = doc(&canvas).graph.wires[last].to.node;
        let into = doc(&canvas).graph.boxes[into].item.clone();
        canvas.click(on_wire(&canvas, &into), 1.0, false);
        assert_eq!(canvas.wire, Some(last));

        unwire_elsewhere(&seed);
        seed.reload(&mut canvas);
        assert_eq!(canvas.wire, None);
        assert_eq!(canvas.delete(), None);
    }

    /// Make `gesture` as the editor does, and check that every box still drawn is where it was,
    /// and that one undo puts the document back as it was.
    fn moves_nothing(test: &str, gesture: impl FnOnce(&mut Canvas) -> Option<Gesture>) {
        moves_nothing_in(&Seed::new(), test, gesture);
    }

    /// [`moves_nothing`], in the document `seed` holds.
    fn moves_nothing_in(
        seed: &Seed,
        test: &str,
        gesture: impl FnOnce(&mut Canvas) -> Option<Gesture>,
    ) {
        let mut rig = seed.served(test);
        let mut canvas = seed.canvas();
        let was: Vec<(Item, Rect)> = (doc(&canvas).graph.boxes.iter())
            .map(|b| b.item.clone())
            .zip(doc(&canvas).rects.iter().copied())
            .collect();
        let hash = rig.session.viewed().hash().map(str::to_string);

        let asked = gesture(&mut canvas).expect("an edit");
        let gesture = canvas.pinned(asked.clone());
        let channel = rig.channel_source();
        let edit = gesture.apply(&mut rig.session, &channel).unwrap();
        assert!(edit.written, "{:?}", edit.report);
        seed.reload(&mut canvas);
        for (item, rect) in was {
            let item = match &asked {
                Gesture::Rename { from, to } if item == Item::Node(from.clone()) => {
                    let renamed = Item::Node(to.clone());
                    assert!(canvas.draws(&renamed), "{renamed:?}");
                    renamed
                }
                _ => item,
            };
            if let Some(i) = doc(&canvas).graph.index_of(&item) {
                assert_eq!(doc(&canvas).rects[i].min, rect.min, "{item:?}");
            }
        }

        let undone = restore(&mut rig.session, &channel, Direction::Undo);
        assert!(matches!(undone, Restored::Landed), "{undone:?}");
        assert_eq!(rig.session.viewed().hash().map(str::to_string), hash);
    }

    #[test]
    fn unwiring_moves_no_box() {
        moves_nothing("unwire_moves_nothing", |canvas| {
            let filter = Item::Node("/filter".into());
            canvas.click(on_wire(canvas, &filter), 1.0, false);
            canvas.delete()
        });
    }

    #[test]
    fn wiring_moves_no_box() {
        moves_nothing("wire_moves_nothing", |_| {
            Some(Gesture::Wire {
                address: "/osc".into(),
                input: "freq".into(),
                from: "/clock.phase".into(),
            })
        });
    }

    #[test]
    fn feeding_an_output_pipe_moves_no_box() {
        moves_nothing("feed_moves_nothing", |_| {
            Some(Gesture::Feed {
                name: "main".into(),
                from: "/osc.audio".into(),
            })
        });
    }

    #[test]
    fn removing_a_box_moves_no_other() {
        moves_nothing("remove_moves_nothing", |canvas| {
            let osc = Item::Node("/osc".into());
            canvas.click(middle_of(canvas, &osc), 1.0, false);
            canvas.delete()
        });
    }

    #[test]
    fn a_right_click_add_puts_the_node_at_the_click_and_moves_no_box() {
        moves_nothing("add_at_click_moves_nothing", |canvas| {
            // Off every box, and between them and where the rule would put the new node.
            let at = Pos2::new(-321.5, 77.25);
            canvas.open_menu(at, 0.5);
            assert_eq!(canvas.menu, Some(Target::Nothing));
            let add = canvas.add_at(Pick::Operator("oscillator".into()), canvas.menu_at)?;
            let Gesture::Pinned { positions, .. } = &add else {
                panic!("{add:?}")
            };
            let new = positions.last().expect("the new node's position");
            assert_eq!(new.target, LayoutTarget::Node("/oscillator".into()));
            assert_eq!((new.x, new.y), (at.x, at.y));
            Some(add)
        });
    }

    #[test]
    fn button_adds_land_in_view_over_no_box_and_move_none() {
        let seed = Seed::new();
        let mut rig = seed.served("add_in_view_repeated");
        let channel = rig.channel_source();
        let mut canvas = seed.canvas();
        // Around the boxes already there, so the centre is taken from the start.
        let view = Rect::from_center_size(
            geometry::bounds(doc(&canvas).rects.iter().copied())
                .expect("boxes")
                .center(),
            Vec2::new(1600.0, 1200.0),
        );
        // The first add stores every position, so the rest are made with all of them stored.
        for _ in 0..5 {
            let was = canvas.drawn();
            let add = canvas
                .add_in_view(Pick::Operator("oscillator".into()), view, &channel)
                .expect("an edit");
            let edit = add.apply(&mut rig.session, &channel).unwrap();
            assert!(edit.written, "{:?}", edit.report);
            seed.reload(&mut canvas);
            let now = canvas.drawn();
            assert_eq!(now.len(), was.len() + 1);
            for (item, rect) in &was {
                assert!(now.contains(&(item.clone(), *rect)), "{item:?} moved");
            }
            let new = now.iter().find(|b| !was.contains(b)).expect("a new box");
            assert!(view.contains_rect(new.1), "{new:?}");
            assert_eq!(overlaps(&doc(&canvas).rects), []);
        }
    }

    #[test]
    fn the_box_a_new_subpatch_is_sized_by_is_the_one_drawn() {
        let seed = Seed::new();
        let patch = seed.path.with_file_name("other.json");
        std::fs::copy(&seed.path, &patch).unwrap();
        let mut rig = seed.served("new_subpatch_box_is_drawn");
        let channel = rig.channel_source();
        let mut canvas = seed.canvas();
        let pick = Pick::Instrument(patch.display().to_string());
        let expected = new_box(&doc(&canvas).graph, &pick, &channel);
        assert!(!expected.outputs.is_empty(), "{expected:?}");
        let add = canvas.add_at(pick, Pos2::ZERO).expect("an edit");
        let edit = add.apply(&mut rig.session, &channel).unwrap();
        assert!(edit.written, "{:?}", edit.report);
        seed.reload(&mut canvas);
        let graph = &doc(&canvas).graph;
        let drawn = &graph.boxes[graph.index_of(&expected.item).expect("it is added")];
        assert_eq!(geometry::size(drawn), geometry::size(&expected));
    }

    #[test]
    fn the_box_a_new_operator_is_sized_by_is_the_one_drawn() {
        let seed = Seed::new();
        let mut rig = seed.served("new_box_is_drawn");
        let channel = rig.channel_source();
        let mut canvas = seed.canvas();
        let every = describe_operators(&DescribeOperators::default()).unwrap();
        for type_name in (every.output.operators.unwrap().into_iter()).map(|op| op.type_name) {
            let pick = Pick::Operator(type_name.clone());
            let expected = new_box(&doc(&canvas).graph, &pick, &channel);
            let add = canvas.add_at(pick, Pos2::ZERO).expect("an edit");
            let edit = add.apply(&mut rig.session, &channel).unwrap();
            assert!(edit.written, "{:?}", edit.report);
            seed.reload(&mut canvas);
            let graph = &doc(&canvas).graph;
            let drawn = &graph.boxes[graph.index_of(&expected.item).expect("it is added")];
            assert_eq!(
                geometry::size(drawn),
                geometry::size(&expected),
                "{type_name}"
            );
        }
    }

    #[test]
    fn an_add_to_a_document_with_a_doubled_address_is_turned_away_for_that_and_leaves_nothing() {
        for second in ["node", "pipe"] {
            let (seed, mut rig) = doubled("add_doubled", second);
            let channel = rig.channel_source();
            let mut canvas = seed.canvas();
            canvas.click(
                middle_of(&canvas, &Item::Node("/filter".into())),
                1.0,
                false,
            );
            let was = canvas.drawn();
            let text = std::fs::read_to_string(&seed.path).unwrap();

            let at = Pos2::new(-321.5, 77.25);
            let pick = || Pick::Operator("oscillator".into());
            let add = canvas.add_at(pick(), at).expect("an edit");
            let result = add.apply(&mut rig.session, &channel);
            canvas.applied(&add, &result);
            let edit = result.unwrap_or_else(|refusal| panic!("{second}: {}", refusal.message));
            assert!(!edit.written, "{second}");
            let why = &edit.pre_existing[0].message;
            assert!(why.contains("duplicate node address"), "{second}: {why}");
            assert_eq!(std::fs::read_to_string(&seed.path).unwrap(), text);
            assert_eq!(canvas.selection, Some(Item::Node("/filter".into())));
            seed.reload(&mut canvas);
            assert_eq!(canvas.drawn(), was, "{second}");

            // Once the clash is gone, the same add lands where it was asked for.
            canvas.click(middle_of(&canvas, &Item::Node("/osc".into())), 1.0, false);
            let delete = canvas.pinned(canvas.delete().expect("an edit"));
            assert!(delete.apply(&mut rig.session, &channel).unwrap().written);
            seed.reload(&mut canvas);
            let add = canvas.add_at(pick(), at).expect("an edit");
            let result = add.apply(&mut rig.session, &channel);
            canvas.applied(&add, &result);
            assert!(result.unwrap().written, "{second}");
            seed.reload(&mut canvas);
            let new = Item::Node("/oscillator".into());
            assert_eq!(canvas.selection.as_ref(), Some(&new));
            let drawn = canvas.drawn();
            let rect = drawn.iter().find(|(item, _)| item == &new).unwrap().1;
            assert_eq!(rect.min, at, "{second}");
        }
    }

    #[test]
    fn removing_an_input_pipe_moves_no_box() {
        let seed = Seed::new();
        seed.rewrite(|doc| {
            doc["interface"]["inputs"] = json!({ "tone": { "type": "f32", "default": 0.5 } });
            node_of(doc, "/filter")["inputs"]["cutoff"] = json!({ "from": "/tone" });
        });
        moves_nothing_in(&seed, "remove_input_moves_nothing", |canvas| {
            let tone = Item::Input("tone".into());
            canvas.click(middle_of(canvas, &tone), 1.0, false);
            canvas.delete()
        });
    }

    #[test]
    fn removing_an_output_pipe_moves_no_box() {
        let seed = Seed::new();
        seed.rewrite(|doc| {
            // Above `main`, which the rule would move up into its place.
            doc["interface"]["outputs"]["dry"] = json!({ "from": "/osc.audio" });
        });
        moves_nothing_in(&seed, "remove_output_moves_nothing", |canvas| {
            let dry = Item::Output("dry".into());
            canvas.click(middle_of(canvas, &dry), 1.0, false);
            canvas.delete()
        });
    }

    #[test]
    fn renaming_a_node_moves_no_box() {
        moves_nothing("rename_moves_nothing", |_| {
            Some(Gesture::Rename {
                from: "/osc".into(),
                to: "/a_much_longer_name_than_any_other_box_in_the_document".into(),
            })
        });
    }

    #[test]
    fn a_renamed_node_stays_selected_when_the_rename_fixes_the_other_boxes() {
        let seed = Seed::new();
        let mut rig = seed.served("rename_keeps_selection");
        let mut canvas = seed.canvas();
        canvas.click(middle_of(&canvas, &Item::Node("/osc".into())), 1.0, false);
        let rename = canvas.pinned(Gesture::Rename {
            from: "/osc".into(),
            to: "/lead".into(),
        });
        let channel = rig.channel_source();
        let result = rename.apply(&mut rig.session, &channel);
        canvas.applied(&rename, &result);
        seed.reload(&mut canvas);
        assert_eq!(canvas.selection, Some(Item::Node("/lead".into())));
    }

    /// The seed, changed after a server opened it to hold a second box at the address `/osc`:
    /// another node, or an input pipe. No server starts on a document with errors.
    fn doubled(test: &str, second: &str) -> (Seed, Rig) {
        let seed = Seed::new();
        let mut rig = seed.served(&format!("{test}_{second}"));
        seed.rewrite(|doc| match second {
            "node" => {
                let nodes = doc["nodes"].as_array_mut().unwrap();
                nodes.push(json!({ "type": "oscillator", "address": "/osc" }));
            }
            _ => {
                doc["interface"]["inputs"] = json!({ "osc": { "type": "f32", "default": 0.5 } });
            }
        });
        let channel = rig.channel_source();
        rig.session.refresh(&channel);
        (seed, rig)
    }

    #[test]
    fn deleting_one_of_two_boxes_at_an_address_repairs_the_document() {
        for second in ["node", "pipe"] {
            let (seed, mut rig) = doubled("delete_doubled", second);
            let mut canvas = seed.canvas();
            canvas.click(middle_of(&canvas, &Item::Node("/osc".into())), 1.0, false);
            let delete = canvas.pinned(canvas.delete().expect("an edit"));
            assert!(matches!(delete, Gesture::Pinned { .. }), "{delete:?}");
            let channel = rig.channel_source();
            let edit = delete.apply(&mut rig.session, &channel);
            let edit = edit.unwrap_or_else(|refusal| panic!("{second}: {}", refusal.message));
            assert!(edit.written, "{second}: {:?}", edit.report);
        }
    }

    #[test]
    fn a_drag_gives_an_address_two_boxes_share_one_position_and_is_turned_away_for_the_clash() {
        for second in ["node", "pipe"] {
            let (seed, mut rig) = doubled("drag_doubled", second);
            let mut canvas = seed.canvas();
            let by = Vec2::new(10.0, 25.0);
            let osc = doc(&canvas).graph.index_of(&Item::Node("/osc".into()));
            let to = doc(&canvas).rects[osc.unwrap()].min + by;
            canvas.drag = Some(Drag::Move {
                boxes: vec![osc.unwrap()],
                by,
            });
            let drop = canvas.release(Pos2::ZERO).expect("a move");
            let Gesture::Move(positions) = &drop else {
                panic!("{drop:?}")
            };
            let at: Vec<_> = (positions.iter())
                .filter(|p| p.target == LayoutTarget::Node("/osc".into()))
                .map(|p| Pos2::new(p.x, p.y))
                .collect();
            assert_eq!(at, [to], "{second}");
            let channel = rig.channel_source();
            // Turned away for the error the document already has, which a move leaves in it, and
            // not for the layout.
            let edit = drop.apply(&mut rig.session, &channel).expect("it ran");
            assert!(!edit.written);
            let why = &edit.pre_existing[0].message;
            assert!(why.contains("duplicate node address"), "{second}: {why}");
        }
    }

    /// The canvas on `seed` drawn in a window: what it asked for, and the area it is drawn in.
    struct Shown {
        canvas: Canvas,
        area: Rect,
        asked: Vec<Gesture>,
    }

    impl Shown {
        fn harness<'a>(seed: &Seed, channel: &'a dyn Fn() -> Option<Channel>) -> Harness<'a, Self> {
            let shown = Self {
                canvas: seed.canvas(),
                area: Rect::NOTHING,
                asked: Vec::new(),
            };
            let mut harness = Harness::builder()
                .with_size(Vec2::new(1280.0, 800.0))
                .build_ui_state(
                    |ui, shown: &mut Self| {
                        let asked = shown.canvas.show(ui, &[], &[], channel, false);
                        shown.asked.extend(asked);
                        let layer = ui.layer_id();
                        // The row above takes drags too, to select its text; the canvas comes last.
                        shown.area = ui.ctx().viewport(|viewport| {
                            (viewport.this_pass.widgets.get_layer(layer))
                                .filter(|widget| widget.sense.senses_drag())
                                .last()
                                .expect("the canvas takes drags")
                                .rect
                        });
                    },
                    shown,
                );
            harness.run_steps(2);
            harness
        }

        /// Where `at`, in canvas units, is on screen.
        fn on_screen(&self, at: Pos2) -> Pos2 {
            let camera = self.canvas.camera.expect("a view");
            camera.to_screen(self.area.min, at)
        }

        /// The one edit asked for, which must also fix the boxes where they are drawn.
        fn pinned_edit(&self) -> &Gesture {
            match &self.asked[..] {
                [Gesture::Pinned { positions, edit }] => {
                    assert_eq!(positions.len(), doc(&self.canvas).rects.len());
                    edit
                }
                asked => panic!("not one pinned edit: {asked:?}"),
            }
        }
    }

    #[test]
    fn a_wire_dragged_on_screen_fixes_the_boxes_where_they_are_drawn() {
        let seed = Seed::new();
        let rig = seed.served("shown_wire_drag");
        let channel = rig.channel_source();
        let mut harness = Shown::harness(&seed, &channel);
        let shown = harness.state();
        let from = shown.on_screen(port(&shown.canvas, "/osc", "audio", true).1);
        let to = shown.on_screen(port(&shown.canvas, "/filter", "cutoff", false).1);

        harness.drag_at(from);
        harness.run_steps(1);
        harness.hover_at(to);
        harness.run_steps(1);
        harness.drop_at(to);
        harness.run_steps(2);

        assert_eq!(
            harness.state().pinned_edit(),
            &Gesture::Wire {
                address: "/filter".into(),
                input: "cutoff".into(),
                from: "/osc.audio".into(),
            }
        );
    }

    #[test]
    fn unwire_in_the_context_menu_fixes_the_boxes_where_they_are_drawn() {
        let seed = Seed::new();
        let mut harness = Shown::harness(&seed, &no_engine);
        let shown = harness.state();
        let wire = shown.on_screen(on_wire(&shown.canvas, &Item::Node("/filter".into())));

        harness.hover_at(wire);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos: wire,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run_steps(1);
        }
        harness.run_steps(2);
        harness.get_by_label("Unwire").click();
        harness.run_steps(2);

        assert_eq!(
            harness.state().pinned_edit(),
            &Gesture::Unwire {
                address: "/filter".into(),
                input: "audio".into(),
            }
        );
    }
}
