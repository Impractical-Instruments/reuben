//! What the File menu does: open an instrument from the server's library, create a new one, or
//! reopen a recent one. Whichever is chosen, [`open`] has the server open it by name.

mod library;
mod recent;

pub use self::library::stem;

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use eframe::egui;
use reuben_agent_tools::names;
use reuben_api::authoring::{NewInstrument, NewMixer};
use reuben_api::engine::wire::Library;
use reuben_api::engine::{Channel, SwapOutcome};

use self::library::Entry;
use self::recent::Recent;
use crate::config::ConfigDir;
use crate::edit::{self, Verb};
use crate::engine::Engine;
use crate::session::Session;
use crate::strip::Strip;
use crate::theme;

/// What the Open dialog says while there is no server to list the library.
pub const NO_ENGINE: &str = "No engine is running, so there is no library to list.";

/// How long a fetch that failed stands before an engine that answers is asked again: an attached
/// editor started before its engine, or one whose engine restarted, recovers without being asked
/// every frame.
const REFETCH_AFTER: Duration = Duration::from_secs(1);

/// How tall the Open dialog's list may grow before it scrolls, in points: about ten instruments.
const LIST_HEIGHT: f32 = 400.0;

/// What the undo history says after a restart dropped it.
pub const RESTARTED: &str = "Undo history cleared: the engine restarted.";

/// Have `engine`'s server open the instrument it names `name`, unloading whatever played, and open
/// a session on its tree. A document that does not load still opens, playing nothing until it
/// does. `Err` says why nothing was opened: no engine runs, the server
/// does not offer `name`, or it held or refused the open.
///
/// `wake` is called from another thread whenever the session has news off the UI thread.
pub fn open(
    name: &str,
    engine: &Engine,
    wake: impl Fn() + Send + Sync + 'static,
) -> Result<Session, String> {
    let Some(channel) = engine.channel() else {
        return Err(format!("{name} was not opened: no engine is running"));
    };
    match channel.open(name.to_string(), None) {
        // A report that is not ok either opened a document that does not load, or opened nothing.
        Ok(SwapOutcome::Installed(report)) if !report.report.ok && !is_open(&channel, name) => {
            let why: Vec<String> = (report.report.errors.into_iter())
                .map(|e| e.message)
                .collect();
            return Err(format!("{name} was not opened: {}", why.join("; ")));
        }
        Ok(SwapOutcome::Installed(_)) => {}
        Ok(SwapOutcome::Conflict(conflict)) => {
            return Err(format!(
                "{name} was not opened: what plays changed meanwhile (now {})",
                conflict.actual
            ))
        }
        Ok(SwapOutcome::Held(held)) => {
            return Err(format!(
                "{name} was not opened: the engine is holding it to ask first; {} plays on",
                held.playing.as_deref().unwrap_or("nothing")
            ))
        }
        Ok(SwapOutcome::Refused(why)) => return Err(format!("{name} was not opened: {why}")),
        Err(e) => return Err(format!("{name} was not opened: {e}")),
    }
    Ok(Session::open(name, &|| engine.channel()).with_wake(wake))
}

/// Have `engine`'s server close `name`, the instrument it has open, so it plays nothing and the
/// engine keeps running. `Err` says why it was not closed: no engine runs,
/// or the server could not install the silence.
pub fn close(name: &str, engine: &Engine) -> Result<(), String> {
    let Some(channel) = engine.channel() else {
        return Err(format!("{name} was not closed: no engine is running"));
    };
    let why = match channel.close(None) {
        Ok(SwapOutcome::Installed(report)) if report.report.ok => return Ok(()),
        Ok(SwapOutcome::Installed(report)) => (report.report.errors.into_iter())
            .map(|e| e.message)
            .collect::<Vec<_>>()
            .join("; "),
        Ok(SwapOutcome::Conflict(conflict)) => {
            format!("what plays changed meanwhile (now {})", conflict.actual)
        }
        Ok(SwapOutcome::Held(held)) => format!("the engine held it ({})", held.requested),
        Ok(SwapOutcome::Refused(why)) => why,
        Err(e) => e.to_string(),
    };
    Err(format!("{name} was not closed: {why}"))
}

/// Whether `channel`'s server has `name` open.
fn is_open(channel: &Channel, name: &str) -> bool {
    (channel.get_document()).is_ok_and(|document| document.source.as_deref() == Some(name))
}

/// The second half of "Open File…", once the dialog has answered `path`: offer its directory to
/// `engine`'s server, and return the name to [`open`] it by.
pub fn offer_file(path: &Path, engine: &mut Engine) -> String {
    let name = name_of(path);
    if let Some(dir) = Path::new(&name).parent() {
        engine.offer_dir(dir);
    }
    name
}

