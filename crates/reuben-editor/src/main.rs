//! `reuben-editor` — the desktop instrument editor.

// A release build on Windows is a GUI-subsystem program, so launching it opens no console window.
// Its stdout and stderr then go nowhere unless the launcher redirects them, which a GUI-subsystem
// program still honours (the README gives the command); a debug build keeps the console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod appearance;
mod audio;
mod canvas;
mod chooser;
mod config;
mod connect;
mod controls;
mod edit;
mod engine;
mod feedback;
mod file;
mod follow;
mod held_swap;
mod indicators;
mod ink;
mod inspector;
mod latest;
mod link;
mod master;
mod menu;
mod meter_strip;
mod midi_learn;
mod midi_map;
mod mixer;
mod names;
mod pattern;
mod pick;
#[cfg(test)]
mod reaches_no_files;
mod sends;
mod session;
mod settings;
mod side;
mod strip;
mod surface_edit;
#[cfg(target_os = "linux")]
mod system_theme;
mod theme;
#[cfg(test)]
mod ui_tests;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use clap::{CommandFactory, Parser};
use eframe::egui;
use reuben_api::engine::ENGINE_TOKEN_ENV;
use reuben_api::engine::{Channel, Event};
use reuben_api::surface::SurfaceKind;
use reuben_native::cli::{EngineFlags, InstrumentRoot, LibraryRoots};
use reuben_native::engine::{EngineConfig, Instrument};
use reuben_native::engine_channel::SwapHold;

use crate::appearance::Appearance;
use crate::audio::AudioSettings;
use crate::canvas::Canvas;
use crate::config::ConfigDir;
use crate::connect::{Connect, Reached};
use crate::controls::{Controls, Learning, MidiAsk, MidiTags};
use crate::engine::Engine;
use crate::file::{Choice, Files};
use crate::follow::Follow;
use crate::held_swap::HeldSwaps;
use crate::inspector::Inspector;
use crate::link::Link;
use crate::master::MasterFaders;
use crate::meter_strip::MeterStrip;
use crate::midi_learn::{MidiLearn, Origin, Outcome};
use crate::midi_map::MidiMap;
use crate::mixer::MixerView;
use crate::pattern::PatternPanel;
use crate::session::{Session, Status, TrailAsk};
use crate::settings::Settings;
use crate::side::{Side, Tab};
use crate::strip::Strip;

#[derive(Parser)]
#[command(name = "reuben-editor", about = "Edit and play reuben instruments.")]
struct Args {
    /// Instrument JSON to open and play; omit to open with an empty window and use File › Open….
    path: Option<PathBuf>,
    /// Attach to a `reuben play` already running instead of starting an engine, at its engine
    /// channel's address: open the instrument it plays and play it live. The audio device and the
    /// engine flags stay what `reuben play` was started with. An engine on another machine takes
    /// its token: `--token`, or `REUBEN_ENGINE_TOKEN`.
    #[arg(
        long,
        value_name = "HOST:PORT",
        conflicts_with_all = ["path", "osc_out", "io_map", "headless", "engine_addr", "osc_in"]
    )]
    attach: Option<String>,
    #[command(flatten)]
    instrument_root: InstrumentRoot,
    #[command(flatten)]
    engine: EngineFlags,
}

impl Args {
    /// `parsed`, refusing the engine flags this binary cannot honour: the editor always plays on
    /// an audio device, so `--headless` belongs to `reuben play`.
    fn checked(parsed: Result<Self, clap::Error>) -> Result<Self, clap::Error> {
        let args = parsed?;
        if args.engine.headless {
            return Err(Args::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "reuben-editor always plays on an audio device; to run headless, start \
                 `reuben play --headless` and attach to it with --attach",
            ));
        }
        Ok(args)
    }
}

fn main() -> eframe::Result {
    let args = Args::checked(Args::try_parse()).unwrap_or_else(|e| e.exit());
    let token = args.engine.token().unwrap_or_else(|e| {
        Args::command()
            .error(clap::error::ErrorKind::ValueValidation, e)
            .exit()
    });
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("reuben-editor")
        .with_app_id("reuben-editor")
        .with_inner_size([1280.0, 800.0]);
    if let Some(icon) = theme::icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "reuben-editor",
        options,
        // The engine starts here rather than before `run_native` so a session whose window never
        // opens never takes the audio device or the ports.
        Box::new(|cc| {
            let appearance = Appearance::load(ConfigDir::user());
            theme::install(&cc.egui_ctx, appearance.choice().into());
            #[cfg(target_os = "linux")]
            system_theme::follow(cc.egui_ctx.clone());
            let wake = {
                let ctx = cc.egui_ctx.clone();
                move || ctx.request_repaint()
            };
            let launch = Launch::of(&args);
            let mut files = Files::new(ConfigDir::user());
            let held = HeldSwaps::new(wake.clone());
            let mut audio = AudioSettings::load(ConfigDir::user());
            let mut engine = match args.attach.clone() {
                Some(addr) => Engine::attach(addr, token.clone(), wake.clone()),
                None => start(&launch, &mut audio, Some(held.swap_hold()), launch.start),
            };
            let session = (args.path.as_deref()).and_then(|path| {
                match launched(path, &mut engine, &held, wake.clone()) {
                    Ok(session) => Some(session),
                    Err(why) => {
                        files.refused(why);
                        None
                    }
                }
            });
            let mut canvas = Canvas::empty();
            let mut inspector = Inspector::default();
            let top = session.as_ref().map(Session::top);
            let controls = Controls::open(top, &|| engine.channel());
            let midi_map = MidiMap::open(top, &|| engine.channel());
            let mixer =
                (top.map(|top| MixerView::load(top, &|| engine.channel()))).unwrap_or_default();
            if let Some(session) = &session {
                files.opened(session.top());
                view(&mut canvas, &mut inspector, session);
            }
            let (follow, latest) = follower(engine.channel(), wake.clone());
            Ok(Box::new(Editor {
                engine,
                audio,
                appearance,
                controls,
                midi_map,
                mixer,
                side: Side::default(),
                pattern: PatternPanel::new(ConfigDir::user()),
                canvas,
                inspector,
                session,
                files,
                close_refused: None,
                held,
                learn: MidiLearn::new(wake.clone()),
                meters: MeterStrip::new(wake),
                master: MasterFaders::default(),
                follow,
                latest,
                title: String::new(),
                settings: Settings::default(),
                connect: Connect::new(ConfigDir::user(), std::env::var(ENGINE_TOKEN_ENV).ok()),
                launch,
            }))
        }),
    )
}

