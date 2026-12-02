//! The playing panel: one control per interface input of the open instrument, and an on-screen
//! keyboard for its note inputs.
//!
//! The panel comes from the open instrument's surface doc when the server has one for it, and is
//! generated from the interface inputs otherwise. A surface doc that cannot be used falls back to
//! the generated panel and says why.
//!
//! Controls send live values to the running engine. They never write the instrument document. What
//! a control is set to follows what the engine did with that live value: after an edit, a control
//! keeps its setting where the engine's event says the value carried, clamped into the control's
//! range as the engine clamps it, and starts from its default where the engine replaced it with the
//! document's; opening the instrument, again or afresh, starts every control from its default. A
//! kept setting the new control cannot show as it is — its widget changed kind, or the value lies
//! outside the widget's range — is set to what the control can show and sent again, so the engine
//! plays what the panel shows.
//!
//! Edit mode arranges the panel in place ([`arrange`]) and edits each control's content in a popup
//! ([`editing`]): it sends nothing while on, and asks the editor for each write, which goes through
//! the surface verbs.
//!
//! Two races remain, both bounded by one Swap:
//!
//! - A control moved after the engine installs a Swap but before the panel takes in that Swap's
//!   `Changed` event is reset if the event lists its input: the panel cannot tell a send made after
//!   the install from one made before it. The engine kept what was sent; the panel shows the
//!   default until the control is moved again.
//! - A send queued on the engine just before an install, and not yet rendered when the install
//!   lands, is dropped with the retiring Engine, while the panel shows what was sent.

mod arrange;
mod editing;
mod model;
mod stored;
mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{Boundary, DescribeBoundary, DescribeInstrumentSurface, SurfaceView};
use reuben_api::engine::{call_tool, Channel, Event};
use reuben_api::surface::{MidiKind, MidiSource, SurfaceDoc, SurfaceKind};

use self::arrange::Arranging;
pub use self::editing::Write;
use self::editing::{Asked, Draft, EditList};
use self::model::{Control, Gesture, Kind, Panel};
pub use self::stored::{Held, LearnAt, Moved, StoredPanel};
use crate::engine::Engine;
use crate::sends::{self, Replies};
use crate::surface_edit::Action;

/// The lowest key the on-screen keyboard starts on: C3.
const DEFAULT_LOW_KEY: u8 = 48;

/// The MIDI map's routes per bound interface input, as tags: (row index, tag text), in map order.
pub type MidiTags = BTreeMap<String, Vec<(usize, String)>>;

/// `source` as a controller's own panel would print it; a pattern is shown as written.
pub fn tag(source: &MidiSource) -> String {
    let channel = &source.channel;
    match source.kind {
        MidiKind::Cc => {
            let cc = source.cc.as_ref().map(ToString::to_string);
            format!("CC{} ch{channel}", cc.unwrap_or_default())
        }
        MidiKind::Note => format!("Notes ch{channel}"),
        MidiKind::Bend => format!("Bend ch{channel}"),
        MidiKind::Pressure => format!("Pressure ch{channel}"),
        MidiKind::Program => format!("Prog ch{channel}"),
    }
}

/// What the player asked of MIDI learn from a control's menu, for the editor to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidiAsk {
    /// Arm this input, an interface input or a mixer channel slot's, to append the route learned.
    Learn(String),
    Disarm,
    /// Remove the MIDI map's row at this index.
    Unlearn(usize),
    /// Remove each of these rows, as one undo step.
    UnlearnAll(Vec<usize>),
}

/// What MIDI learn shows on a control: the input it is for, the text its tag area shows in place of
/// the tags, and whether that input is armed now rather than left a note by the last learn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Learning<'a> {
    pub bind: &'a str,
    pub text: String,
    pub armed: bool,
}

/// A panel and where it came from.
#[derive(Debug)]
struct Loaded {
    panel: Panel,
    /// Whether the panel was resolved from a surface doc; a generated panel was not.
    from_surface: bool,
    /// What edit mode edits, or why the surface doc cannot be edited here.
    list: Result<EditList, String>,
}

/// Build the panel for the instrument the server names `top`, which it has open or which the open
/// instrument plays, asking the server through `channel` for its boundary and, through
/// `describe_instrument_surface`, its surface doc.
///
/// `Err` is the instrument itself failing to load: it has no interface to build a panel from.
fn load(channel: &Channel, top: &str) -> Result<Loaded, String> {
    let args = DescribeBoundary {
        source: top.to_string(),
    };
    let answer =
        call_tool(names::DESCRIBE_BOUNDARY, &args, channel).map_err(|refusal| refusal.message)?;
    let boundary: Boundary = serde_json::from_value(answer.output)
        .map_err(|e| format!("the server's boundary could not be read: {e}"))?;

    let unusable = |why: String| {
        let mut panel = Panel::generated(&boundary);
        let file = Path::new(top).file_name().unwrap_or_default();
        let said = format!("the surface doc of {} {why}", file.to_string_lossy());
        panel
            .warnings
            .insert(0, format!("{said} — showing the generated panel instead"));
        Ok(Loaded {
            panel,
            from_surface: false,
            list: Err(format!("{said}, so it cannot be edited here")),
        })
    };
    let args = DescribeInstrumentSurface {
        source: top.to_string(),
        surface: SurfaceKind::Screen,
    };
    let view = match call_tool(names::DESCRIBE_INSTRUMENT_SURFACE, &args, channel) {
        Ok(answer) => serde_json::from_value::<SurfaceView>(answer.output),
        Err(refusal) => return unusable(format!("could not be read: {}", refusal.message)),
    };
    match view {
        Err(e) => unusable(format!("could not be read: {e}")),
        Ok(view) if !view.exists => Ok(Loaded {
            panel: Panel::generated(&boundary),
            from_surface: false,
            list: Ok(EditList::new(&view, &boundary)),
        }),
        Ok(SurfaceView { error: Some(e), .. }) => unusable(e),
        Ok(view) => {
            // The server answers for the instrument it has open, which an attached engine can
            // change between the two reads.
            let list = EditList::new(&view, &boundary);
            let instrument = view.instrument.unwrap_or_default();
            if instrument != boundary.instrument {
                return unusable(format!(
                    "is for instrument `{instrument}`, not `{}`",
                    boundary.instrument
                ));
            }
            let doc = SurfaceDoc {
                instrument,
                cols: view.cols,
                controls: view.controls.into_iter().map(|c| c.control).collect(),
            };
            Ok(Loaded {
                panel: Panel::from_surface(&doc, &boundary),
                from_surface: true,
                list: Ok(list),
            })
        }
    }
}