/// The name the server gives the instrument at `path` once it plays it: the path made absolute
/// against the working directory with `.` and `..` folded by text, which is how the server lists
/// it and how an open by that spelling records it.
pub fn name_of(path: &Path) -> String {
    crate::names::lexical(path).display().to_string()
}

/// Bring `engine` up to what it has installed, and clear the session's undo history after a restart
/// (a change of device profile), since the new server holds none of its states. A Swap that changes
/// the input width is no restart: the engine reopens its input stream itself. Called every frame;
/// answers whether the engine restarted.
pub fn follow(session: &mut Session, engine: &mut Engine) -> bool {
    engine.follow_installed();
    let restarted = engine.take_restarted();
    if restarted {
        session.forget_undo(RESTARTED);
    }
    restarted
}

/// Have `channel`'s server write a new, valid instrument document at `source`, named `name`.
/// Refused when a document is already there, when the server does not offer `source`, and while
/// no engine is running.
pub fn create(
    source: &str,
    name: &str,
    channel: &dyn Fn() -> Option<Channel>,
) -> Result<(), String> {
    let verb = Verb::of(
        names::NEW_INSTRUMENT,
        &NewInstrument {
            source: source.to_string(),
            name: name.to_string(),
        },
    );
    made(verb, channel)
}

/// [`create`], making an empty mixer and its mixer surface in place of a plain instrument.
pub fn create_mixer(
    source: &str,
    name: &str,
    channel: &dyn Fn() -> Option<Channel>,
) -> Result<(), String> {
    let verb = Verb::of(
        names::NEW_MIXER,
        &NewMixer {
            source: source.to_string(),
            name: Some(name.to_string()),
        },
    );
    made(verb, channel)
}

/// Call `verb`, which makes a new document, on `channel`'s server: why it was not made, if it was
/// not.
fn made(verb: Verb, channel: &dyn Fn() -> Option<Channel>) -> Result<(), String> {
    let made = edit::call(channel, verb).map_err(|refusal| refusal.message)?;
    if made.written {
        return Ok(());
    }
    Err(made
        .report
        .errors
        .into_iter()
        .map(|e| e.message)
        .collect::<Vec<_>>()
        .join("; "))
}

/// The source and instrument name a new instrument typed as `typed` gets in `dir`, one of the
/// server's `Library::dirs`: `<dir>/<typed>.json`, named `typed`. `None` for a name that would
/// reach outside `dir`, so no dialog can make one the server does not offer.
pub fn new_source(dir: &str, typed: &str) -> Option<(String, String)> {
    let typed = typed.trim();
    let name = typed.strip_suffix(".json").unwrap_or(typed);
    let outside = name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']);
    if outside {
        return None;
    }
    let source = Path::new(dir).join(format!("{name}.json"));
    Some((source.display().to_string(), name.to_string()))
}

/// What the File menu or one of its dialogs chose to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Open the instrument the server names this.
    Open(String),
    /// Open the file the "Open File…" dialog picked, once its directory is offered.
    OpenFile(PathBuf),
}

/// A dialog the File menu opens, drawn over the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    NewInstrument,
    NewMixer,
    Open,
}

/// What the File menu opens and makes: the server's library, the recent list, and the dialogs.
pub struct Files {
    /// Fetched while the File menu or a dialog is showing, so an instrument named on the command
    /// line does not wait on the server reading the whole library.
    library: Option<Result<Library, String>>,
    fetching: Option<Receiver<Result<Library, String>>>,
    /// The server's `list instruments`, which a recent name must be among to open.
    offered: Option<Result<Vec<String>, String>>,
    listing: Option<Receiver<Result<Vec<String>, String>>>,
    recent: Recent,
    /// Why the last open or create was refused, for the message strip until it is dismissed.
    error: Option<String>,
    dialog: Option<Dialog>,
    /// Whether the File menu was drawn this frame.
    menu_drawn: bool,
    /// Whether an engine answered when the fetch was last made: with none, nothing is fetched.
    engine: bool,
    /// When the last fetch that failed answered; see [`REFETCH_AFTER`].
    failed_at: Option<Instant>,
    /// The new document's name as typed, and which of the library's dirs it goes in.
    new_name: String,
    new_dir: usize,
    /// What is typed into the Open dialog's filter.
    filter: String,
}