/// What the editor's own engine is started from: at launch, and again by Engine › Disconnect.
struct Launch {
    flags: EngineFlags,
    roots: LibraryRoots,
    /// [`Engine::start`], or a test's stand-in that opens no device and binds no port.
    start: fn(EngineConfig) -> Engine,
}

impl Launch {
    fn of(args: &Args) -> Self {
        // With --attach the engine flags given are the attached engine's, its --token among them:
        // the editor's own engine starts as it would with no --attach.
        let flags = match args.attach {
            Some(_) => EngineFlags::default(),
            None => args.engine.clone(),
        };
        Self {
            flags,
            roots: args.instrument_root.clone().roots(),
            start: Engine::start,
        }
    }
}

/// The standalone editor's own engine, which `launch` configures, on the stored audio choice
/// unless it names an `--io-map`: started with nothing open, its library rooted at the launch's
/// root, so the Open dialog lists it and an instrument is opened on it by name. `start_engine` is
/// [`Launch::start`], or a test's stand-in.
fn start(
    launch: &Launch,
    audio: &mut AudioSettings,
    swap_hold: Option<SwapHold>,
    start_engine: impl FnOnce(EngineConfig) -> Engine,
) -> Engine {
    let roots = launch.roots.clone();
    match audio.engine_config(&launch.flags, Instrument::Silent, roots.user) {
        Ok(config) => start_engine(EngineConfig {
            swap_hold,
            builtin_root: roots.builtin,
            ..config
        }),
        Err(e) => Engine::not_started(e),
    }
}

/// Open the instrument at `path`, named on the command line, on `engine`: its directory offered
/// to the server, and the session opened on the server's name for it.
fn launched(
    path: &std::path::Path,
    engine: &mut Engine,
    held: &HeldSwaps,
    wake: impl Fn() + Send + Sync + 'static,
) -> Result<Session, String> {
    let name = file::offer_file(path, engine);
    held.opened(std::path::Path::new(&name));
    let session = file::open(&name, engine, wake);
    if session.is_err() {
        held.closed();
    }
    session
}

/// Draw the document `session` views. A canvas drawing another document, and the inspector with
/// it, start over on this one: their view, selection and held values belong to the one they drew.
fn view(canvas: &mut Canvas, inspector: &mut Inspector, session: &Session) {
    let viewed = session.viewed();
    if canvas
        .instrument()
        .is_some_and(|drawn| drawn != viewed.source)
    {
        *canvas = Canvas::empty();
        *inspector = Inspector::default();
    }
    canvas.reload(&viewed.source, &viewed.read);
    let top = session.tree().top().source.clone();
    let trail = session.trail().iter().map(|crumb| crumb.source.clone());
    canvas.nested_in(std::iter::once(top).chain(trail).collect());
    canvas.tap(session);
}

/// Whether `events` leave nothing open on the server: the last open or close among them is a close,
/// and the server, asked now, has no instrument open. A `Closed` names no instrument, so one heard
/// after this editor opened another is told apart only by asking. With no answer, the close stands.
fn left_closed(events: &[Event], channel: &dyn Fn() -> Option<Channel>) -> bool {
    let last =
        (events.iter().rev()).find(|event| matches!(event, Event::Opened { .. } | Event::Closed));
    if last != Some(&Event::Closed) {
        return false;
    }
    let open = channel()
        .and_then(|channel| channel.get_document().ok())
        .and_then(|document| document.source);
    open.is_none()
}

/// The engine's channel as of the last frame, for [`Follow`]'s thread to subscribe through: the
/// engine itself lives on the UI thread, and is replaced when it restarts.
type Latest = Arc<Mutex<Option<Channel>>>;

/// A [`Follow`] of whichever engine the editor has, starting on `channel`, and the cell each frame
/// puts its channel in. `wake` is called whenever the follow has events.
fn follower(channel: Option<Channel>, wake: impl Fn() + Send + Sync + 'static) -> (Follow, Latest) {
    let latest = Arc::new(Mutex::new(channel));
    let follow = Follow::start(
        {
            let latest = Arc::clone(&latest);
            move || latest.lock().unwrap_or_else(PoisonError::into_inner).take()
        },
        wake,
    );
    (follow, latest)
}

struct Editor {
    engine: Engine,
    audio: AudioSettings,
    appearance: Appearance,
    controls: Controls,
    midi_map: MidiMap,
    /// The open instrument read as a mixer, shown in place of the canvas while it has a mixer
    /// surface.
    mixer: MixerView,
    side: Side,
    pattern: PatternPanel,
    canvas: Canvas,
    inspector: Inspector,
    session: Option<Session>,
    files: Files,
    /// Why the last close the engine refused did not happen, shown over the instrument view
    /// until dismissed.
    close_refused: Option<String>,
    held: HeldSwaps,
    learn: MidiLearn,
    meters: MeterStrip,
    master: MasterFaders,
    follow: Follow,
    latest: Latest,
    /// The window title last sent, so one is sent only when it changes.
    title: String,
    settings: Settings,
    connect: Connect,
    launch: Launch,
}

impl Editor {
    /// The window title: the open instrument's name, and the address of the engine it is played on
    /// when that is attached.
    fn window_title(&self) -> String {
        let Some(session) = &self.session else {
            return "reuben".to_string();
        };
        let name = session.tree().top().name();
        match self.engine.link() {
            Some(link) => format!("{name} — reuben ({})", link.addr()),
            None => format!("{name} — reuben"),
        }
    }