/// What one control is currently set to. Lives in the window only: the engine is told each change
/// and the document is never written.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Setting {
    Value(f64),
    On(bool),
    Choice(usize),
    /// The key held on a keyboard, if any.
    Key(Option<u8>),
}

impl Setting {
    fn at_rest(control: &Control) -> Self {
        match &control.kind {
            Kind::Value { rest, .. } => Self::Value(*rest),
            Kind::Toggle { rest } => Self::On(*rest),
            Kind::NoteToggle { .. } | Kind::ChordButton { .. } => Self::On(false),
            Kind::Choice { rest, .. } => Self::Choice(*rest),
            Kind::Keyboard => Self::Key(None),
        }
    }
}

/// `setting` as `control` shows it, and whether that is the setting unchanged; `None` when the
/// control has no way to show it.
fn fit(setting: Setting, control: &Control) -> Option<(Setting, bool)> {
    match (setting, &control.kind) {
        (
            Setting::Value(v),
            Kind::Value {
                min, max, integer, ..
            },
        ) => {
            let shown = model::clamp(v, *min, *max);
            let shown = if *integer { shown.round() } else { shown };
            Some((Setting::Value(shown), shown == v))
        }
        (Setting::On(on), Kind::Toggle { .. })
        | (Setting::On(on), Kind::NoteToggle { .. })
        | (Setting::On(on), Kind::ChordButton { .. }) => Some((Setting::On(on), true)),
        (Setting::Choice(i), Kind::Choice { variants, .. }) if i < variants.len() => {
            Some((Setting::Choice(i), true))
        }
        (Setting::Key(key), Kind::Keyboard) => Some((Setting::Key(key), true)),
        _ => None,
    }
}

/// Owe control `at` a re-send, once.
fn owe(resend: &mut Vec<usize>, at: usize) {
    if !resend.contains(&at) {
        resend.push(at);
    }
}

/// The gesture that sets a control to `setting`, for one a reload sends again; `None` for a
/// setting no single gesture restores.
fn gesture(setting: Setting) -> Option<Gesture> {
    match setting {
        Setting::Value(v) => Some(Gesture::Set(v)),
        Setting::On(on) => Some(Gesture::Switch(on)),
        Setting::Choice(i) => Some(Gesture::Pick(i)),
        Setting::Key(_) => None,
    }
}

/// The controls panel of the open instrument, with what each control is set to.
pub struct Controls {
    loaded: Option<Result<Loaded, String>>,
    settings: Vec<Setting>,
    low_key: u8,
    /// Why the last send failed, until one succeeds.
    send_error: Option<String>,
    replies: Replies,
    /// Which settings the engine has replaced since the panel was built.
    replaced: Replaced,
    /// Controls whose setting a reload changed while the engine kept its own value: sent at the
    /// next draw with an engine to send to.
    resend: Vec<usize>,
    /// The surface doc changed under the panel, so what it was built from is out of date.
    stale: bool,
    /// Edit mode is on: the panel edits its surface doc, and sends nothing.
    editing: bool,
    /// What each control's fields hold in edit mode, one per control of the list.
    drafts: Vec<Draft>,
    /// The control edit mode's grid holds, and the popup it has open.
    arranging: Arranging,
    /// Why the last edit asked in edit mode was not made, and the control it was of, until the
    /// next edit.
    refused: Option<(Option<usize>, String)>,
    /// The last edit created the surface doc, which records no undo step.
    created: bool,
    /// The write edit mode asked for this frame, for the editor to make.
    asked: Option<Write>,
    midi_ask: Option<MidiAsk>,
}

/// The live values the engine replaced with the document's since the panel was built, as its
/// events said, less those a control has sent again since.
#[derive(Debug, Default)]
struct Replaced {
    /// An event replaced every live value, or could not say which it replaced.
    all: bool,
    /// Interface input addresses an event replaced.
    some: BTreeSet<String>,
    /// Addresses a control sent to after the latest event that replaced them.
    sent_since: BTreeSet<String>,
}

impl Replaced {
    fn every(&mut self) {
        self.all = true;
        self.sent_since.clear();
    }

    fn these(&mut self, addresses: &[String]) {
        for address in addresses {
            self.sent_since.remove(address);
            self.some.insert(address.clone());
        }
    }

    fn sent(&mut self, address: &str) {
        self.sent_since.insert(address.to_string());
    }

    fn covers(&self, address: &str) -> bool {
        (self.all || self.some.contains(address)) && !self.sent_since.contains(address)
    }
}

impl Controls {
    /// The panel for the open instrument the server names `top`, read through `channel`; no panel
    /// when no instrument is open or no engine is running.
    pub fn open(top: Option<&str>, channel: &dyn Fn() -> Option<Channel>) -> Self {
        let loaded = top.and_then(|top| channel().map(|channel| load(&channel, top)));
        let settings = match &loaded {
            Some(Ok(loaded)) => loaded.panel.controls.iter().map(Setting::at_rest).collect(),
            _ => Vec::new(),
        };
        Self {
            loaded,
            settings,
            low_key: DEFAULT_LOW_KEY,
            send_error: None,
            replies: Replies::default(),
            replaced: Replaced::default(),
            resend: Vec::new(),
            stale: false,
            editing: false,
            drafts: Vec::new(),
            arranging: Arranging::default(),
            refused: None,
            created: false,
            asked: None,
            midi_ask: None,
        }
        .drafted()
    }

    /// `self` with a draft for each control of its list, as the doc holds it.
    fn drafted(mut self) -> Self {
        self.drafts = match &self.loaded {
            Some(Ok(Loaded { list: Ok(list), .. })) => (list.cells.iter())
                .map(|cell| Draft::of(&cell.control))
                .collect(),
            _ => Vec::new(),
        };
        self
    }