impl Files {
    pub fn new(dir: ConfigDir) -> Self {
        Self {
            library: None,
            fetching: None,
            offered: None,
            listing: None,
            recent: Recent::load(dir),
            error: None,
            dialog: None,
            menu_drawn: false,
            engine: false,
            failed_at: None,
            new_name: String::new(),
            new_dir: 0,
            filter: String::new(),
        }
    }

    /// Put `name` first among the recent instruments.
    pub fn opened(&mut self, name: &str) {
        self.recent.opened(name);
        self.error = None;
    }

    /// Say, in the message strip, why an instrument was not opened.
    pub fn refused(&mut self, why: String) {
        self.error = Some(why);
    }

    /// Open `dialog` over the window.
    pub fn ask(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
        self.filter.clear();
        self.new_name.clear();
    }

    /// Whether a dialog is showing over the window.
    pub fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// Add what this has to say to `strip`: why the last open was refused, and a recent list that
    /// was not saved.
    pub fn say<'a>(&'a mut self, strip: &mut Strip<'a>, warn: egui::Color32, error: egui::Color32) {
        strip.dismissable(warn, &mut self.recent.warning);
        strip.dismissable(error, &mut self.error);
    }

    /// The recent names, most recent first, each with what choosing it does; see [`Recent::rows`].
    /// Called by the File menu, which is how this learns it is showing.
    pub fn recent_rows(&mut self, embedded: bool) -> Vec<(String, Option<Choice>)> {
        self.menu_drawn = true;
        let offered = match &self.offered {
            Some(Ok(offered)) => Some(offered.as_slice()),
            _ => None,
        };
        (self.recent.rows(offered, embedded).into_iter())
            .map(|(name, choice)| (name.to_string(), choice))
            .collect()
    }

    /// The first of the library's directories, where the OS file dialog starts.
    pub fn first_dir(&self) -> Option<PathBuf> {
        let library = self.library.as_ref()?.as_ref().ok()?;
        library.dirs.first().map(PathBuf::from)
    }

    /// Drop what the last engine's server answered, any answer still on its way, and a refusal it
    /// gave: the next showing asks the engine there is now.
    pub fn forget_engine(&mut self) {
        self.forget_answers();
        self.error = None;
    }

    fn forget_answers(&mut self) {
        self.library = None;
        self.fetching = None;
        self.offered = None;
        self.listing = None;
        self.failed_at = None;
    }

    /// Take in what the server answered while the File menu or a dialog shows, and ask it whatever
    /// is not known yet. Once neither shows, what was learned is dropped, so the next showing asks
    /// again. Called every frame, after the menu is drawn.
    pub fn tick(&mut self, channel: &dyn Fn() -> Option<Channel>, ctx: &egui::Context) {
        let wanted = std::mem::take(&mut self.menu_drawn) || self.dialog.is_some();
        if wanted {
            self.fetch(channel, ctx);
        } else {
            self.forget_answers();
        }
    }

    fn fetch(&mut self, channel: &dyn Fn() -> Option<Channel>, ctx: &egui::Context) {
        self.engine = channel().is_some();
        if let Some(answer) = self.fetching.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.fetching = None;
            if answer.is_err() {
                self.failed_at = Some(Instant::now());
            }
            self.library = Some(answer);
        }
        if let Some(answer) = self.listing.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.listing = None;
            if answer.is_err() {
                self.failed_at = Some(Instant::now());
            }
            self.offered = Some(answer);
        }
        if let (Some(at), true) = (self.failed_at, self.engine) {
            let wait = REFETCH_AFTER.saturating_sub(at.elapsed());
            if wait.is_zero() {
                self.failed_at = None;
                if matches!(self.library, Some(Err(_))) {
                    self.library = None;
                }
                if matches!(self.offered, Some(Err(_))) {
                    self.offered = None;
                }
            } else {
                ctx.request_repaint_after(wait);
            }
        }
        let wake = || {
            let ctx = ctx.clone();
            move || ctx.request_repaint()
        };
        if self.library.is_none() && self.fetching.is_none() {
            self.fetching = channel().map(|channel| library::fetch(channel, wake()));
        }
        if self.offered.is_none() && self.listing.is_none() {
            self.listing = channel().map(|channel| library::offered(channel, wake()));
        }
    }

    /// Draw the open dialog, if there is one, over the window. Returns what it chose to open.
    /// `channel` reaches the server.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        channel: &dyn Fn() -> Option<Channel>,
    ) -> Option<Choice> {
        let dialog = self.dialog?;
        let mut chosen = None;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("file_dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            match dialog {
                Dialog::Open => {
                    theme::section(ui, "Open");
                    self.open_ui(ui, &mut chosen);
                }
                Dialog::NewInstrument | Dialog::NewMixer => {
                    let mixer = dialog == Dialog::NewMixer;
                    theme::section(ui, if mixer { "New mixer" } else { "New instrument" });
                    self.new_ui(ui, mixer, channel, &mut chosen);
                }
            }
            ui.add_space(4.0);
            close = ui.button("Cancel").clicked();
        });
        if modal.should_close() || close || chosen.is_some() || self.dialog != Some(dialog) {
            self.dialog = None;
            self.new_name.clear();
        }
        chosen
    }

    /// A name field and the directories the server lets a new document be made in.
    fn new_ui(
        &mut self,
        ui: &mut egui::Ui,
        mixer: bool,
        channel: &dyn Fn() -> Option<Channel>,
        chosen: &mut Option<Choice>,
    ) {
        let dirs = match &self.library {
            Some(Ok(library)) => library.dirs.clone(),
            _ => Vec::new(),
        };
        if self.new_dir >= dirs.len() {
            self.new_dir = 0;
        }
        let entered = ui
            .horizontal(|ui| {
                let field = theme::field(ui, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_name)
                            .hint_text("name")
                            .desired_width(160.0),
                    )
                });
                if !field.has_focus() && self.new_name.is_empty() {
                    field.request_focus();
                }
                egui::ComboBox::from_id_salt("new_document_dir")
                    .selected_text(dirs.get(self.new_dir).map(String::as_str).unwrap_or("…"))
                    .show_ui(ui, |ui| {
                        for (i, dir) in dirs.iter().enumerate() {
                            ui.selectable_value(&mut self.new_dir, i, dir);
                        }
                    });
                field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
            })
            .inner;
        let named = (dirs.get(self.new_dir)).and_then(|dir| new_source(dir, &self.new_name));
        if !self.engine {
            ui.weak(NO_ENGINE);
        }
        let create_it = ui
            .add_enabled(named.is_some(), egui::Button::new("Create"))
            .clicked();
        let (true, Some((source, name))) = (create_it || (entered && named.is_some()), named)
        else {
            return;
        };
        let made = match mixer {
            true => create_mixer(&source, &name, channel),
            false => create(&source, &name, channel),
        };
        match made {
            Ok(()) => {
                self.new_name.clear();
                *chosen = Some(Choice::Open(source));
            }
            Err(e) => {
                self.error = Some(format!("{source}: {e}"));
                self.dialog = None;
            }
        }
    }

    /// The library's instruments, filtered by what is typed above them.
    fn open_ui(&mut self, ui: &mut egui::Ui, chosen: &mut Option<Choice>) {
        theme::field(ui, |ui| {
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("filter"))
        });
        let library = match &self.library {
            Some(Ok(library)) => library,
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                return;
            }
            None if !self.engine => {
                ui.weak(NO_ENGINE);
                return;
            }
            None => {
                ui.weak("Reading the library…");
                return;
            }
        };
        if library.instruments.is_empty() {
            ui.weak("The server offers no instruments.");
        }
        let filter = self.filter.trim().to_lowercase();
        egui::ScrollArea::vertical()
            .max_height(LIST_HEIGHT)
            .show(ui, |ui| {
                for entry in library.instruments.iter().map(Entry::from) {
                    if !entry.label().to_lowercase().contains(&filter) {
                        continue;
                    }
                    let button = theme::choice(ui, entry.error.is_none(), &entry.label());
                    let about = |ui: &mut egui::Ui| {
                        if let Some(e) = &entry.error {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        }
                        if let Some(description) = &entry.description {
                            ui.label(description);
                        }
                        ui.weak(entry.name.as_str());
                    };
                    let button = button.on_hover_ui(about).on_disabled_hover_ui(about);
                    if button.clicked() {
                        *chosen = Some(Choice::Open(entry.name.clone()));
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use reuben_api::authoring::{AddInstrumentInterfaceInput, SetInstrumentName};
    use reuben_api::engine::{open_instrument, Installed, OpenInstrument};
    use reuben_native::engine::{EngineConfig, Instrument, RunningEngine, StartError};
    use reuben_native::profile::DeviceProfile;
    use reuben_native::test_support::{start_headless, within};

    use super::*;
    use crate::config::test_support::TempConfig;
    use crate::engine::test_support::{silent, HANG_SECS};
    use crate::session::test_support::Scratch;
    use crate::session::{Direction, Status};

    /// The headless engine on ephemeral loopback ports, so parallel tests never collide.
    fn headless(mut config: EngineConfig) -> Result<RunningEngine, StartError> {
        config.osc_in = Some("127.0.0.1:0".to_string());
        config.engine_addr = Some("127.0.0.1:0".to_string());
        start_headless(config)
    }

    /// A document cut off mid-node: it does not parse.
    const BROKEN: &str = r#"{"format_version":3,"instrument":"t","nodes":[{"#;

    /// The engine the standalone editor launches: nothing open, the library rooted at `lib`.
    fn launched(lib: &Path) -> Engine {
        Engine::start_with(silent(lib), headless)
    }

    fn name(path: &Path) -> String {
        path.display().to_string()
    }

    /// [`open`] of `path`'s name, which must open.
    fn opened(path: &Path, engine: &Engine) -> Session {
        open(&name(path), engine, || {}).expect("the server opens it")
    }

    /// The server's open instrument and the hash of what plays; empty while nothing does.
    fn playing(engine: &Engine) -> (Option<String>, String) {
        let channel = engine.channel().expect("an engine is running");
        let document = channel.get_document().expect("the engine answers");
        (document.source, document.content_hash)
    }

    fn plays(engine: &Engine) -> Option<String> {
        let (source, hash) = playing(engine);
        source.filter(|_| !hash.is_empty())
    }

    /// Assert `session` reads what it opened as playing.
    fn swapped_in(session: &mut Session, engine: &Engine) {
        session.refresh(&|| engine.channel());
        assert_eq!(session.status(), &Status::Current);
    }

    fn library_of(engine: &Engine) -> Library {
        let channel = engine.channel().expect("an engine is running");
        library::fetch(channel, || {})
            .recv_timeout(Duration::from_secs(HANG_SECS))
            .expect("the worker answers")
            .expect("the server reads its library")
    }

    #[test]
    fn opening_by_name_plays_it() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_by_name");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            assert_eq!(playing(&engine), (None, String::new()));
            let groovebox = (library_of(&engine).instruments.iter())
                .map(Entry::from)
                .find(|e| e.title == "groovebox")
                .expect("the library has groovebox");

            let session = open(&groovebox.name, &engine, || {}).expect("opened");
            assert_eq!(session.status(), &Status::Current);
            assert_eq!(session.top(), groovebox.name);
            assert_eq!(plays(&engine), Some(groovebox.name.clone()));
            engine.shutdown();
        });
    }

    #[test]
    fn a_name_the_server_does_not_offer_is_refused() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_not_offered");
            let lib = scratch.library();
            let elsewhere = scratch.path("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let outside = elsewhere.join("mine.json");
            std::fs::copy(lib.join("default.json"), &outside).unwrap();
            let mut engine = launched(&lib);
            let first = opened(&lib.join("groovebox.json"), &engine);

            let why = open(&name(&outside), &engine, || {})
                .err()
                .expect("refused");
            assert!(why.contains("not offered"), "{why}");
            assert_eq!(
                plays(&engine),
                Some(first.top().to_string()),
                "what played plays on"
            );

            engine.shutdown();
        });
    }

    #[test]
    fn opening_with_no_engine_running_is_refused() {
        let engine = Engine::not_started("io-map does-not-exist.json: no such file");
        let why = open("/lib/default.json", &engine, || {})
            .err()
            .expect("refused");
        assert!(why.contains("no engine is running"), "{why}");
    }

    #[test]
    fn opening_with_an_engine_running_swaps_the_new_instrument_in() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_second");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let first = lib.join("default.json");
            let _first = opened(&first, &engine);
            let second = lib.join("groovebox.json");
            let mut session = opened(&second, &engine);
            swapped_in(&mut session, &engine);
            assert_eq!(plays(&engine), Some(name(&second)));

            follow(&mut session, &mut engine);
            assert_eq!(engine.instrument(), Some(&Instrument::Path(second.clone())));
            engine.shutdown();
        });
    }

    #[test]
    fn the_engine_follows_what_a_sidecar_opened_not_the_file_the_session_had_open() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_sidecar_open");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let mut session = opened(&lib.join("default.json"), &engine);
            let other = lib.join("groovebox.json");
            let answer = open_instrument(
                &OpenInstrument {
                    name: name(&other),
                    expect: None,
                },
                &engine.channel().expect("running"),
            )
            .expect("the open reached the engine");
            assert!(answer.output.report.report.ok, "{}", answer.summary);

            follow(&mut session, &mut engine);
            assert_eq!(engine.instrument(), Some(&Instrument::Path(other.clone())));
            assert_eq!(plays(&engine), Some(name(&other)));
            engine.shutdown();
        });
    }

    fn errors(engine: &Engine) -> Vec<String> {
        (engine.report().iter())
            .filter(|line| line.level == crate::engine::Level::Error)
            .map(|line| line.text.clone())
            .collect()
    }

    /// The input channels the engine has installed, once nothing holds the Coordinator: the
    /// engine's own threads hold it briefly after every Swap.
    fn installed_inputs(engine: &Engine) -> usize {
        let running = engine.running().expect("the engine runs");
        let deadline = Instant::now() + Duration::from_secs(HANG_SECS);
        loop {
            if let Installed::Known { input_channels, .. } = running.installed() {
                return input_channels;
            }
            assert!(Instant::now() < deadline, "the Coordinator stays busy");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_edit_that_changes_the_input_width_keeps_undo_and_does_not_restart() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_input_width");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let addr = engine.running().and_then(RunningEngine::engine_addr);
            let mut session = opened(&lib.join("default.json"), &engine);
            assert_eq!(installed_inputs(&engine), 0);

            let source = session.top().to_string();
            let edit = crate::edit::write(&mut session, &|| engine.channel(), &source, |expect| {
                Verb::of(
                    names::ADD_INSTRUMENT_INTERFACE_INPUT,
                    &AddInstrumentInterfaceInput {
                        source: source.clone(),
                        name: "mic".to_string(),
                        type_name: "f32_buffer".to_string(),
                        channel: Some(0),
                        expect,
                        ..Default::default()
                    },
                )
            })
            .expect("the verb ran");
            assert!(edit.written, "{:?}", edit.report);
            assert_eq!(installed_inputs(&engine), 1);

            follow(&mut session, &mut engine);
            assert_eq!(
                engine.running().and_then(RunningEngine::engine_addr),
                addr,
                "the same server runs"
            );
            assert_eq!(session.undo().note(), None);
            assert!(session.undo().next(Direction::Undo).is_some());

            // Undo is itself a Swap back to no input channels, served by the history that survived.
            let restored =
                crate::edit::restore(&mut session, &|| engine.channel(), Direction::Undo);
            assert!(
                !matches!(restored, crate::edit::Restored::Nothing),
                "{restored:?}"
            );
            assert_eq!(installed_inputs(&engine), 0);
            follow(&mut session, &mut engine);
            assert_eq!(engine.running().and_then(RunningEngine::engine_addr), addr);
            assert_eq!(session.undo().note(), None);
            assert!(session.undo().next(Direction::Redo).is_some());
            engine.shutdown();
        });
    }

    /// Rename the instrument `session` has open, through the server, so its undo has a step.
    fn rename(session: &mut Session, engine: &Engine) {
        let source = session.top().to_string();
        let channel = || engine.channel();
        let edit = crate::edit::write(session, &channel, &source, |expect| {
            Verb::of(
                names::SET_INSTRUMENT_NAME,
                &SetInstrumentName {
                    source: source.clone(),
                    name: "renamed".to_string(),
                    expect,
                },
            )
        })
        .expect("the verb ran");
        assert!(edit.written, "{:?}", edit.report);
        assert!(session.undo().next(Direction::Undo).is_some());
    }

    #[test]
    fn an_undo_after_opening_another_instrument_does_not_touch_the_first() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_undo");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let first = lib.join("default.json");
            let mut session = opened(&first, &engine);
            rename(&mut session, &engine);
            let edited = std::fs::read(&first).unwrap();

            let mut session = opened(&lib.join("groovebox.json"), &engine);
            assert!(session.undo().next(Direction::Undo).is_none());
            let channel = || engine.channel();
            let restored = crate::edit::restore(&mut session, &channel, Direction::Undo);
            assert!(
                matches!(restored, crate::edit::Restored::Nothing),
                "{restored:?}"
            );
            assert_eq!(
                std::fs::read(&first).unwrap(),
                edited,
                "the first file is left as it is"
            );
            engine.shutdown();
        });
    }

    #[test]
    fn a_restart_clears_undo_and_says_so() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_restart_undo");
            let lib = scratch.library();
            let elsewhere = scratch.path("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let mut engine = launched(&lib);
            engine.offer_dir(&elsewhere);
            let top = lib.join("default.json");
            let mut session = opened(&top, &engine);
            rename(&mut session, &engine);

            engine.restart_with(DeviceProfile::default(), headless);
            follow(&mut session, &mut engine);
            assert!(session.undo().next(Direction::Undo).is_none());
            assert_eq!(session.undo().note(), Some(RESTARTED));
            assert_eq!(
                plays(&engine),
                Some(name(&top)),
                "the open name plays again"
            );
            assert!(
                library_of(&engine).dirs.contains(&name(&elsewhere)),
                "the restarted server offers what the last one did"
            );
            engine.shutdown();
        });
    }

    #[test]
    fn a_restart_with_a_document_that_does_not_load_open_opens_it_again() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_restart_broken");
            let lib = scratch.library();
            let broken = lib.join("broken.json");
            std::fs::write(&broken, BROKEN).unwrap();
            let mut engine = launched(&lib);
            let _session = opened(&broken, &engine);

            engine.restart_with(DeviceProfile::default(), headless);
            assert!(engine.running().is_some(), "{:?}", engine.report());
            assert_eq!(errors(&engine), Vec::<String>::new());
            assert_eq!(playing(&engine), (Some(name(&broken)), String::new()));
            engine.shutdown();
        });
    }

    #[test]
    fn a_name_typed_for_a_new_instrument_stays_in_the_dir_chosen() {
        assert_eq!(
            new_source("/lib", "pad"),
            Some(("/lib/pad.json".to_string(), "pad".to_string()))
        );
        assert_eq!(
            new_source("/lib", " pad.json "),
            Some(("/lib/pad.json".to_string(), "pad".to_string()))
        );
        for outside in [
            "", "  ", ".", "..", "../pad", "sub/pad", "sub\\pad", "/etc/pad",
        ] {
            assert_eq!(new_source("/lib", outside), None, "{outside:?}");
        }
    }

    #[test]
    fn a_new_instrument_is_created_in_an_offered_dir_and_opened() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_new");
            let lib = scratch.library();
            // A cold start: nothing is open.
            let mut engine = launched(&lib);
            let dirs = library_of(&engine).dirs;
            let (source, made) = new_source(&dirs[0], "my-synth").expect("a name in the dir");

            create(&source, &made, &|| engine.channel()).expect("created");
            let mut session = open(&source, &engine, || {}).expect("opened");
            swapped_in(&mut session, &engine);
            let top = session.tree().top().read.as_ref().expect("it reads");
            assert_eq!(top.instrument, "my-synth");
            assert!(top.report.ok, "{:?}", top.report.errors);
            assert_eq!(plays(&engine), Some(source));
            engine.shutdown();
        });
    }

    #[test]
    fn creating_over_an_existing_document_is_refused_and_leaves_it() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_new_exists");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let path = lib.join("default.json");
            let before = std::fs::read(&path).expect("read");
            assert!(create(&name(&path), "default", &|| engine.channel()).is_err());
            assert_eq!(std::fs::read(&path).expect("read"), before);
            engine.shutdown();
        });
    }

    #[test]
    fn creating_with_no_engine_running_is_refused_and_writes_nothing() {
        let scratch = Scratch::new("file_new_no_engine");
        let path = scratch.path("my-synth.json");
        assert!(create(&name(&path), "my-synth", &|| None).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_recent_file_reopens_into_the_engine() {
        within(HANG_SECS, || {
            let temp = TempConfig::new();
            let scratch = Scratch::new("file_recent");
            let lib = scratch.library();
            let mut files = Files::new(temp.dir());
            files.opened(&name(&lib.join("default.json")));

            let files = Files::new(temp.dir());
            let recent = files.recent.names()[0].clone();
            let mut engine = launched(&lib);
            let session = open(&recent, &engine, || {}).expect("opened");
            assert_eq!(session.status(), &Status::Current);
            assert_eq!(plays(&engine), Some(recent));
            engine.shutdown();
        });
    }

    #[test]
    fn an_instrument_that_does_not_load_opens_silent_and_plays_once_fixed() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_unloadable");
            let lib = scratch.library();
            let path = lib.join("broken.json");
            std::fs::write(&path, BROKEN).unwrap();
            let mut engine = launched(&lib);
            let mut session = opened(&path, &engine);
            assert!(
                matches!(session.status(), Status::Held(_)),
                "{:?}",
                session.status()
            );
            assert_eq!(playing(&engine), (Some(name(&path)), String::new()));

            // Fixed outside the editor: the server follows the write and plays it.
            std::fs::copy(lib.join("default.json"), &path).unwrap();
            let deadline = Instant::now() + Duration::from_secs(HANG_SECS);
            while plays(&engine).is_none() {
                assert!(Instant::now() < deadline, "the fixed file never played");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(plays(&engine), Some(name(&path)));
            swapped_in(&mut session, &engine);
            engine.shutdown();
        });
    }

    #[test]
    fn open_file_offers_its_directory_then_opens_it() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_open_file");
            let lib = scratch.library();
            let elsewhere = scratch.path("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let path = elsewhere.join("mine.json");
            std::fs::copy(lib.join("groovebox.json"), &path).unwrap();
            let mut engine = launched(&lib);
            assert!(
                open(&name(&path), &engine, || {}).is_err(),
                "not offered yet"
            );

            let offered = offer_file(&path, &mut engine);
            assert_eq!(offered, name(&path));
            let session = open(&offered, &engine, || {}).expect("opened");
            assert_eq!(session.status(), &Status::Current);
            assert_eq!(plays(&engine), Some(offered));
            assert!(library_of(&engine).dirs.contains(&name(&elsewhere)));
            engine.shutdown();
        });
    }

    #[test]
    fn a_dot_dot_path_is_named_as_the_library_and_the_server_name_it() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_dot_dot");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let path = lib.join("voices").join("..").join("groovebox.json");
            let offered = offer_file(&path, &mut engine);
            let listed = (library_of(&engine).instruments.into_iter())
                .map(|entry| entry.name)
                .find(|listed| listed.ends_with("groovebox.json"))
                .expect("the library lists groovebox");
            assert_eq!(offered, listed);
            let session = open(&offered, &engine, || {}).expect("opened");
            assert_eq!(session.top(), listed);
            assert_eq!(plays(&engine), Some(listed));
            engine.shutdown();
        });
    }

    /// An attached editor started before the engine: the first fetch fails, and the menu asks
    /// again once an engine answers, though not more than once per [`REFETCH_AFTER`].
    #[test]
    fn a_failed_fetch_is_asked_again_once_an_engine_answers() {
        within(HANG_SECS, || {
            let temp = TempConfig::new();
            let scratch = Scratch::new("file_refetch");
            let lib = scratch.library();
            let ctx = egui::Context::default();
            let mut files = Files::new(temp.dir());
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = gone.local_addr().unwrap().to_string();
            drop(gone);
            let dead = move || {
                Some(Channel::new(reuben_api::engine::TcpTransport::new(
                    addr.clone(),
                    Duration::from_millis(200),
                )))
            };
            let deadline = Instant::now() + Duration::from_secs(HANG_SECS);
            while !matches!(files.library, Some(Err(_))) || !matches!(files.offered, Some(Err(_))) {
                assert!(Instant::now() < deadline, "the fetch never failed");
                files.fetch(&dead, &ctx);
                std::thread::sleep(Duration::from_millis(5));
            }

            let mut engine = launched(&lib);
            let live = || engine.channel();
            files.fetch(&live, &ctx);
            assert!(matches!(files.library, Some(Err(_))), "asked again at once");
            files.failed_at = files.failed_at.map(|at| at - REFETCH_AFTER);
            while !matches!(files.library, Some(Ok(_))) || !matches!(files.offered, Some(Ok(_))) {
                assert!(Instant::now() < deadline, "never fetched again");
                files.fetch(&live, &ctx);
                std::thread::sleep(Duration::from_millis(5));
            }
            engine.shutdown();
        });
    }

    #[test]
    fn the_instrument_root_reaches_both_the_files_and_the_engine() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_root");
            let lib = scratch.library();
            // Its voice is found only under the library root, not beside it.
            let elsewhere = scratch.path("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let path = elsewhere.join("mine.json");
            std::fs::copy(lib.join("default.json"), &path).unwrap();

            let mut engine = Engine::start_with(silent(&lib), |config| {
                assert_eq!(config.instrument_root.as_deref(), Some(lib.as_path()));
                headless(config)
            });
            let offered = offer_file(&path, &mut engine);
            let session = open(&offered, &engine, || {}).expect("opened");
            assert_eq!(session.status(), &Status::Current);
            assert!(
                session.tree().documents().iter().all(|d| d.read.is_ok()),
                "the voice resolved from the root"
            );
            assert_eq!(plays(&engine), Some(name(&path)));
            engine.shutdown();
        });
    }

    #[test]
    fn a_second_instrument_that_does_not_load_is_opened_with_nothing_playing() {
        within(HANG_SECS, || {
            let scratch = Scratch::new("file_second_broken");
            let lib = scratch.library();
            let mut engine = launched(&lib);
            let _first = opened(&lib.join("default.json"), &engine);

            let broken = lib.join("broken.json");
            std::fs::write(&broken, BROKEN).unwrap();
            let session = opened(&broken, &engine);
            assert!(
                matches!(session.status(), Status::Held(_)),
                "{:?}",
                session.status()
            );
            assert_eq!(playing(&engine), (Some(name(&broken)), String::new()));
            engine.shutdown();
        });
    }
}