    fn sync_title(&mut self, ctx: &egui::Context) {
        let title = self.window_title();
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    /// Whether the engine plays the open session's top-level document as the session read it, so
    /// a node path the canvas resolves names a node of what is drawn. Another document's Plan can
    /// have the same addresses — before an attached editor opens what the engine plays, or while
    /// the server holds what it read back — and its levels must not show on these boxes.
    fn metered(&mut self) -> bool {
        let (Some(session), Some(plays)) = (&self.session, self.engine.plays()) else {
            return false;
        };
        let read = session.tree().documents().first().and_then(|d| d.hash());
        plays.source == session.top() && read == Some(plays.content_hash.as_str())
    }

    /// Have the server open the instrument it names `name` in place of whatever is open. The
    /// canvas and the inspector start over from the new session's read, and its undo history is
    /// its own. One the server does not open is said in the message strip.
    fn open(&mut self, name: &str, ctx: &egui::Context) {
        // Before the open starts, so a client asking for the instrument being opened is not held.
        self.held.opened(std::path::Path::new(name));
        let ctx = ctx.clone();
        match file::open(name, &self.engine, move || ctx.request_repaint()) {
            Ok(session) => self.show(session),
            Err(why) => {
                // Nothing was opened: what the server has open is still the session's, if any.
                match &self.session {
                    Some(session) => self.held.opened(std::path::Path::new(session.top())),
                    None => self.held.closed(),
                }
                self.files.refused(why);
            }
        }
    }

    /// Show `session`, and the controls panel for it, in place of whatever is shown.
    fn show(&mut self, session: Session) {
        let top = PathBuf::from(session.top());
        self.held.opened(&top);
        self.canvas = Canvas::empty();
        self.inspector = Inspector::default();
        view(&mut self.canvas, &mut self.inspector, &session);
        self.controls = Controls::open(Some(session.top()), &|| self.engine.channel());
        self.midi_map = MidiMap::open(Some(session.top()), &|| self.engine.channel());
        self.mixer = MixerView::load(session.top(), &|| self.engine.channel());
        self.master = MasterFaders::default();
        self.learn.reset();
        self.files.opened(session.top());
        self.close_refused = None;
        self.session = Some(session);
    }

    /// Have the server close the open instrument, so the engine plays nothing and the window is
    /// empty. A close the server did not make leaves the session and its view as they are, and the
    /// message strip says why.
    fn close(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        match file::close(session.top(), &self.engine) {
            Ok(()) => self.closed(),
            Err(why) => self.close_refused = Some(why),
        }
    }

    /// Nothing is open on the server now: drop the session, put everything drawn for it back to
    /// how it is with no instrument.
    fn closed(&mut self) {
        self.close_refused = None;
        self.held.closed();
        self.session = None;
        self.canvas = Canvas::empty();
        self.inspector = Inspector::default();
        self.controls = Controls::open(None, &|| self.engine.channel());
        self.midi_map = MidiMap::open(None, &|| self.engine.channel());
        self.mixer = MixerView::default();
        self.master = MasterFaders::default();
        self.learn.reset();
    }

    /// Put `next` in place of the engine: the old one is stopped, or let go when attached, and
    /// what is open is dropped without asking its server to close it. Everything that held the old
    /// engine's channel past a frame starts over on the new one.
    fn switch_engine(&mut self, next: Engine, ctx: &egui::Context) {
        let wake = || {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        // Before the old engine goes: the old follow's thread, woken by its subscription ending,
        // must find itself stopped rather than subscribe to the old engine again.
        (self.follow, self.latest) = follower(next.channel(), wake());
        self.engine.shutdown();
        self.closed();
        self.engine = next;
        self.meters = MeterStrip::new(wake());
        self.files.forget_engine();
        ctx.request_repaint();
    }

    /// Attach to the engine the Connect dialog reached, in place of whatever engine there is.
    fn attach(&mut self, reached: Reached, ctx: &egui::Context) {
        let wake = {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        let link = Link::over(reached.addr, reached.transport, wake);
        self.switch_engine(Engine::attached(link), ctx);
    }

    /// Let the attached engine go and start the editor's own again, as it launched, on the audio
    /// choice stored now, with nothing open.
    fn disconnect(&mut self, ctx: &egui::Context) {
        if self.engine.link().is_none() {
            return;
        }
        let next = start(
            &self.launch,
            &mut self.audio,
            Some(self.held.swap_hold()),
            self.launch.start,
        );
        self.switch_engine(next, ctx);
    }

    /// Follow what the attached engine plays, as it changes: open the document it names, with no
    /// Swap, since it plays it already.
    fn follow_attached(&mut self, ctx: &egui::Context) {
        self.engine.follow_link();
        let Some(playing) = self.engine.unfollowed() else {
            return;
        };
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.top() != playing.source)
        {
            self.follow_open(&playing.source, ctx);
        }
    }

    /// Show a session on the instrument the server names `name`, which it plays already.
    fn follow_open(&mut self, name: &str, ctx: &egui::Context) {
        let wake = {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        let session = Session::open(name, &|| self.engine.channel()).with_wake(wake);
        self.show(session);
    }

    /// Take in what the server said changed, and rebuild what is drawn from the tree it reads.
    fn follow_files(&mut self, ui: &egui::Ui) {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = self.engine.channel();
        self.follow_attached(ui.ctx());
        let events = self.follow.drain();
        // Another instrument's inputs and map are not what was armed on.
        if (events.iter()).any(|e| matches!(e, Event::Opened { .. } | Event::Closed)) {
            self.learn.reset();
        }
        if self.session.is_none() {
            return;
        }
        if left_closed(&events, &|| self.engine.channel()) {
            self.closed();
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let poll = session.poll(&events, &|| self.engine.channel());
        // What the server says plays is known the moment it says so, where an attached engine's
        // probe waits on its next round.
        for event in &events {
            match event {
                Event::Changed { hash, .. } if !hash.is_empty() => {
                    self.engine
                        .note_installed(session.top().to_string(), hash.clone());
                }
                Event::Opened { name, hash } if !name.is_empty() => {
                    self.engine.note_installed(name.clone(), hash.clone());
                }
                Event::Moved { to, hash, .. } if to == session.top() => {
                    self.engine.note_installed(to.clone(), hash.clone());
                }
                _ => {}
            }
        }
        // Another instrument opened in this one's place — by another client, or by a held open
        // the user let through — is what the canvas shows from now on.
        if let Some(name) = &poll.opened {
            self.follow_open(name, ui.ctx());
            return;
        }
        if file::follow(session, &mut self.engine) {
            self.mixer.restarted();
        }
        // A Swap holding the engine's Coordinator keeps what it installed unknown: look again
        // shortly rather than on the next input event.
        if self.engine.busy() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        if let Some(wait) = poll.wait {
            ui.ctx().request_repaint_after(wait);
        }
        if poll.reloaded {
            view(&mut self.canvas, &mut self.inspector, session);
        }
        // The panel keeps a control's setting only where the engine kept the live value, and it
        // hears which those were even while it is not rebuilt, so a rebuild after a tree that did
        // not load still knows what an open in between replaced.
        for event in &events {
            self.controls.hear(event, session.top());
            self.midi_map.hear(event);
            self.pattern.hear(event);
            self.mixer.hear(event);
        }
        if self.mixer.take_stale() {
            self.mixer.reload(session, &|| self.engine.channel());
        }
        if self.midi_map.take_stale() {
            self.midi_map
                .reload(Some(session.top()), &|| self.engine.channel());
        }
        let surface_changed = self.controls.take_stale();
        let reopened = (events.iter()).any(
            |event| matches!(event, Event::Opened { name, .. } if name.as_str() == session.top()),
        );
        // A tree that does not load keeps the panel of the instrument still playing.
        if (poll.reloaded || reopened || surface_changed)
            && !matches!(session.status(), Status::Held(_))
        {
            self.controls
                .reload(Some(session.top()), &|| self.engine.channel());
        }
    }

    /// Whether a mixer's top level is viewed: the open instrument has a mixer surface, and no
    /// document below it is entered. Its graph is then read-only.
    fn mixer_level(&self) -> bool {
        self.mixer.shown() && (self.session.as_ref()).is_some_and(|s| s.trail().is_empty())
    }

    /// Whether the mixer's strips are what the central panel shows, rather than its graph.
    fn strips(&self) -> bool {
        self.mixer_level() && !self.mixer.graph()
    }

    /// Do what the Mixer view asked for this frame, in order.
    fn mixer_asks(&mut self, ctx: &egui::Context, asks: Vec<mixer::Ask>) {
        for ask in asks {
            let Some(session) = &mut self.session else {
                return;
            };
            let channel = || self.engine.channel();
            let live = || self.engine.live();
            let top = session.top().to_string();
            match ask {
                mixer::Ask::Step(step) => {
                    self.inspector.step(step, session, &channel, &live);
                }
                mixer::Ask::Edit(edit) => {
                    let result =
                        edit::write(session, &channel, &top, |expect| edit.verb(&top, expect));
                    self.mixer.answered(surface_edit::not_written(&result));
                    // After the write: one to a built-in moved the instrument to its copy.
                    self.mixer.reload(session, &channel);
                }
                mixer::Ask::Looks { channels, expect } => {
                    let Some(surface) = self.mixer.surface().map(str::to_string) else {
                        continue;
                    };
                    let verb = |expect| {
                        edit::Verb::of(
                            reuben_agent_tools::names::SET_INSTRUMENT_MIXER_SURFACE,
                            &reuben_api::authoring::SetInstrumentMixerSurface {
                                source: top.clone(),
                                order: None,
                                channels: Some(channels),
                                advanced: None,
                                expect,
                            },
                        )
                    };
                    let result = edit::write_to(session, &channel, &surface, Some(expect), verb);
                    self.mixer.answered(surface_edit::not_written(&result));
                    self.mixer.reload(session, &channel);
                }
                mixer::Ask::Enter(address) => match session.enter(&address) {
                    Ok(()) => view(&mut self.canvas, &mut self.inspector, session),
                    Err(why) => self.mixer.answered(Some(why)),
                },
                mixer::Ask::OpenSlot { channel: at, index } => {
                    self.mixer.open_slot(&at, index, session, &channel);
                }
                mixer::Ask::Midi(ask) => self.midi_ask(ctx, ask),
                mixer::Ask::AddControl(bind) => {
                    let why = match self.controls.add(&bind) {
                        Ok(()) => self.surface_edit(ctx, false),
                        Err(why) => Some(why),
                    };
                    self.mixer.answered(why);
                }
                mixer::Ask::CopyToEditable => self.copy_to_editable(ctx),
                mixer::Ask::Retry => self.mixer.reload(session, &channel),
            }
            ctx.request_repaint();
        }
    }

    /// Copy the open instrument, a mixer, to an ordinary instrument and open that: beside it, or
    /// when the copy is refused there (a built-in's directory takes no new instrument), in the
    /// first directory the server creates instruments in.
    fn copy_to_editable(&mut self, ctx: &egui::Context) {
        let Some(session) = &self.session else {
            return;
        };
        let top = session.top().to_string();
        let at = std::path::Path::new(&top);
        let stem = (at.file_stem()).map_or_else(|| "mixer".into(), |s| s.to_string_lossy());
        let beside = at
            .parent()
            .unwrap_or(std::path::Path::new(""))
            .to_path_buf();
        let channel = || self.engine.channel();
        let made = match copy_into(&top, &stem, &beside, &channel) {
            Err(why) => {
                let created = (channel().and_then(|channel| channel.library().ok()))
                    .and_then(|library| library.dirs.into_iter().next());
                match created {
                    Some(dir) => copy_into(&top, &stem, std::path::Path::new(&dir), &channel),
                    None => Err(why),
                }
            }
            made => made,
        };
        match made {
            Ok(to) => self.open(&to, ctx),
            Err(why) => self.mixer.answered(Some(why)),
        }
    }

    /// Write the edit the controls panel asked for to the open instrument's surface doc, and say
    /// why it was not written. Edit mode says it at the control too while `at_control`; a write
    /// asked from elsewhere says it where it was asked.
    fn surface_edit(&mut self, ctx: &egui::Context, at_control: bool) -> Option<String> {
        let (Some(write), Some(session)) = (self.controls.take_asked(), &mut self.session) else {
            return None;
        };
        let top = session.top().to_string();
        let channel = || self.engine.channel();
        let screen =
            |action: &surface_edit::Action| surface_edit::verb(&top, SurfaceKind::Screen, action);
        let held = matches!(session.status(), Status::Held(_));
        // Whether any of it was written, and why the last of it was not.
        let (written, why) = match &write {
            controls::Write::One {
                source,
                expect,
                action,
            } => {
                let result =
                    edit::write_to(session, &channel, source, expect.clone(), screen(action));
                (
                    matches!(&result, Ok(edit) if edit.written),
                    surface_edit::not_written(&result),
                )
            }
            controls::Write::Create { source, actions } => {
                match Controls::doc_exists(&top, &channel) {
                    Some(false) => {
                        let verbs = actions.iter().map(|action| screen(action)(None)).collect();
                        let (result, landed) = edit::create(session, &channel, source, verbs);
                        (landed, surface_edit::not_written(&result))
                    }
                    Some(true) => (
                        false,
                        Some(
                            "The surface doc was created since the panel read it, so nothing \
                             was written. Make the edit again."
                                .to_string(),
                        ),
                    ),
                    None => (
                        false,
                        Some(
                            "The surface doc could not be read, so nothing was written."
                                .to_string(),
                        ),
                    ),
                }
            }
        };
        let said = why.clone().filter(|_| at_control);
        self.controls.answered(&write, written, said);
        // A tree that does not load keeps the panel of the instrument still playing, as `poll`
        // does. Otherwise the panel reads the doc again whatever came of the write: what was
        // written shows on the next frame, and a doc changed where no `SurfaceChanged` reports it
        // (by hand, by a checkout) is read afresh, so the next edit is not refused against a stale
        // hash as well.
        if !held {
            self.controls.reload(Some(&top), &channel);
        }
        ctx.request_repaint();
        why
    }

    /// Draw the side area down the right of `ui`: the tabs on top and the chosen tab below, or a
    /// strip of the tabs alone while none is chosen. Returns the tab clicked.
    ///
    /// The one place the side area is drawn.
    fn side_area(&mut self, ui: &mut egui::Ui) -> Option<Tab> {
        let session_open = self.session.is_some();
        let Some(shown) = self.side.shown(session_open) else {
            return self.side.strip(ui, session_open);
        };
        let sender = self.engine.live();
        let learn = &self.learn;
        let read_only = self.mixer_level();
        let (clicked, midi_ask) = egui::Panel::right("side_area")
            .resizable(true)
            .default_size(SIDE_AREA_WIDTH)
            .show(ui, |ui| {
                let clicked = self.side.tabs(ui, session_open);
                ui.separator();
                let mut midi_ask = None;
                match shown {
                    Tab::Inspector => {
                        if let Some(session) = &mut self.session {
                            let channel = || self.engine.channel();
                            let live = || self.engine.live();
                            inspector::show(
                                ui,
                                &mut self.inspector,
                                session,
                                &channel,
                                &live,
                                self.canvas.selection(),
                                read_only,
                            );
                        }
                    }
                    Tab::Pattern => self.pattern.show(ui, sender.as_ref()),
                    Tab::MidiMap => midi_ask = self.midi_map.show(ui, learn),
                }
                (clicked, midi_ask)
            })
            .inner;
        match midi_ask {
            Some(midi_map::Asked::Edit(action)) => self.midi_map_write(ui.ctx(), &action),
            Some(midi_map::Asked::Learn { bind, origin }) => self.learn.arm(&bind, origin),
            Some(midi_map::Asked::Disarm) => self.learn.disarm(),
            Some(midi_map::Asked::Refuse(..)) | None => {}
        }
        clicked
    }

    /// Poll the engine's MIDI activity while learn or the MIDI map table needs it, and act on how
    /// learning ended.
    fn learn_frame(&mut self, ctx: &egui::Context, empty: bool) {
        let table_visible = !empty && self.side.shown(self.session.is_some()) == Some(Tab::MidiMap);
        let now = Instant::now();
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        self.learn
            .escape(escape, ctx.memory(|m| m.focused()).is_some());
        let (seen, outcome) = self.learn.frame(
            now,
            self.engine.channel(),
            self.midi_map.model(),
            table_visible,
        );
        self.midi_map.hear_midi(&seen, now);
        if self.learn.armed().is_some() {
            // The window closes on time even with no input and no answer to wake the frame.
            ctx.request_repaint_after(midi_learn::EVERY);
        }
        if let Some(Outcome::Write(action)) = outcome {
            self.midi_map_write(ctx, &action);
        }
    }

    /// Make what a control's menu on the Controls panel, or in a slot window, asked of MIDI learn.
    fn midi_ask(&mut self, ctx: &egui::Context, ask: MidiAsk) {
        match ask {
            MidiAsk::Learn(bind) => self.learn.arm(&bind, Origin::Control),
            MidiAsk::Disarm => self.learn.disarm(),
            MidiAsk::Unlearn(index) => self.midi_map_write(ctx, &midi_map::Action::Remove(index)),
            MidiAsk::UnlearnAll(indices) => self.unlearn_all(ctx, indices),
        }
    }

    /// Remove the MIDI map's rows at `indices` as one undo step: highest first, so each index
    /// still names the row it did when asked, and the first guarded by the hash the map was read
    /// at.
    fn unlearn_all(&mut self, ctx: &egui::Context, mut indices: Vec<usize>) {
        indices.sort_unstable_by(|a, b| b.cmp(a));
        indices.dedup();
        let (false, Some(session), Some(map)) =
            (indices.is_empty(), &mut self.session, self.midi_map.view())
        else {
            return;
        };
        let (source, expect) = (map.source.clone(), map.hash.clone());
        let top = session.top().to_string();
        let channel = || self.engine.channel();
        let verbs = (indices.iter())
            .map(|&index| {
                let verb = midi_map::verb(&top, &midi_map::Action::Remove(index));
                Box::new(verb) as Box<dyn FnOnce(Option<String>) -> edit::Verb>
            })
            .collect();
        let result = edit::write_chain_to(session, &channel, &source, expect, verbs);
        // The map's, not a row's: the result does not say which remove the chain stopped at.
        self.midi_map.answered_at(None, &result);
        // Whatever came of it: a chain stopped part-way still wrote the removes before it.
        self.midi_map.reload(Some(&top), &channel);
        ctx.request_repaint();
    }

    /// Write the edit asked of the MIDI map table to the map of the open instrument.
    fn midi_map_write(&mut self, ctx: &egui::Context, action: &midi_map::Action) {
        let (Some(session), Some(map)) = (&mut self.session, self.midi_map.view()) else {
            return;
        };
        let (source, expect) = (map.source.clone(), map.hash.clone());
        let top = session.top().to_string();
        let channel = || self.engine.channel();
        let result = edit::write_to(
            session,
            &channel,
            &source,
            expect,
            midi_map::verb(&top, action),
        );
        self.midi_map.answered(action, &result);
        self.midi_map.reload(Some(&top), &channel);
        ctx.request_repaint();
    }
}

/// The routes of `map`, as tags per interface input they drive.
fn midi_tags(map: &midi_map::MidiMapModel) -> MidiTags {
    let mut tags = MidiTags::new();
    for row in &map.rows {
        if let Some(midi) = &row.midi {
            let entry = tags.entry(row.bind.clone()).or_default();
            entry.push((row.index, controls::tag(midi)));
        }
    }
    tags
}

/// What learn shows on the Controls panel and the slot windows: the prompt of whatever input is
/// armed, wherever it was armed from, and a learn's note only where it was armed from a control.
fn learning(learn: &MidiLearn) -> Option<Learning<'_>> {
    let (bind, origin) = learn.prompt_target()?;
    let armed = learn.armed().is_some();
    if !armed && *origin != Origin::Control {
        return None;
    }
    let text = learn.prompt()?;
    Some(Learning { bind, text, armed })
}

/// How many names "Copy to editable graph" tries for the copy before it gives up.
const COPY_NAMES: usize = 20;

/// Have `channel`'s server copy the mixer `top` to an ordinary instrument in `dir`, under the first
/// of `<stem>-graph.json`, `<stem>-graph-2.json`, … that the server does not list as an instrument
/// already. The copy's name, or why it was not made.
fn copy_into(
    top: &str,
    stem: &str,
    dir: &std::path::Path,
    channel: &dyn Fn() -> Option<Channel>,
) -> Result<String, String> {
    let listed = (channel())
        .ok_or_else(|| "no engine is running to copy it".to_string())?
        .list(reuben_api::engine::ListWhat::Instruments)
        .map_err(|e| e.to_string())?;
    let listed: Vec<PathBuf> = (listed.iter())
        .map(|name| names::lexical(std::path::Path::new(name)))
        .collect();
    let to = (1..=COPY_NAMES)
        .map(|n| match n {
            1 => format!("{stem}-graph.json"),
            n => format!("{stem}-graph-{n}.json"),
        })
        .map(|name| dir.join(name))
        .find(|to| !listed.contains(&names::lexical(to)))
        .ok_or_else(|| {
            format!(
                "{COPY_NAMES} names for the copy are taken in {}",
                dir.display()
            )
        })?
        .display()
        .to_string();
    let args = reuben_api::authoring::CopyInstrumentToEditable {
        source: top.to_string(),
        to: to.clone(),
    };
    let verb = edit::Verb::of(
        reuben_agent_tools::names::COPY_INSTRUMENT_TO_EDITABLE,
        &args,
    );
    match surface_edit::not_written(&edit::call(channel, verb)) {
        None => Ok(to),
        Some(said) => Err(said),
    }
}

/// The one line the window holds while nothing is open.
const EMPTY_WINDOW: &str = "File › Open… or File › New Instrument…";

/// The side area's opening width. One panel holds every tab, so the width is shared; the MIDI map
/// table is the widest of them.
const SIDE_AREA_WIDTH: f32 = 520.0;

impl eframe::App for Editor {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        theme::scheme(visuals).paper.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        theme::paint_paper(ui.ctx());
        self.follow_files(ui);
        self.sync_title(ui.ctx());
        // With nothing open the window holds the menu bar, the strip and one quiet line.
        let empty = self.session.is_none();
        let readings = indicators::read(&self.engine, self.session.as_ref().map(Session::status));
        // Read from the engine each frame: it is replaced when it restarts or is reached anew.
        let embedded = self.engine.is_running() && self.engine.link().is_none();
        let attached = self.engine.link().is_some();
        let menu = menu::show(
            ui,
            self.session.as_ref(),
            &mut self.files,
            embedded,
            attached,
            |ui| indicators::show(ui, &readings),
        );
        if menu.connect {
            self.connect.open();
        }
        let leave = menu.close;
        let warn = ui.visuals().warn_fg_color;
        let mut strip = Strip::default();
        self.files
            .say(&mut strip, warn, ui.visuals().error_fg_color);
        self.connect.say(&mut strip, warn);
        if !empty {
            strip.dismissable(ui.visuals().error_fg_color, &mut self.close_refused);
        }
        if let (Some(session), false) = (&mut self.session, empty) {
            if let Some(note) = session.undo().note() {
                strip.text(warn, note);
            }
            if session.feedback_mut().is_some() {
                strip.row(|ui| feedback::show(ui, session.feedback_mut()));
            }
        }
        strip.show(ui);
        self.files.tick(&|| self.engine.channel(), ui.ctx());
        if let Some(dialog) = menu.dialog {
            self.files.ask(dialog);
        }
        // A dialog over the window owns the keyboard: the shortcuts must not reach what is under it.
        let modal = self.files.dialog_open() || self.connect.shown();
        let mut chosen = menu.recent;
        if menu.open_file {
            let dir = self.files.first_dir();
            chosen = pick::instrument_to_open(dir.as_deref()).map(Choice::OpenFile);
        }
        chosen = chosen.or_else(|| self.files.show(ui.ctx(), &|| self.engine.channel()));
        match chosen {
            Some(Choice::Open(name)) => self.open(&name, ui.ctx()),
            Some(Choice::OpenFile(path)) => {
                let name = file::offer_file(&path, &mut self.engine);
                self.open(&name, ui.ctx());
            }
            None => {}
        }
        if menu.settings || (!modal && settings::shortcut(ui.ctx())) {
            self.settings.show_window();
        }
        self.settings.show(
            ui.ctx(),
            &mut self.audio,
            &mut self.engine,
            &mut self.appearance,
        );
        let reached = self.connect.show(ui.ctx(), self.engine.engine_addr());
        if reached.is_some() || menu.disconnect {
            match reached {
                Some(reached) => self.attach(reached, ui.ctx()),
                None => self.disconnect(ui.ctx()),
            }
            return;
        }
        if leave {
            self.close();
            ui.ctx().request_repaint();
            return;
        }
        let strips = self.strips();
        let probes = match (self.metered() && !empty, strips) {
            (true, true) => &self.mixer.probe_paths(),
            (true, false) => self.canvas.probe_paths(),
            (false, _) => &[][..],
        };
        self.meters
            .poll(Instant::now(), self.engine.channel(), probes);
        self.learn_frame(ui.ctx(), empty);
        if let (Some(session), false) = (&mut self.session, empty) {
            let shortcut = if modal {
                None
            } else {
                session::shortcut(ui.ctx())
            };
            let asked = shortcut.or(menu.step);
            if let Some(direction) = asked {
                edit::restore(session, &|| self.engine.channel(), direction);
                // The reload it made is taken in by the next frame's poll.
                ui.ctx().request_repaint();
            }
        }
        // Before the central panel, which takes whatever space is left. The master faders and the
        // meters ride the controls' right edge, or have the bottom edge to themselves when the
        // controls panel never loaded.
        if !empty {
            let meters = &mut self.meters;
            let master = &mut self.master;
            let top = (self.session.as_ref()).and_then(|s| s.tree().top().read.as_ref().ok());
            let mixer = self.mixer.shown();
            let mut asked = Vec::new();
            let mut beside = |ui: &mut egui::Ui| {
                ui.horizontal_top(|ui| {
                    asked = master::show(ui, master, top, mixer);
                    ui.vertical(|ui| meter_strip::show(ui, meters));
                });
            };
            let tags = midi_tags(self.midi_map.model());
            let learning = learning(&self.learn);
            if !(self.controls).show(ui, &self.engine, &tags, learning, &mut beside) {
                egui::Panel::bottom("meters").show(ui, beside);
            }
            if let Some(session) = &mut self.session {
                let (channel, live) = (|| self.engine.channel(), || self.engine.live());
                master::apply(&mut self.master, asked, session, &channel, &live);
            }
            self.surface_edit(ui.ctx(), true);
            if let Some(ask) = self.controls.take_midi_ask() {
                self.midi_ask(ui.ctx(), ask);
            }
        }
        // Whether or not it is shown: a save's sends land, and the file follows the instrument.
        (self.pattern).instrument(self.session.as_ref().map(Session::top));
        self.pattern.poll(self.engine.live().as_ref());
        let tab = match empty {
            true => None,
            false => self.side_area(ui),
        };
        let mut mixer_asks = Vec::new();
        // The root `Ui` paints no background of its own, leaving eframe's clear color; the panel
        // frame paints the theme's fill instead.
        let gestures = egui::Frame::central_panel(ui.style()).show(ui, |ui| {
            if empty {
                ui.weak(EMPTY_WINDOW);
                return Vec::new();
            }
            if let Some(session) = &mut self.session {
                if let Some(asked) = session::trail(ui, session, &|| self.engine.channel()) {
                    match asked {
                        TrailAsk::Leave(depth) => session.leave(depth),
                        TrailAsk::LocalCopy => {
                            edit::local_copy::make(session, &|| self.engine.channel());
                        }
                    }
                    view(&mut self.canvas, &mut self.inspector, session);
                }
            }
            let metered = self.metered();
            let levels = match metered {
                true => self.meters.node_levels(),
                false => &[],
            };
            let read_only = self.mixer_level();
            if read_only {
                ui.horizontal(|ui| {
                    let graph = self.mixer.graph();
                    if ui.selectable_label(!graph, "Mixer").clicked() {
                        self.mixer.show_graph(false);
                    }
                    if ui.selectable_label(graph, "Graph").clicked() {
                        self.mixer.show_graph(true);
                    }
                });
            }
            if let (true, Some(session)) = (self.strips(), &self.session) {
                let learning = learning(&self.learn);
                let tags = midi_tags(self.midi_map.model());
                let (learning, tags) = (learning.as_ref(), &tags);
                mixer_asks = mixer::show(ui, &mut self.mixer, session, levels, learning, tags);
                return Vec::new();
            }
            let rejected = (self.session.as_ref())
                .and_then(|session| {
                    let viewed = &session.viewed().source;
                    session.feedback().map(|feedback| feedback.rejected(viewed))
                })
                .unwrap_or_default();
            self.canvas
                .show(ui, rejected, levels, &|| self.engine.channel(), read_only)
        });
        for gesture in gestures.inner {
            let Some(session) = &mut self.session else {
                break;
            };
            let result = gesture.apply(session, &|| self.engine.channel());
            self.canvas.applied(&gesture, &result);
            // The write is read back already; the next frame redraws from it.
            ui.ctx().request_repaint();
        }
        self.mixer_asks(ui.ctx(), mixer_asks);
        // After the gestures, which were made on the document drawn this frame.
        let entered = (self.canvas.take_entered()).or_else(|| self.inspector.take_entered());
        if let (Some(address), Some(session)) = (entered, &mut self.session) {
            match session.enter(&address) {
                Ok(()) => view(&mut self.canvas, &mut self.inspector, session),
                Err(why) => self.canvas.refuse(why),
            }
            ui.ctx().request_repaint();
        }
        // After the side area and the canvas are drawn, so a box that had focus there saw it go.
        if let Some(tab) = tab {
            self.side.choose(tab, self.session.is_some());
            ui.ctx().request_repaint();
        }
        if self.canvas.take_picked() {
            self.side.inspect();
            ui.ctx().request_repaint();
        }
        if !empty {
            // Over the canvas's lower corner: the canvas's own head sits at the top of the same
            // panel, and the controls and inspector panels stay uncovered.
            if let Some(name) = held_swap::show(ui.ctx(), &self.held, gestures.response.rect) {
                self.open(&name, ui.ctx());
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::tests::two_devices;
    use crate::config::test_support::TempConfig;
    use crate::engine::Level;

    /// The config `main` starts its engine with for `args`, or the engine it reports instead.
    fn started(args: &[&str], swap_hold: Option<SwapHold>) -> (Option<EngineConfig>, Engine) {
        let args = Args::parse_from(args);
        let temp = TempConfig::new();
        let mut audio = AudioSettings::load_with(temp.dir(), two_devices);
        let mut config = None;
        let launch = Launch {
            roots: LibraryRoots::default(),
            ..Launch::of(&args)
        };
        let engine = start(&launch, &mut audio, swap_hold, |asked| {
            config = Some(asked);
            Engine::idle()
        });
        (config, engine)
    }

    #[test]
    fn the_engine_started_at_launch_holds_what_the_launch_says() {
        let hold = reuben_native::engine_channel::SwapHold::new(|_| true, || false);
        let (config, _) = started(&["reuben-editor", "instrument.json"], Some(hold));
        assert!(config.expect("an engine starts").swap_hold.is_some());
    }

    #[test]
    fn a_launch_open_the_server_refuses_holds_nothing() {
        use reuben_api::engine::{open_instrument, OpenInstrument};
        use reuben_mcp::EngineLink;
        use reuben_native::engine::RunningEngine;
        use reuben_native::test_support::{start_headless, within};

        use crate::engine::test_support::{silent, HANG_SECS};
        use crate::session::test_support::Scratch;

        within(HANG_SECS, || {
            let scratch = Scratch::new("main_launch_refused");
            let lib = scratch.library();
            let held = HeldSwaps::new(|| {});
            let mut engine = Engine::start_with(
                EngineConfig {
                    swap_hold: Some(held.swap_hold()),
                    ..silent(&lib)
                },
                start_headless,
            );
            let missing = lib.join("missing.json");
            assert!(launched(&missing, &mut engine, &held, || {}).is_err());

            let addr = (engine.running())
                .and_then(RunningEngine::engine_addr)
                .expect("the engine-channel server bound");
            let link = EngineLink::new(addr.to_string(), None);
            let opened = open_instrument(
                &OpenInstrument {
                    name: lib.join("groovebox.json").display().to_string(),
                    expect: None,
                },
                link.channel(),
            )
            .expect("the open reached the engine")
            .output;
            assert_eq!(opened.held, None, "nothing is open to hold it for");
            assert_eq!(held.pending(), None);
            engine.shutdown();
        });
    }

    #[test]
    fn a_close_is_followed_only_while_the_server_has_nothing_open() {
        use reuben_native::test_support::{start_headless, within};

        use crate::engine::test_support::{config, library, HANG_SECS};

        within(HANG_SECS, || {
            let mut engine = Engine::start_with(config(library("groovebox.json")), start_headless);
            let channel = || engine.channel();
            let opened = Event::Opened {
                name: library("groovebox.json").display().to_string(),
                hash: "h".to_string(),
            };
            assert!(
                !left_closed(&[Event::Closed], &channel),
                "a late close while an instrument is open"
            );
            channel()
                .expect("the engine runs")
                .close(None)
                .expect("closed");
            assert!(left_closed(&[Event::Closed], &channel));
            assert!(!left_closed(&[Event::Closed, opened.clone()], &channel));
            assert!(left_closed(&[opened, Event::Closed], &channel));
            assert!(!left_closed(&[], &channel));
            engine.shutdown();
        });
    }

    #[test]
    fn an_attached_launch_starts_its_own_engine_as_one_without_attach_would() {
        let args = Args::parse_from([
            "reuben-editor",
            "--attach",
            "127.0.0.1:9124",
            "--token",
            "s3cret",
            "--instrument-root",
            "/somewhere",
        ]);
        let launch = Launch::of(&args);
        assert_eq!(
            launch.flags.token, None,
            "the attach token is not the local server's"
        );
        assert_eq!(
            launch.roots,
            Args::parse_from(["reuben-editor", "--instrument-root", "/somewhere"])
                .instrument_root
                .roots(),
            "the library root is kept"
        );
    }

    #[test]
    fn headless_is_refused() {
        let error = Args::checked(Args::try_parse_from([
            "reuben-editor",
            "--headless",
            "instrument.json",
        ]))
        .err()
        .expect("--headless is refused");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(
            error.to_string().contains("reuben play --headless"),
            "{error}"
        );
    }

    #[test]
    fn no_instrument_starts_a_silent_engine() {
        for args in [
            &["reuben-editor"][..],
            &["reuben-editor", "instrument.json"],
        ] {
            let (config, engine) = started(args, None);
            let config = config.expect("an engine starts");
            assert_eq!(config.instrument, Instrument::Silent, "{args:?}");
            assert!(engine.report().is_empty());
        }
    }

    #[test]
    fn a_bad_io_map_is_reported_not_started() {
        let args = [
            "reuben-editor",
            "--io-map",
            "does-not-exist.json",
            "instrument.json",
        ];
        let (config, engine) = started(&args, None);
        assert!(config.is_none());
        assert_eq!(engine.report().len(), 1);
        assert_eq!(engine.report()[0].level, Level::Error);
        assert!(engine.report()[0]
            .text
            .starts_with("io-map does-not-exist.json"));
    }
}