    /// Take in one of the engine's events about `top`, the open instrument: which live values a
    /// change replaced, or that opening it again replaced them all.
    pub fn hear(&mut self, event: &Event, top: &str) {
        match event {
            Event::Changed {
                reset: Some(reset), ..
            } => self.replaced.these(reset),
            Event::Changed { reset: None, .. } => self.replaced.every(),
            Event::Opened { name, .. } if name == top => self.replaced.every(),
            Event::SurfaceChanged {
                surface: SurfaceKind::Screen,
                ..
            } => self.stale = true,
            _ => {}
        }
    }

    /// Whether a surface doc change was [`hear`](Self::hear)d since the last call, which means the
    /// panel is to be [`reload`](Self::reload)ed.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }

    /// [`open`](Self::open) again after the engine swapped: each control keeps what it was set to
    /// where the engine kept the live value of the interface input it drives, as [`hear`]d, and a
    /// control of the old panel drove that input with the same kind of widget.
    ///
    /// [`hear`]: Self::hear
    pub fn reload(&mut self, top: Option<&str>, channel: &dyn Fn() -> Option<Channel>) {
        self.replace_keeping_settings(Self::open(top, channel));
    }

    /// Become `fresh`, carrying over each setting [`reload`](Self::reload) keeps.
    fn replace_keeping_settings(&mut self, mut fresh: Self) {
        let replaced = std::mem::take(&mut self.replaced);
        if let (Some(Ok(old)), Some(Ok(new))) = (&self.loaded, &fresh.loaded) {
            let mut taken = vec![false; old.panel.controls.len()];
            for (at, control) in new.panel.controls.iter().enumerate() {
                if replaced.covers(&control.address()) {
                    continue;
                }
                let kept = (old.panel.controls.iter().enumerate())
                    .find(|(was_at, was)| !taken[*was_at] && was.bind == control.bind);
                let Some((was_at, _)) = kept else {
                    continue;
                };
                taken[was_at] = true;
                // A re-send an earlier reload owed and no draw has made yet is still owed.
                if self.resend.contains(&was_at) {
                    fresh.resend.push(at);
                }
                match fit(self.settings[was_at], control) {
                    Some((setting, true)) => fresh.settings[at] = setting,
                    Some((setting, false)) => {
                        fresh.settings[at] = setting;
                        owe(&mut fresh.resend, at);
                    }
                    // The engine kept a value the new widget cannot show: send it the default
                    // the control now shows.
                    None => owe(&mut fresh.resend, at),
                }
            }
        }
        fresh.low_key = self.low_key;
        fresh.send_error = self.send_error.take();
        fresh.replies = std::mem::take(&mut self.replies);
        // A field being typed into keeps what is typed while its control is unchanged.
        if let (Some(Ok(Loaded { list: Ok(old), .. })), Some(Ok(Loaded { list: Ok(new), .. }))) =
            (&self.loaded, &fresh.loaded)
        {
            for (at, cell) in new.cells.iter().enumerate() {
                let kept = old.cells.get(at).filter(|was| was.control == cell.control);
                if let (Some(_), Some(draft)) = (kept, self.drafts.get(at)) {
                    fresh.drafts[at] = draft.clone();
                }
            }
        }
        fresh.editing = self.editing;
        let cells = match &fresh.loaded {
            Some(Ok(Loaded { list: Ok(list), .. })) => list.cells.as_slice(),
            _ => &[],
        };
        fresh.arranging = std::mem::take(&mut self.arranging).reread(cells);
        fresh.refused = self.refused.take();
        fresh.created = self.created;
        *self = fresh;
    }

    /// The interface input each control of the panel drives, in the panel's order.
    #[cfg(test)]
    pub fn binds(&self) -> Vec<&str> {
        match &self.loaded {
            Some(Ok(loaded)) => (loaded.panel.controls.iter())
                .map(|c| c.bind.as_str())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// What the control driving `bind` is set to, when it is set to a value.
    #[cfg(test)]
    pub fn value(&self, bind: &str) -> Option<f64> {
        let Some(Ok(loaded)) = &self.loaded else {
            return None;
        };
        let at = (loaded.panel.controls.iter()).position(|c| c.bind == bind)?;
        match self.settings.get(at)? {
            Setting::Value(value) => Some(*value),
            _ => None,
        }
    }

    /// Draw the panel along the bottom of `ui`, with `beside` down its right edge, and send what
    /// the player did to `engine`. In play mode each control shows its tags from `midi`, or what
    /// `learning` says in their place. Draws nothing when no instrument is open, and returns
    /// whether it drew.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        engine: &Engine,
        midi: &MidiTags,
        learning: Option<Learning>,
        beside: impl FnOnce(&mut egui::Ui),
    ) -> bool {
        self.heard();
        let Some(loaded) = &self.loaded else {
            return false;
        };
        let live = engine.live();
        egui::Panel::bottom("controls")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| {
                // First, so the controls take what is left of the panel's width.
                egui::Panel::right("beside_controls")
                    .resizable(false)
                    .show(ui, beside);
                let loaded = match loaded {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            format!("No controls: the instrument did not load. {e}"),
                        );
                        return;
                    }
                };
                let editable = loaded.list.as_ref().map(|_| ()).map_err(String::as_str);
                let was_editing = self.editing;
                self.editing &= editable.is_ok();
                view::header(
                    ui,
                    loaded.from_surface,
                    live.is_some(),
                    &mut self.editing,
                    editable,
                );
                if was_editing && !self.editing {
                    // A field focused as edit mode goes never loses focus, so commits nothing:
                    // what was typed in it is dropped, not kept for the next time.
                    if let Ok(list) = &loaded.list {
                        self.drafts = (list.cells.iter())
                            .map(|cell| Draft::of(&cell.control))
                            .collect();
                    }
                    self.arranging = Arranging::default();
                    (self.refused, self.created) = (None, false);
                }
                if let (true, Ok(list)) = (self.editing, &loaded.list) {
                    // Nothing is sent while editing: a re-send owed stays owed until playing again.
                    let mut asked = None;
                    ui.horizontal(|ui| {
                        asked = editing::add(ui, &list.unbound).map(Asked::Edit);
                        let stepped = editing::width(ui, list.surface().grid_cols());
                        asked = asked.take().or(stepped.map(Asked::Edit));
                        ui.weak(
                            "Drag a control to place it, its corner to resize it; right-click it \
                             for its options.",
                        );
                    });
                    if !list.doc.exists {
                        ui.weak(
                            "The panel is generated. The first edit writes it as a surface doc, \
                             which cannot be undone.",
                        );
                    }
                    if self.created {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "The surface doc was just created. Its creation cannot be undone: Undo \
                             steps back through the edits made before it.",
                        );
                    }
                    let popup = self.arranging.popup();
                    if let Some((row, why)) = &self.refused {
                        // The popup of the control it was of says it there.
                        if popup.is_none() || *row != popup {
                            ui.colored_label(ui.visuals().error_fg_color, why);
                        }
                    }
                    let arranged = model::arranged(list.surface(), list.boundary());
                    let played = (&loaded.panel, self.settings.as_slice(), self.low_key);
                    let on_grid = egui::ScrollArea::both()
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            let removed = editing::skipped(ui, &arranged);
                            let placed =
                                arrange::grid(ui, list, &arranged, played, &mut self.arranging);
                            removed.or(placed)
                        })
                        .inner;
                    let in_popup = arrange::popup(
                        ui.ctx(),
                        list,
                        &mut self.drafts,
                        &mut self.arranging,
                        self.refused.as_ref(),
                    );
                    // A field of the popup commits as it loses focus, which the click that asked
                    // for another edit this frame takes from it: the commit is made, and that
                    // click is not, since one write a frame is all the editor makes.
                    let asked = in_popup.or(asked).or(on_grid);
                    if let Some(Asked::Edit(Action::Remove(_))) = &asked {
                        // The controls after the one taken out shift up under the popup, so it
                        // closes, dropping what was typed in it as closing it always does.
                        let open = self.arranging.popup();
                        if let (Some(cell), Some(draft)) = (
                            open.and_then(|at| list.cells.get(at)),
                            open.and_then(|at| self.drafts.get_mut(at)),
                        ) {
                            *draft = Draft::of(&cell.control);
                        }
                        self.arranging.close_popup();
                    }
                    match asked {
                        Some(Asked::Edit(action)) => {
                            let row = action.row();
                            match list.write(action) {
                                Ok(write) => self.asked = Some(write),
                                Err(why) => self.refused = Some((row, why)),
                            }
                        }
                        Some(Asked::Refuse(row, why)) => self.refused = Some((row, why)),
                        None => {}
                    }
                    return;
                }
                if let Some(e) = &self.send_error {
                    ui.colored_label(ui.visuals().error_fg_color, format!("send failed: {e}"));
                }
                let (messages, midi_ask) = egui::ScrollArea::both()
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        view::warnings(ui, &loaded.panel.warnings);
                        ui.add_enabled_ui(live.is_some(), |ui| {
                            let (settings, low_key) = (&mut self.settings, &mut self.low_key);
                            let learning = learning.as_ref();
                            view::panel(ui, &loaded.panel, settings, low_key, midi, learning)
                        })
                        .inner
                    })
                    .inner;
                self.midi_ask = midi_ask;
                if let Some(live) = &live {
                    let mut messages = messages;
                    for at in std::mem::take(&mut self.resend) {
                        let resent = (loaded.panel.controls.get(at))
                            .zip(self.settings.get(at))
                            .and_then(|(control, setting)| control.message(gesture(*setting)?));
                        messages.extend(resent);
                    }
                    for message in &messages {
                        self.replaced.sent(&message.address);
                    }
                    live.send(messages, &self.replies);
                }
            });
        // A send made now is answered here; one queued for an attached engine on a later frame.
        self.heard();
        true
    }

    /// The write edit mode asked for since the last call, for the editor to make.
    pub fn take_asked(&mut self) -> Option<Write> {
        self.asked.take()
    }

    /// Ask for a control bound to `bind`, an input of the open instrument, appended to its surface
    /// doc with the widget edit mode's add gives it, for the editor to make as it makes edit mode's
    /// writes. `Err` says why none is asked for.
    pub fn add(&mut self, bind: &str) -> Result<(), String> {
        let list = match &self.loaded {
            Some(Ok(Loaded { list: Ok(list), .. })) => list,
            Some(Ok(Loaded { list: Err(why), .. }) | Err(why)) => return Err(why.clone()),
            None => return Err("no controls panel is open to add a control to".to_string()),
        };
        if list.cells.iter().any(|cell| cell.control.bind == bind) {
            return Err(format!(
                "`{bind}` already has a control on the controls panel"
            ));
        }
        let control = (list.unbound.iter())
            .find(|control| control.bind == bind)
            .ok_or_else(|| {
                format!("`{bind}` is no input of the open instrument a control drives")
            })?;
        self.asked = Some(list.write(Action::Set {
            index: None,
            control: Box::new(control.clone()),
        })?);
        Ok(())
    }

    /// What a control's menu asked of MIDI learn since the last call, for the editor to make.
    pub fn take_midi_ask(&mut self) -> Option<MidiAsk> {
        self.midi_ask.take()
    }

    /// Whether the surface doc of the open instrument the server names `top` exists now, read
    /// afresh; `None` when that cannot be read.
    ///
    /// The doc's creation writes its first control unguarded, there being no hash to guard it
    /// with, so a doc that appeared since the panel was read would have the generated panel
    /// appended to it.
    pub fn doc_exists(top: &str, channel: &dyn Fn() -> Option<Channel>) -> Option<bool> {
        let args = DescribeInstrumentSurface {
            source: top.to_string(),
            surface: SurfaceKind::Screen,
        };
        let answer = call_tool(names::DESCRIBE_INSTRUMENT_SURFACE, &args, &channel()?).ok()?;
        let view: SurfaceView = serde_json::from_value(answer.output).ok()?;
        Some(view.exists)
    }

    /// Take in that `write` was made, whether any of it was `written`, and `why` the last of it
    /// was not: said, until the next edit, beside the control it was of. The session's feedback
    /// says it too.
    pub fn answered(&mut self, write: &Write, written: bool, why: Option<String>) {
        self.created = written && matches!(write, Write::Create { .. });
        self.refused = why.map(|why| (write.row(), why));
    }

    #[cfg(test)]
    pub fn editing(&self) -> bool {
        self.editing
    }

    /// The doc's controls' `at`, in doc order, as placing the held control where the pointer aims
    /// it would leave them; `None` while no place is previewed, `Err` for one the verb refuses.
    #[cfg(test)]
    pub fn previewed(&self) -> Option<Result<Vec<Option<[usize; 2]>>, String>> {
        let preview = self.arranging.preview()?.as_ref();
        Some(
            preview
                .map(|placed| placed.doc.controls.iter().map(|c| c.at).collect())
                .map_err(String::clone),
        )
    }

    /// Whether a control's popup is open.
    #[cfg(test)]
    pub fn popup_open(&self) -> bool {
        self.arranging.popup().is_some()
    }

    fn heard(&mut self) {
        if let Some(result) = self.replies.latest() {
            self.send_error = sends::failure(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;
    use std::path::PathBuf;
    use std::time::Duration;

    use reuben_api::authoring::describe_boundary;
    use reuben_api::render::Arg;
    use reuben_api::FsResolver;
    use reuben_native::engine::{EngineConfig, Instrument};
    use reuben_native::osc;
    use reuben_native::test_support::{start_headless, within};

    use super::model::Gesture;
    use super::*;
    use reuben_api::engine::{ControlSendMessage, MAX_SEND_BATCH};

    use crate::sends::{send, Reply};

    fn queued() -> Reply {
        Ok(reuben_api::engine::SendOutcome::Queued)
    }

    const HANG_SECS: u64 = 20;

    #[test]
    fn tags_read_like_hardware() {
        use reuben_api::surface::{MidiKind, MidiSource, NumberPattern};
        let source = |kind, channel, cc: Option<NumberPattern>| MidiSource { kind, channel, cc };
        let n = NumberPattern::Number;
        assert_eq!(tag(&source(MidiKind::Cc, n(1), Some(n(74)))), "CC74 ch1");
        assert_eq!(tag(&source(MidiKind::Note, n(1), None)), "Notes ch1");
        assert_eq!(tag(&source(MidiKind::Bend, n(2), None)), "Bend ch2");
        assert_eq!(tag(&source(MidiKind::Pressure, n(1), None)), "Pressure ch1");
        assert_eq!(tag(&source(MidiKind::Program, n(1), None)), "Prog ch1");
        let pattern = |text: &str| NumberPattern::Pattern(text.to_string());
        assert_eq!(
            tag(&source(MidiKind::Cc, pattern("*"), Some(pattern("70-79")))),
            "CC70-79 ch*"
        );
    }

    fn repo() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "reuben_editor_controls_{test}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("instruments")).expect("an instruments dir");
        std::fs::create_dir_all(dir.join("surfaces")).expect("a surfaces dir");
        dir
    }

    /// An instrument whose two interface inputs each feed an `osc_out` node, so a live value that
    /// reached the render side comes back out on OSC-out under that node's address.
    const PROBE: &str = r#"{"format_version":3,"instrument":"probe",
        "interface":{"inputs":{"level":{"type":"f32","default":0.2,"min":0.0,"max":1.0},
                               "notes":{"type":"note"}},
                     "outputs":{"out":{"from":"/osc.audio"}}},
        "nodes":[{"type":"oscillator","address":"/osc"},
                 {"type":"osc_out","address":"/level_echo","inputs":{"in":{"from":"/level"}}},
                 {"type":"osc_out","address":"/note_echo","inputs":{"in":{"from":"/notes"}}}]}"#;

    fn headless(instrument: &Path, osc_out: Option<String>) -> Engine {
        Engine::start_with(
            EngineConfig {
                osc_in: None,
                osc_out,
                engine_addr: None,
                ..EngineConfig::new(Instrument::Path(instrument.to_path_buf()))
            },
            start_headless,
        )
    }

    /// The panel `instrument` has on an engine started on it, and that engine.
    fn served(instrument: &Path, osc_out: Option<String>) -> (Result<Loaded, String>, Engine) {
        let engine = headless(instrument, osc_out);
        let channel = (engine.channel())
            .unwrap_or_else(|| panic!("{}: {:?}", instrument.display(), engine.report()));
        (load(&channel, &instrument.display().to_string()), engine)
    }

    fn control<'a>(panel: &'a Panel, bind: &str) -> &'a Control {
        panel
            .controls
            .iter()
            .find(|c| c.bind == bind)
            .unwrap_or_else(|| panic!("a control bound to `{bind}`"))
    }

    /// Wait for each of `expected`, in order, among the OSC-out messages for `address`. Anything
    /// else on that address is passed over: an input echoes the value it rests at when the engine
    /// starts, ahead of anything sent to it.
    fn await_echoes(sink: &UdpSocket, address: &str, expected: &[Vec<Arg>]) {
        let mut expected = expected.iter().peekable();
        let mut buf = [0u8; 1024];
        while expected.peek().is_some() {
            let n = sink
                .recv(&mut buf)
                .unwrap_or_else(|e| panic!("no echo of {:?} on {address}: {e}", expected.peek()));
            for message in osc::decode(&buf[..n]).expect("decode") {
                if message.address == address && expected.peek() == Some(&&message.args) {
                    expected.next();
                }
            }
        }
    }

    #[test]
    fn a_control_move_and_a_keyboard_note_reach_the_render_side() {
        let dir = scratch("round_trip");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");

        within(HANG_SECS, move || {
            let sink = UdpSocket::bind("127.0.0.1:0").expect("an OSC-out sink");
            sink.set_read_timeout(Some(Duration::from_secs(5)))
                .expect("a read timeout");
            let target = sink.local_addr().expect("bound").to_string();
            let (loaded, mut engine) = served(&instrument, Some(target));
            let loaded = loaded.expect("the probe loads");
            assert!(!loaded.from_surface);
            assert_eq!(loaded.panel.warnings, Vec::<String>::new());
            let channel = engine.channel().expect("the engine is running");

            let fader = control(&loaded.panel, "level");
            assert_eq!(
                send(&channel, vec![fader.message(Gesture::Set(0.75)).unwrap()]),
                queued()
            );
            await_echoes(&sink, "/level_echo", &[vec![Arg::F32(0.75)]]);

            let keyboard = control(&loaded.panel, "notes");
            for down in [true, false] {
                let key = Gesture::Key { midi: 64, down };
                assert_eq!(
                    send(&channel, vec![keyboard.message(key).unwrap()]),
                    queued()
                );
            }
            await_echoes(
                &sink,
                "/note_echo",
                &[
                    vec![Arg::F32(64.0), Arg::F32(1.0)],
                    vec![Arg::F32(64.0), Arg::F32(0.0)],
                ],
            );

            // A chord button's pitch is a scale degree, and has to arrive as one.
            let chord = Control {
                kind: Kind::ChordButton { degree: 4 },
                ..keyboard.clone()
            };
            for on in [true, false] {
                let press = Gesture::Switch(on);
                assert_eq!(
                    send(&channel, vec![chord.message(press).unwrap()]),
                    queued()
                );
            }
            await_echoes(
                &sink,
                "/note_echo",
                &[
                    vec![Arg::I32(4), Arg::F32(1.0)],
                    vec![Arg::I32(4), Arg::F32(0.0)],
                ],
            );
            engine.shutdown();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The gesture that sets a control to where it already rests, plus the release of anything it
    /// could be holding: every message a control can send, without changing what the engine plays.
    fn rest_gestures(control: &Control) -> Vec<Gesture> {
        match Setting::at_rest(control) {
            Setting::Value(value) => vec![Gesture::Set(value)],
            Setting::On(on) => vec![Gesture::Switch(on)],
            Setting::Choice(index) => vec![Gesture::Pick(index)],
            Setting::Key(_) => vec![Gesture::Key {
                midi: 60,
                down: false,
            }],
        }
    }

    #[test]
    fn every_library_instrument_gets_a_panel_whose_controls_send() {
        let library = repo().join("instruments");
        let mut instruments: Vec<PathBuf> = std::fs::read_dir(&library)
            .expect("the instrument library")
            .map(|entry| entry.expect("a directory entry").path())
            .filter(|path| path.extension().is_some_and(|e| e == "json"))
            .collect();
        instruments.sort();
        assert!(instruments.len() >= 9, "{instruments:?}");

        for instrument in instruments {
            let name = instrument
                .file_stem()
                .expect("a file name")
                .to_string_lossy()
                .into_owned();
            // Every message the panel can send, sent to the engine it was read from.
            let loaded = within(HANG_SECS, {
                let (instrument, name) = (instrument.clone(), name.clone());
                move || {
                    let (loaded, mut engine) = served(&instrument, None);
                    let messages: Vec<ControlSendMessage> = (loaded.iter())
                        .flat_map(|loaded| &loaded.panel.controls)
                        .flat_map(|control| {
                            rest_gestures(control)
                                .into_iter()
                                .map(|gesture| control.message(gesture).expect("a message"))
                        })
                        .collect();
                    if !messages.is_empty() {
                        let channel = engine.channel().expect("the engine is running");
                        assert_eq!(send(&channel, messages), queued(), "{name}");
                    }
                    engine.shutdown();
                    loaded
                }
            });
            let loaded = loaded.unwrap_or_else(|e| panic!("{name}: {e}"));
            let surface = repo().join("surfaces").join(format!("{name}.json"));
            assert_eq!(
                loaded.from_surface,
                surface.is_file(),
                "{name}: a panel comes from the surface doc exactly when there is one"
            );
            let described = describe_boundary(
                &DescribeBoundary {
                    source: instrument.display().to_string(),
                },
                &FsResolver::for_document(&instrument.display().to_string()).stat_only(),
            )
            .expect("the boundary")
            .output;
            // A surface doc curates, so nothing in it may go unresolved; a generated panel says
            // which inputs it left out, and in the library those are the audio inputs and the
            // `str` inputs (pattern text), which have no control.
            let left_out = described
                .inputs
                .iter()
                .filter(|port| {
                    (port.channel.is_some() || port.kind == "string") && !loaded.from_surface
                })
                .count();
            assert_eq!(
                loaded.panel.warnings.len(),
                left_out,
                "{name}: {:?}",
                loaded.panel.warnings
            );
            let playable = described
                .inputs
                .iter()
                .filter(|port| port.channel.is_none() && port.kind != "string")
                .count();
            assert_eq!(
                loaded.panel.controls.is_empty(),
                playable == 0,
                "{name}: controls exactly when there is an input to play"
            );
            for control in &loaded.panel.controls {
                assert!(
                    described.inputs.iter().any(|p| p.name == control.bind),
                    "{name}: `{}` is an interface input",
                    control.bind
                );
            }
            let controls = &loaded.panel.controls;
            for (index, control) in controls.iter().enumerate() {
                assert!(
                    control.cells.fits(loaded.panel.cols),
                    "{name}: `{}` lies on the grid",
                    control.label
                );
                if let Some(other) = controls[..index]
                    .iter()
                    .find(|other| other.cells.overlaps(&control.cells))
                {
                    panic!("{name}: `{}` overlaps `{}`", control.label, other.label);
                }
            }
        }
    }

    /// The panel of the library instrument `name`, as the server it is open on has it.
    fn library_panel(name: &str) -> Loaded {
        let instrument = repo().join("instruments").join(format!("{name}.json"));
        within(HANG_SECS, move || {
            let (loaded, mut engine) = served(&instrument, None);
            engine.shutdown();
            loaded.expect("loads")
        })
    }

    #[test]
    fn the_library_surfaces_resolve_to_the_widgets_they_name() {
        let chord = library_panel("chord-player");
        let degrees: Vec<i32> = chord
            .panel
            .controls
            .iter()
            .filter_map(|c| match c.kind {
                Kind::ChordButton { degree } => Some(degree),
                _ => None,
            })
            .collect();
        assert_eq!(degrees, (0..7).collect::<Vec<i32>>());

        let groovebox = library_panel("groovebox");
        let steps = groovebox
            .panel
            .controls
            .iter()
            .filter(|c| matches!(c.kind, Kind::Toggle { .. }))
            .count();
        assert_eq!(steps, 48);
        let lanes = (0..groovebox.panel.rows()).filter(|&row| {
            let on_row = groovebox
                .panel
                .controls
                .iter()
                .filter(|c| c.cells.row == row);
            on_row
                .filter(|c| matches!(c.kind, Kind::Toggle { .. }))
                .count()
                == 16
        });
        assert_eq!(lanes.count(), 3, "each lane reads as one row");

        let generated = library_panel("mic-space");
        assert!(!generated.from_surface);
        assert_eq!(generated.panel.controls, Vec::new());
    }

    #[test]
    fn the_controls_panel_reads_its_surface_from_the_server() {
        let dir = scratch("from_server");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");
        std::fs::write(
            dir.join("surfaces/probe.json"),
            r#"{"surface_version":1,"instrument":"probe",
                "controls":[{"bind":"level","label":"Loudness","widget":"radial"}]}"#,
        )
        .expect("a surface doc");
        within(HANG_SECS, move || {
            let engine = headless(&instrument, None);
            let top = instrument.display().to_string();
            let controls = Controls::open(Some(&top), &|| engine.channel());
            let Some(Ok(loaded)) = &controls.loaded else {
                panic!("no panel: {:?}", controls.loaded)
            };
            assert!(loaded.from_surface);
            assert_eq!(loaded.panel.warnings, Vec::<String>::new());
            assert_eq!(controls.binds(), ["level"]);
            assert_eq!(loaded.panel.controls[0].label, "Loudness");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_surface_doc_is_reported_and_the_default_panel_shown() {
        let dir = scratch("fallback");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");
        let surface = dir.join("surfaces/probe.json");
        within(HANG_SECS, move || {
            let mut engine = headless(&instrument, None);
            let channel = engine.channel().expect("the engine is running");
            let top = instrument.display().to_string();
            for (text, why) in [
                ("{ not json", "is not a surface doc"),
                (
                    r#"{"surface_version":2,"instrument":"probe","controls":[]}"#,
                    "surface_version 2",
                ),
            ] {
                std::fs::write(&surface, text).expect("a broken surface doc");
                let loaded = load(&channel, &top).expect("the instrument still loads");
                assert!(!loaded.from_surface);
                assert_eq!(loaded.panel.controls.len(), 2, "the generated panel");
                assert_eq!(
                    loaded.panel.warnings.len(),
                    1,
                    "{:?}",
                    loaded.panel.warnings
                );
                let warning = &loaded.panel.warnings[0];
                assert!(warning.contains(why), "{warning}");
                assert!(warning.contains("probe.json"), "{warning}");
                assert!(warning.contains("generated panel"), "{warning}");
            }
            engine.shutdown();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The server reads surface docs of the open instrument and those it plays only: asked for
    /// another's, it refuses and the panel is the generated one.
    #[test]
    fn a_surface_doc_for_another_instrument_is_not_used() {
        let dir = scratch("other_surface");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");
        std::fs::write(
            dir.join("surfaces/probe.json"),
            r#"{"surface_version":1,"instrument":"probe",
                "controls":[{"bind":"level","label":"Loudness"}]}"#,
        )
        .expect("a surface doc");
        let other = dir.join("instruments/other.json");
        std::fs::write(&other, PROBE.replace(r#""probe""#, r#""other""#)).expect("another");
        within(HANG_SECS, move || {
            let mut engine = headless(&instrument, None);
            let channel = engine.channel().expect("the engine is running");
            let loaded = load(&channel, &other.display().to_string()).expect("it loads");
            assert!(!loaded.from_surface);
            assert_eq!(loaded.panel.controls.len(), 2, "the generated panel");
            let warning = &loaded.panel.warnings[0];
            assert!(warning.contains("the instruments it plays"), "{warning}");
            assert!(warning.contains("generated panel"), "{warning}");
            engine.shutdown();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_instrument_that_does_not_load_has_no_panel() {
        let dir = scratch("unloadable");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");
        let broken = dir.join("instruments/broken.json");
        std::fs::write(&broken, r#"{"format_version":3,"nodes":[{"#).expect("a broken doc");
        let missing = dir.join("instruments/missing.json");
        within(HANG_SECS, move || {
            let mut engine = headless(&instrument, None);
            let channel = engine.channel().expect("the engine is running");
            let name = |path: &Path| path.display().to_string();
            assert!(load(&channel, &name(&broken)).is_err());
            assert!(load(&channel, &name(&missing)).is_err());

            let controls = Controls::open(Some(&name(&broken)), &|| engine.channel());
            assert!(matches!(controls.loaded, Some(Err(_))));
            assert!(Controls::open(None, &|| engine.channel()).loaded.is_none());
            let no_engine = Controls::open(Some(&name(&instrument)), &|| None);
            assert!(no_engine.loaded.is_none(), "no engine, no panel");
            engine.shutdown();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_batch_longer_than_the_engine_takes_at_once_is_sent_in_pieces() {
        let dir = scratch("long_batch");
        let instrument = dir.join("instruments/probe.json");
        std::fs::write(&instrument, PROBE).expect("the probe instrument");
        within(HANG_SECS, move || {
            let (loaded, mut engine) = served(&instrument, None);
            let loaded = loaded.expect("loads");
            let fader = control(&loaded.panel, "level");
            let messages = vec![fader.message(Gesture::Set(0.5)).unwrap(); MAX_SEND_BATCH + 1];
            assert_eq!(
                send(&engine.channel().expect("running"), messages),
                queued()
            );
            engine.shutdown();
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod reload_tests {
    use super::model::{Control, Kind, Panel, Shape};
    use super::*;
    use reuben_api::surface::Cells;

    fn value(bind: &str, rest: f64, max: f64) -> Control {
        Control {
            bind: bind.to_string(),
            label: bind.to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind: Kind::Value {
                shape: Shape::Fader,
                min: Some(0.0),
                max: Some(max),
                rest,
                integer: false,
                exponential: false,
                unit: String::new(),
            },
        }
    }

    fn panel(controls: Vec<Control>) -> Controls {
        let settings = controls.iter().map(Setting::at_rest).collect();
        Controls {
            loaded: Some(Ok(Loaded {
                panel: Panel {
                    controls,
                    cols: 1,
                    warnings: Vec::new(),
                },
                from_surface: false,
                list: Err("not read".to_string()),
            })),
            settings,
            low_key: DEFAULT_LOW_KEY,
            send_error: None,
            replies: Replies::default(),
            replaced: Replaced::default(),
            resend: Vec::new(),
            stale: false,
            editing: false,
            drafts: Vec::new(),
            arranging: Arranging::default(),
            refused: None,
            created: false,
            asked: None,
            midi_ask: None,
        }
    }

    fn changed(reset: Option<&[&str]>) -> Event {
        Event::Changed {
            hash: "h".to_string(),
            by: reuben_api::engine::ChangedBy::Client,
            reset: reset.map(|r| r.iter().map(|a| a.to_string()).collect()),
        }
    }

    fn moved(binds: &[&str]) -> Controls {
        let mut controls = panel(binds.iter().map(|b| value(b, 0.3, 1.0)).collect());
        controls.settings = vec![Setting::Value(0.7); binds.len()];
        controls
    }

    #[test]
    fn a_reload_keeps_each_setting_the_engine_kept() {
        let mut controls = moved(&["cutoff", "res", "gone"]);
        controls.hear(&changed(Some(&["/res/in"])), "t.json");
        controls.hear(&changed(Some(&[])), "t.json");
        controls.replace_keeping_settings(panel(vec![
            value("res", 0.3, 1.0),
            value("new", 0.4, 1.0),
            value("cutoff", 0.3, 1.0),
        ]));
        assert_eq!(controls.value("cutoff"), Some(0.7), "the engine kept it");
        assert_eq!(controls.value("res"), Some(0.3), "the engine replaced it");
        assert_eq!(
            controls.value("new"),
            Some(0.4),
            "a new input starts at rest"
        );

        // Heard replacements are spent by the reload they applied to.
        controls.replace_keeping_settings(panel(vec![value("cutoff", 0.3, 1.0)]));
        assert_eq!(controls.value("cutoff"), Some(0.7));
    }

    #[test]
    fn a_control_sent_again_after_its_value_was_replaced_keeps_what_it_sent() {
        let mut controls = moved(&["cutoff", "res"]);
        controls.hear(&changed(None), "t.json");
        controls.replaced.sent("/cutoff/in");
        controls.replace_keeping_settings(panel(vec![
            value("cutoff", 0.3, 1.0),
            value("res", 0.3, 1.0),
        ]));
        assert_eq!(controls.value("cutoff"), Some(0.7), "sent after the event");
        assert_eq!(controls.value("res"), Some(0.3), "replaced by the event");
    }

    #[test]
    fn an_event_replacing_every_value_overrides_a_send_made_before_it() {
        let mut controls = moved(&["cutoff"]);
        controls.replaced.sent("/cutoff/in");
        controls.hear(&changed(None), "t.json");
        controls.replace_keeping_settings(panel(vec![value("cutoff", 0.3, 1.0)]));
        assert_eq!(controls.value("cutoff"), Some(0.3), "sent before the event");
    }

    #[test]
    fn a_kept_setting_is_clamped_into_the_new_range_and_sent_again_when_that_moved_it() {
        let mut controls = moved(&["cutoff", "res"]);
        controls.settings[0] = Setting::Value(1.8);
        controls.replace_keeping_settings(panel(vec![
            value("cutoff", 0.3, 1.0),
            value("res", 0.3, 1.0),
        ]));
        assert_eq!(
            controls.value("cutoff"),
            Some(1.0),
            "clamped, as the engine clamps it"
        );
        assert_eq!(
            controls.value("res"),
            Some(0.7),
            "inside the range, unchanged"
        );
        assert_eq!(
            controls.resend,
            vec![0],
            "only the clamped one is sent again"
        );
    }

    #[test]
    fn a_kept_setting_the_new_widget_cannot_show_is_reset_and_sent_again() {
        let mut controls = moved(&["mode"]);
        let toggle = Control {
            bind: "mode".to_string(),
            label: "Mode".to_string(),
            cells: Cells::new([0, 0], [1, 1]),
            kind: Kind::Toggle { rest: false },
        };
        controls.replace_keeping_settings(panel(vec![toggle.clone()]));
        assert_eq!(controls.settings, vec![Setting::On(false)]);
        assert_eq!(controls.resend, vec![0]);

        // A second reload before any draw still owes the send, at the control's new place.
        let other = value("other", 0.3, 1.0);
        controls.replace_keeping_settings(panel(vec![other, toggle]));
        assert_eq!(controls.settings[1], Setting::On(false));
        assert_eq!(controls.resend, vec![1]);
    }

    #[test]
    fn a_live_value_survives_a_move_of_the_open_instrument() {
        let mut controls = moved(&["cutoff"]);
        let move_to_copy = Event::Moved {
            from: "t.json".to_string(),
            to: "copy/t.json".to_string(),
            hash: "h".to_string(),
        };
        controls.hear(&move_to_copy, "t.json");
        controls.replace_keeping_settings(panel(vec![value("cutoff", 0.3, 1.0)]));
        assert_eq!(controls.value("cutoff"), Some(0.7), "the engine kept it");
    }

    #[test]
    fn a_screen_surface_change_reloads_the_panel() {
        let change = |surface| Event::SurfaceChanged {
            surface,
            hash: "h".to_string(),
        };
        let mut controls = moved(&["cutoff"]);
        controls.hear(&change(SurfaceKind::Midi), "t.json");
        assert!(!controls.take_stale(), "a MIDI map is not drawn here");
        controls.hear(&change(SurfaceKind::Screen), "t.json");
        assert!(controls.take_stale());
        assert!(!controls.take_stale(), "taken once");
    }

    #[test]
    fn a_reload_starts_over_when_the_engine_could_not_say_or_opened_the_instrument() {
        for event in [
            changed(None),
            Event::Opened {
                name: "t.json".to_string(),
                hash: "h".to_string(),
            },
        ] {
            let mut controls = moved(&["cutoff"]);
            controls.hear(&event, "t.json");
            controls.hear(&changed(Some(&[])), "t.json");
            controls.replace_keeping_settings(panel(vec![value("cutoff", 0.3, 1.0)]));
            assert_eq!(controls.value("cutoff"), Some(0.3), "{event:?}");
        }
        let mut controls = moved(&["cutoff"]);
        let other = Event::Opened {
            name: "other.json".to_string(),
            hash: "h".to_string(),
        };
        controls.hear(&other, "t.json");
        controls.replace_keeping_settings(panel(vec![value("cutoff", 0.3, 1.0)]));
        assert_eq!(
            controls.value("cutoff"),
            Some(0.7),
            "another instrument's open"
        );
    }
}
