//! The editor's one write path: every change to a document is a `reuben-api` authoring verb called
//! through [`write`](fn@write), and every return to an earlier state is a restore through
//! [`restore`].

pub mod local_copy;

use std::path::Path;

use reuben_agent_tools::names;
use reuben_api::authoring::{EditResult, Refusal, WrittenBeside};
use reuben_api::engine::{CallOutcome, Channel, ChannelError, ENGINE_UNREACHABLE};
use serde::Serialize;

use crate::feedback::Feedback;
use crate::session::{Direction, Session, Step};

/// One authoring verb as the server's `call` takes it: the roster name and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Verb {
    pub tool: &'static str,
    pub args: serde_json::Value,
}

impl Verb {
    /// `tool`, named from [`mod@names`], with `args`.
    pub fn of<A: Serialize>(tool: &'static str, args: &A) -> Verb {
        Verb {
            tool,
            // Every verb's arguments are plain structs with string keys, which always encode.
            args: serde_json::to_value(args).expect("a verb's arguments encode as JSON"),
        }
    }
}

/// What every edit answers while no engine is running: the server owns the files.
const NO_ENGINE: &str = "no engine is running, so nothing can be edited";

/// Run one authoring verb on the document `source` of the open instrument, through the running
/// engine's `call`.
///
/// `verb` is handed the `expect` to pass: the content hash the session last read for the document,
/// so a write made against a view that `reuben-mcp` has since changed is answered as a conflict
/// instead of landing on a document the user was not looking at.
///
/// `source` is a document's `source` as the session's tree spells it; any other is refused
/// without running `verb`, there being no hash to guard the write with. With no engine running,
/// or one that cannot be reached, the edit is refused.
///
/// A change that is written is one undo step, and clears what could be redone.
///
/// The session reads the tree from the server again before this returns, so it is what the server
/// left, written or not. The next [`Session::poll`] reports the reload. An `Ok` whose `written` is
/// false is a rejected edit or a conflict; its report says which, on the node and port at fault.
/// Either way, and for a verb that could not run, the session holds the [`Feedback`] until an edit
/// lands.
pub fn write(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    verb: impl FnOnce(Option<String>) -> Verb,
) -> Result<EditResult, Refusal> {
    let Some(document) = session.tree().document(source) else {
        return not_a_file(session, source);
    };
    let expect = document.hash().map(str::to_string);
    write_to(session, channel, source, expect, verb)
}

/// [`write`](fn@write), and when the server refuses `verb`, `alone` made in its place, guarded by
/// the same hash: for a `verb` that does more than the user asked, where `alone` is what they did.
///
/// Only a refusal is followed by `alone`. When the answer is lost, `verb` may have been made.
pub fn write_or(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    verb: impl FnOnce(Option<String>) -> Verb,
    alone: impl FnOnce(Option<String>) -> Verb,
) -> Result<EditResult, Refusal> {
    let Some(document) = session.tree().document(source) else {
        return not_a_file(session, source);
    };
    let expect = document.hash().map(str::to_string);
    let mut source = source.to_string();
    let mut result = call_following(session, channel, &mut source, verb(expect.clone()));
    if let Err(Unmade::Refused(_)) = result {
        result = call_following(session, channel, &mut source, alone(expect.clone()));
    }
    finish(session, channel, source, expect, result)
}

/// Why a call made no edit the editor knows of.
enum Unmade {
    /// The server refused the verb, and wrote nothing.
    Refused(Refusal),
    /// No answer that can be read came back, so the verb may have been run.
    Lost(Refusal),
}

impl From<Unmade> for Refusal {
    fn from(unmade: Unmade) -> Refusal {
        match unmade {
            Unmade::Refused(refusal) | Unmade::Lost(refusal) => refusal,
        }
    }
}

/// `verb`'s output from the server. A lost answer reads as
/// [`call_tool`](reuben_api::engine::call_tool) words it.
fn output_of(channel: &Channel, verb: Verb) -> Result<serde_json::Value, Unmade> {
    let message = match channel.call(verb.tool, verb.args) {
        Ok(CallOutcome::Called { output, .. }) => return Ok(output),
        Ok(CallOutcome::Refused(message)) => return Err(Unmade::Refused(Refusal { message })),
        Err(ChannelError::Unreachable(_)) => ENGINE_UNREACHABLE.to_string(),
        Err(ChannelError::NoAnswer(message)) => message,
        Err(why) => format!("`{}` could not be run: {why}", verb.tool),
    };
    Err(Unmade::Lost(Refusal { message }))
}

/// Call `verb` on the running engine's server and read its answer as an edit, recording no undo
/// step and leaving the session as it is.
pub fn call(channel: &dyn Fn() -> Option<Channel>, verb: Verb) -> Result<EditResult, Refusal> {
    call_moving(channel, verb).map(|(edit, _)| edit)
}

/// [`call`], and each `(from, to)` the server moved a built-in document to before it wrote: the
/// built-in library is never written, so its documents are copied into the user library first.
pub(crate) fn call_moving(
    channel: &dyn Fn() -> Option<Channel>,
    verb: Verb,
) -> Result<(EditResult, Vec<(String, String)>), Refusal> {
    call_made(channel, verb).map_err(Refusal::from)
}

/// [`call_moving`], telling a refusal from a lost answer.
fn call_made(
    channel: &dyn Fn() -> Option<Channel>,
    verb: Verb,
) -> Result<(EditResult, Vec<(String, String)>), Unmade> {
    let Some(channel) = channel() else {
        return Err(Unmade::Lost(Refusal {
            message: NO_ENGINE.to_string(),
        }));
    };
    let tool = verb.tool;
    let output = output_of(&channel, verb)?;
    let moved = (output.get("moved").and_then(|m| m.as_array()))
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            let field = |key: &str| Some(pair.get(key)?.as_str()?.to_string());
            Some((field("from")?, field("to")?))
        })
        .collect();
    let edit = serde_json::from_value(output).map_err(|e| {
        Unmade::Lost(Refusal {
            message: format!("`{tool}` answered something other than an edit: {e}"),
        })
    })?;
    Ok((edit, moved))
}

/// [`call_moving`], with `session` following the documents the server moved, and `source` moved
/// with them.
fn call_following(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &mut String,
    verb: Verb,
) -> Result<EditResult, Unmade> {
    let (edit, moved) = call_made(channel, verb)?;
    session.follow(&moved);
    if let Some((_, to)) = moved.iter().find(|(from, _)| from == source) {
        *source = to.clone();
    }
    Ok(edit)
}

fn not_a_file(session: &mut Session, source: &str) -> Result<EditResult, Refusal> {
    let refused = Err(Refusal {
        message: format!("{source} is not a file of the open instrument"),
    });
    *session.feedback_mut() = Feedback::of(source, None, &refused);
    refused
}

/// Call `verb` on the server, guarded by `expect`, and record a written change as one undo step
/// from `expect`.
///
/// `source` need not be a file of the session's tree: the open instrument's MIDI map is written
/// here too, `expect` being the hash its own read answered. A write with no `expect` records no
/// step, which is what keeps the edit that creates a file off the stack: the server holds no
/// state of a file from before it existed to restore.
pub fn write_to(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    expect: Option<String>,
    verb: impl FnOnce(Option<String>) -> Verb,
) -> Result<EditResult, Refusal> {
    let mut source = source.to_string();
    let result = call_following(session, channel, &mut source, verb(expect.clone()));
    finish(session, channel, source, expect, result)
}

/// Take in how an edit of `source` guarded by `expect` went: the session's feedback, its undo step
/// when it was written, and the tree read again.
fn finish(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: String,
    expect: Option<String>,
    result: Result<EditResult, Unmade>,
) -> Result<EditResult, Refusal> {
    let result = result.map_err(Refusal::from);
    #[cfg(test)]
    if matches!(&result, Ok(edit) if edit.written) {
        test_support::wrote();
    }
    *session.feedback_mut() = Feedback::of(&source, expect.as_deref(), &result);
    // A written edit landed on `expect`: the guard refuses any other. One to a built-in landed on
    // its copy, which held the built-in's state, so the step restores that state into the copy.
    if let (Ok(edit), Some(before)) = (&result, expect) {
        if edit.written {
            session.undo_mut().record(Step {
                source,
                before,
                after: edit.hash.clone(),
                beside: edit.beside.clone(),
            });
        }
    }
    session.refresh(channel);
    result
}

/// Call each of `verbs` on the server in order, the first guarded by `expect`, each later one by
/// the hash the one before it wrote; stop at the first not written. Record one undo [`Step`] from
/// `expect` to the last written hash, when `expect` is `Some` and any was written.
///
/// One step for the whole chain, with every file the chain wrote beside `source`, is what lets a
/// single undo put back what several verbs changed, and lets a chain stopped part-way undo to where
/// it started. The session holds the [`Feedback`] for the last verb called, reads the tree again as
/// after [`write_to`], and the result is the last verb's. A chain stopped part-way answers the
/// stopping verb's result, an `Err` or `written: false`, while the verbs before it stay written and
/// undo as one step.
pub fn write_chain_to(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    expect: Option<String>,
    verbs: Vec<Box<dyn FnOnce(Option<String>) -> Verb>>,
) -> Result<EditResult, Refusal> {
    let mut guard = expect.clone();
    let mut last_written: Option<String> = None;
    let mut beside: Vec<WrittenBeside> = Vec::new();
    let mut result = Err(Refusal {
        message: "there was nothing to write".to_string(),
    });
    let mut source = source.to_string();
    for verb in verbs {
        result = call_following(session, channel, &mut source, verb(guard.clone()))
            .map_err(Refusal::from);
        *session.feedback_mut() = Feedback::of(&source, guard.as_deref(), &result);
        match &result {
            Ok(edit) if edit.written => {
                #[cfg(test)]
                test_support::wrote();
                guard = Some(edit.hash.clone());
                last_written = guard.clone();
                follow_beside(&mut beside, &edit.beside);
            }
            _ => break,
        }
    }
    if let (Some(before), Some(after)) = (expect, last_written) {
        session.undo_mut().record(Step {
            source,
            before,
            after,
            beside,
        });
    }
    session.refresh(channel);
    result
}

/// Fold the files one verb of a chain wrote beside its own into `beside`, the files the chain has
/// written so far: a file written again keeps the state it had before the chain.
pub(crate) fn follow_beside(beside: &mut Vec<WrittenBeside>, wrote: &[WrittenBeside]) {
    for written in wrote {
        match beside.iter_mut().find(|b| b.source == written.source) {
            Some(held) => held.after.clone_from(&written.after),
            None => beside.push(written.clone()),
        }
    }
}

/// Create the file `source` by calling `verbs` on the server one after another: the first with no
/// `expect`, each later one guarded by the hash the one before it wrote. Stops at the first that is
/// not written, leaving what was written. Answers the last verb's result, and whether any verb was
/// written.
///
/// No undo step is recorded for any of them. The server holds no state of the file from before it
/// existed to restore, so the first cannot be undone, and a step for a later one would undo to a
/// file holding part of what was asked for.
///
/// The session holds the [`Feedback`] for the last verb called, and reads the tree again, as after
/// [`write_to`].
pub fn create(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    verbs: Vec<Verb>,
) -> (Result<EditResult, Refusal>, bool) {
    let mut expect: Option<String> = None;
    let mut result = Err(Refusal {
        message: "there was nothing to write".to_string(),
    });
    let mut landed = false;
    for mut verb in verbs {
        if let (Some(args), Some(expect)) = (verb.args.as_object_mut(), &expect) {
            args.insert("expect".to_string(), expect.clone().into());
        }
        let guard = expect.clone();
        result = call(channel, verb);
        *session.feedback_mut() = Feedback::of(source, guard.as_deref(), &result);
        match &result {
            Ok(edit) if edit.written => {
                #[cfg(test)]
                test_support::wrote();
                landed = true;
                expect = Some(edit.hash.clone());
            }
            _ => break,
        }
    }
    session.refresh(channel);
    (result, landed)
}

/// What one [`restore`] did.
#[derive(Debug)]
pub enum Restored {
    /// There was nothing to undo or redo.
    Nothing,
    /// The file is in the state the step names, and the step has crossed to the other stack.
    Landed,
    /// `file`, the step's own or one it restores beside it, was written by someone else since
    /// the step was recorded and is left as they left it. Nothing was written, and the step stays:
    /// it lands again if the file returns to the state the step expects.
    Conflict { file: String },
    /// The server would not write the state the step names: it no longer validates, a file it
    /// references having changed since, or the file could not be written. Nothing was written, and
    /// the step stays: it lands again once that is put right.
    Rejected { step: Step, result: EditResult },
    /// The server refused the restore, saying `why`: the state the step names is no longer held,
    /// or the file no longer reads as a document. It, and every step behind it in the same
    /// direction — `dropped` in all — are gone.
    Forgotten {
        step: Step,
        dropped: usize,
        why: String,
    },
    /// The restore could not reach the server: no engine is running, or it did not answer. The
    /// step stays, to land once it does.
    Refused { step: Step, why: String },
}

impl Restored {
    /// What to tell the user, when it did not simply land.
    pub fn note(&self, direction: Direction) -> Option<String> {
        let verb = match direction {
            Direction::Undo => "undo",
            Direction::Redo => "redo",
        };
        match self {
            Restored::Nothing | Restored::Landed => None,
            Restored::Conflict { file } => Some(format!(
                "Cannot {verb}: {} was changed outside the editor since, and is left as it is.",
                file_name(file)
            )),
            Restored::Rejected { step, result } => {
                let errors: Vec<_> = (result.report.errors.iter())
                    .chain(&result.pre_existing)
                    .collect();
                let file = file_name(&step.source);
                let mut note = match errors.is_empty() {
                    true => format!("Cannot {verb}: {file} was not written in that state."),
                    false => format!("Cannot {verb}: {file} would not load in that state:"),
                };
                for error in errors {
                    note.push('\n');
                    for at in [&error.node, &error.port].into_iter().flatten() {
                        note.push_str(at);
                        note.push_str(": ");
                    }
                    note.push_str(&error.message);
                }
                for said in &result.notes {
                    note.push('\n');
                    note.push_str(said);
                }
                Some(note)
            }
            Restored::Forgotten { step, dropped, why } => Some(format!(
                "Cannot {verb} {}: {}. {dropped} step(s) dropped.",
                file_name(&step.source),
                why.trim_end_matches('.')
            )),
            Restored::Refused { step, why } => {
                Some(format!("Cannot {verb} {}: {why}", file_name(&step.source)))
            }
        }
    }
}

fn file_name(source: &str) -> String {
    Path::new(source).file_name().map_or_else(
        || source.to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Undo or redo the editor's next step in `direction`: return its file to the state on the far
/// side of it, guarded by the hash on this side, through the server's `restore_instrument`.
///
/// The session reads the tree again before this returns, as after [`write`](fn@write), and holds
/// the outcome's [`note`](Restored::note) for the window to show.
pub fn restore(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    direction: Direction,
) -> Restored {
    let Some(step) = session.undo().next(direction).cloned() else {
        return Restored::Nothing;
    };
    let expect = step.expect(direction).to_string();
    let verb = Verb::of(names::RESTORE_INSTRUMENT, &step.restore(direction));
    let called = match channel() {
        None => Err(NO_ENGINE.to_string()),
        Some(channel) => channel
            .call(verb.tool, verb.args)
            .map_err(|why| why.to_string()),
    };
    let restored = match called {
        Ok(CallOutcome::Called { output, .. }) => {
            match serde_json::from_value::<EditResult>(output) {
                Ok(result) if result.written => {
                    session.undo_mut().crossed(direction);
                    *session.feedback_mut() = None;
                    Restored::Landed
                }
                Ok(result) if result.hash != expect => Restored::Conflict { file: step.source },
                Ok(result) => match result.beside_changed.first().cloned() {
                    Some(file) => Restored::Conflict { file },
                    None => Restored::Rejected { step, result },
                },
                Err(e) => Restored::Refused {
                    step,
                    why: format!("the engine answered something other than an edit: {e}"),
                },
            }
        }
        Ok(CallOutcome::Refused(why)) => {
            let dropped = session.undo_mut().forget(direction);
            Restored::Forgotten { step, dropped, why }
        }
        Err(why) => Restored::Refused { step, why },
    };
    let note = restored.note(direction);
    session.undo_mut().set_note(note);
    session.refresh(channel);
    restored
}

/// [`write`](fn@write), guarded by `expect` rather than by the session's hash of `source` now: for
/// an edit the user began against an earlier read of the document, such as a value held while the
/// file changed under it. A document changed since `expect` is answered as a conflict.
pub fn write_against(
    session: &mut Session,
    channel: &dyn Fn() -> Option<Channel>,
    source: &str,
    expect: String,
    verb: impl FnOnce(Option<String>) -> Verb,
) -> Result<EditResult, Refusal> {
    if session.tree().document(source).is_none() {
        return not_a_file(session, source);
    }
    write_to(session, channel, source, Some(expect), verb)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::cell::Cell;

    thread_local! {
        static WRITES: Cell<usize> = const { Cell::new(0) };
    }

    /// How many edit verbs called through [`write`](super::write) on this thread came back
    /// written: one per call that lands, so a gesture making two calls shows as two.
    pub fn writes() -> usize {
        WRITES.with(Cell::get)
    }

    pub(super) fn wrote() {
        WRITES.with(|w| w.set(w.get() + 1));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use reuben_api::authoring::{
        remove_instrument_interface_input, set_instrument_description, set_instrument_name,
        AddInstrumentInterfaceInput, DescribeInstrumentSurface, ReadInstrument,
        RemoveInstrumentInterfacePipe, SetInstrumentDescription, SetInstrumentInput,
        SetInstrumentName, SetInstrumentSurfaceControl, SurfaceView, WireInstrumentInput,
    };
    use reuben_api::engine::call_tool;
    use reuben_api::surface::{MidiKind, MidiSource, NumberPattern, SurfaceControl, SurfaceKind};
    use reuben_api::FsResolver;
    use reuben_native::test_support::within;
    use serde_json::json;

    use super::*;
    use crate::session::test_support::{Rig, Scratch};
    use crate::session::Status;

    const HANG_SECS: u64 = 60;

    fn set_cutoff(rig: &mut Rig, source: &str, cutoff: f64) -> EditResult {
        let channel = rig.channel_source();
        write(&mut rig.session, &channel, source, |expect| {
            Verb::of(
                names::SET_INSTRUMENT_INPUT,
                &SetInstrumentInput {
                    source: source.to_string(),
                    address: "/filter".to_string(),
                    input: "cutoff".to_string(),
                    value: json!(cutoff),
                    expect,
                },
            )
        })
        .expect("the verb ran")
    }

    fn voice_source(rig: &Rig) -> String {
        rig.session.tree().documents()[1].source.clone()
    }

    #[test]
    fn a_write_against_an_earlier_read_is_one_undo_step_that_restores_that_read() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_against_undo", "default.json");
            let voice = voice_source(&rig);
            let before = (rig.session.tree().document(&voice))
                .and_then(|d| d.hash())
                .expect("the voice reads")
                .to_string();

            let channel = rig.channel_source();
            let edit = write_against(
                &mut rig.session,
                &channel,
                &voice,
                before.clone(),
                |expect| {
                    Verb::of(
                        names::SET_INSTRUMENT_INPUT,
                        &SetInstrumentInput {
                            source: voice.clone(),
                            address: "/filter".to_string(),
                            input: "cutoff".to_string(),
                            value: json!(1500.0),
                            expect,
                        },
                    )
                },
            )
            .expect("the verb ran");
            assert!(edit.written, "{:?}", edit.report);

            let restored = restore(&mut rig.session, &channel, Direction::Undo);
            assert!(matches!(restored, Restored::Landed), "{restored:?}");
            assert_eq!(
                rig.session.tree().document(&voice).and_then(|d| d.hash()),
                Some(before.as_str())
            );
        });
    }

    #[test]
    fn editor_follows_moved_source() {
        within(HANG_SECS, || {
            let mut rig = Rig::builtin("edit_follows_moved", "default.json");
            let builtin_top = rig.top_source();
            let builtin_voice = voice_source(&rig);
            let original = std::fs::read(&builtin_voice).expect("the built-in voice reads");
            let before = (rig.session.tree().document(&builtin_voice))
                .and_then(|d| d.hash())
                .expect("the voice reads")
                .to_string();

            let edit = set_cutoff(&mut rig, &builtin_voice, 1200.0);
            assert!(edit.written, "{:?}", edit.report);
            let user = rig
                .lib
                .parent()
                .expect("the scratch directory")
                .join("user");
            let relative = |source: &str| {
                std::path::Path::new(source)
                    .strip_prefix(&rig.lib)
                    .expect("under the built-in library")
                    .to_path_buf()
            };
            let top_copy = user.join(relative(&builtin_top)).display().to_string();
            let voice_copy = user.join(relative(&builtin_voice)).display().to_string();
            assert_eq!(rig.session.top(), top_copy, "the session follows the copy");
            assert_eq!(rig.session.tree().top().source, top_copy);
            assert!(rig.session.tree().document(&voice_copy).is_some());
            assert_eq!(std::fs::read(&builtin_voice).unwrap(), original);

            let channel = rig.channel_source();
            let undone = restore(&mut rig.session, &channel, Direction::Undo);
            assert!(matches!(undone, Restored::Landed), "{undone:?}");
            assert_eq!(
                rig.session
                    .tree()
                    .document(&voice_copy)
                    .and_then(|d| d.hash()),
                Some(before.as_str()),
                "the one undo step restores the built-in's state into the copy"
            );
            assert_eq!(std::fs::read(&builtin_voice).unwrap(), original);
        });
    }

    #[test]
    fn an_editor_write_to_a_voice_file_is_read_back_before_the_server_says_anything() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_once", "default.json");
            let voice = voice_source(&rig);

            let edit = set_cutoff(&mut rig, &voice, 1200.0);
            assert!(edit.written, "{:?}", edit.report);
            assert_eq!(
                rig.session.tree().document(&voice).and_then(|d| d.hash()),
                Some(edit.hash.as_str()),
                "the session holds what the verb wrote before the server says anything"
            );

            rig.settle();
            assert_eq!(
                rig.session.tree().document(&voice).and_then(|d| d.hash()),
                Some(edit.hash.as_str()),
            );
            assert_eq!(rig.status(), &Status::Current);
        });
    }

    #[test]
    fn a_write_against_a_view_the_sidecar_has_changed_is_a_conflict_and_the_view_catches_up() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_conflict", "default.json");
            let voice = voice_source(&rig);

            // The sidecar's write, which the session has not read yet.
            let theirs = set_instrument_name(
                &SetInstrumentName {
                    source: voice.clone(),
                    name: "renamed-by-the-sidecar".to_string(),
                    expect: None,
                },
                &FsResolver::for_document(&voice).stat_only(),
            )
            .expect("the verb ran")
            .output;
            assert!(theirs.written);

            let ours = set_cutoff(&mut rig, &voice, 1200.0);
            assert!(!ours.written, "{:?}", ours.report);
            assert_eq!(ours.hash, theirs.hash, "nothing of ours landed");
            assert_eq!(
                rig.session.tree().document(&voice).and_then(|d| d.hash()),
                Some(theirs.hash.as_str())
            );

            // The same gesture again is made against what is on disk now.
            let again = set_cutoff(&mut rig, &voice, 1200.0);
            assert!(again.written, "{:?}", again.report);
            rig.settle();
            assert_eq!(rig.status(), &Status::Current);
        });
    }

    #[test]
    fn a_source_the_tree_does_not_hold_is_refused_without_running_the_verb() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_unknown", "default.json");
            let voice = voice_source(&rig);
            let respelled = voice.replace("default-voice.json", "../voices/default-voice.json");
            assert_ne!(respelled, voice);
            let channel = rig.channel_source();
            let edit = write(&mut rig.session, &channel, &respelled, |_| {
                panic!("the verb ran with nothing to guard it")
            });
            assert!(edit.is_err(), "{edit:?}");
        });
    }

    #[test]
    fn a_rejected_edit_writes_nothing_and_swaps_nothing() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_rejected", "default.json");
            let voice = voice_source(&rig);
            let before = rig.session.tree().clone();

            let channel = rig.channel_source();
            let edit = write(&mut rig.session, &channel, &voice, |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_INPUT,
                    &SetInstrumentInput {
                        source: voice.clone(),
                        address: "/no-such-node".to_string(),
                        input: "cutoff".to_string(),
                        value: json!(1.0),
                        expect,
                    },
                )
            });
            assert!(!matches!(&edit, Ok(result) if result.written), "{edit:?}");
            rig.settle();
            assert_eq!(rig.session.tree(), &before);
        });
    }

    #[test]
    fn a_rejection_is_let_go_once_another_hand_changes_the_file_it_was_found_in() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_rejection_outlived", "default.json");
            let top = rig.session.tree().top().source.clone();
            let channel = rig.channel_source();
            // A note pipe into an audio input: the wire's types do not match.
            let rejected = write(&mut rig.session, &channel, &top, |expect| {
                Verb::of(
                    names::WIRE_INSTRUMENT_INPUT,
                    &WireInstrumentInput {
                        source: top.clone(),
                        address: "/out".to_string(),
                        input: "audio".to_string(),
                        from: "/notes".to_string(),
                        expect,
                    },
                )
            });
            assert!(!matches!(&rejected, Ok(result) if result.written));
            assert!(
                matches!(rig.session.feedback(), Some(Feedback::Rejected { .. })),
                "{:?}",
                rig.session.feedback()
            );

            sidecar_describes(&top, "the sidecar's");
            rig.poll_until("the session reading the sidecar's write", |rig| {
                rig.session.feedback().is_none()
            });
        });
    }

    // --- undo and redo -------------------------------------------------------------------------

    /// `euclidean-drums` and the `dj-strip` subpatch file its strips are.
    fn drums(test: &str) -> (Rig, String, String) {
        let rig = Rig::open(test, "euclidean-drums.json");
        let top = rig.session.tree().top().source.clone();
        let strip = rig
            .session
            .tree()
            .documents()
            .iter()
            .find(|d| Path::new(&d.source).ends_with("patches/dj-strip.json"))
            .expect("the subpatch file is in the tree")
            .source
            .clone();
        (rig, top, strip)
    }

    fn hash(rig: &Rig, source: &str) -> String {
        rig.session
            .tree()
            .document(source)
            .and_then(|d| d.hash())
            .expect("the document reads")
            .to_string()
    }

    fn edit(rig: &mut Rig, source: &str, verb: impl FnOnce(Option<String>) -> Verb) {
        let channel = rig.channel_source();
        let result = write(&mut rig.session, &channel, source, verb).expect("the verb ran");
        assert!(result.written, "{:?}", result.report);
    }

    fn set_trim(rig: &mut Rig, top: &str, trim: f64) {
        edit(rig, top, |expect| {
            Verb::of(
                names::SET_INSTRUMENT_INPUT,
                &SetInstrumentInput {
                    source: top.to_string(),
                    address: "/trim_cv".to_string(),
                    input: "in".to_string(),
                    value: json!(trim),
                    expect,
                },
            )
        });
    }

    fn rename(rig: &mut Rig, source: &str, name: &str) {
        edit(rig, source, |expect| {
            Verb::of(
                names::SET_INSTRUMENT_NAME,
                &SetInstrumentName {
                    source: source.to_string(),
                    name: name.to_string(),
                    expect,
                },
            )
        });
    }

    fn describe(rig: &mut Rig, source: &str, description: &str) {
        edit(rig, source, |expect| {
            Verb::of(
                names::SET_INSTRUMENT_DESCRIPTION,
                &SetInstrumentDescription {
                    source: source.to_string(),
                    description: Some(description.to_string()),
                    expect,
                },
            )
        });
    }

    fn undo(rig: &mut Rig) -> Restored {
        let channel = rig.channel_source();
        restore(&mut rig.session, &channel, Direction::Undo)
    }

    fn redo(rig: &mut Rig) -> Restored {
        let channel = rig.channel_source();
        restore(&mut rig.session, &channel, Direction::Redo)
    }

    /// The hashes of the top-level file and the subpatch file, as the session last read them,
    /// once the server reads each the same.
    fn both(rig: &Rig, top: &str, strip: &str) -> (String, String) {
        let both = (hash(rig, top), hash(rig, strip));
        assert_eq!((served(rig, top), served(rig, strip)), both);
        both
    }

    /// The content hash of `source` as the server reads it.
    fn served(rig: &Rig, source: &str) -> String {
        let read = call_tool(
            names::READ_INSTRUMENT,
            &ReadInstrument {
                source: source.to_string(),
            },
            &rig.channel(),
        )
        .expect("the server reads it")
        .output;
        read["hash"].as_str().expect("a hash").to_string()
    }

    #[test]
    fn undo_and_redo_walk_mixed_writes_to_the_top_level_file_and_a_subpatch_file() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_walk");
            let mut states = vec![both(&rig, &top, &strip)];
            set_trim(&mut rig, &top, 0.5);
            states.push(both(&rig, &top, &strip));
            rename(&mut rig, &strip, "renamed-strip");
            states.push(both(&rig, &top, &strip));
            describe(&mut rig, &top, "a description");
            states.push(both(&rig, &top, &strip));
            describe(&mut rig, &strip, "a strip description");
            states.push(both(&rig, &top, &strip));
            let mut distinct = states.clone();
            distinct.dedup();
            assert_eq!(distinct.len(), 5, "each write changed one file");

            for state in states.iter().rev().skip(1) {
                assert!(matches!(undo(&mut rig), Restored::Landed));
                assert_eq!(&both(&rig, &top, &strip), state);
            }
            assert!(matches!(undo(&mut rig), Restored::Nothing));

            for state in states.iter().skip(1) {
                assert!(matches!(redo(&mut rig), Restored::Landed));
                assert_eq!(&both(&rig, &top, &strip), state);
            }
            assert!(matches!(redo(&mut rig), Restored::Nothing));
            assert_eq!(rig.session.undo().note(), None);

            rig.settle();
            assert_eq!(rig.status(), &Status::Current);
            let playing = rig.channel().get_document().expect("the engine answers");
            assert_eq!(
                playing.content_hash,
                hash(&rig, &top),
                "the engine plays the file"
            );
        });
    }

    #[test]
    fn a_new_write_after_an_undo_clears_the_redo() {
        within(HANG_SECS, || {
            let (mut rig, top, _) = drums("undo_branch");
            set_trim(&mut rig, &top, 0.5);
            set_trim(&mut rig, &top, 0.6);
            assert!(matches!(undo(&mut rig), Restored::Landed));
            set_trim(&mut rig, &top, 0.9);
            let after = hash(&rig, &top);
            assert!(matches!(redo(&mut rig), Restored::Nothing));
            assert_eq!(hash(&rig, &top), after);
        });
    }

    #[test]
    fn a_write_that_does_not_land_is_no_step() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("undo_rejected_write", "default.json");
            let voice = voice_source(&rig);
            let channel = rig.channel_source();
            let rejected = write(&mut rig.session, &channel, &voice, |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_INPUT,
                    &SetInstrumentInput {
                        source: voice.clone(),
                        address: "/no-such-node".to_string(),
                        input: "cutoff".to_string(),
                        value: json!(1.0),
                        expect,
                    },
                )
            });
            assert!(!matches!(&rejected, Ok(result) if result.written));
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    fn sidecar_describes(source: &str, description: &str) -> EditResult {
        let theirs = set_instrument_description(
            &SetInstrumentDescription {
                source: source.to_string(),
                description: Some(description.to_string()),
                expect: None,
            },
            &FsResolver::for_document(source).stat_only(),
        )
        .expect("the verb ran")
        .output;
        assert!(theirs.written, "{:?}", theirs.report);
        theirs
    }

    #[test]
    fn a_write_the_expect_guard_turns_away_is_no_step() {
        within(HANG_SECS, || {
            let (mut rig, top, _) = drums("undo_guarded_write");
            let theirs = sidecar_describes(&top, "the sidecar's");
            let channel = rig.channel_source();
            let ours = write(&mut rig.session, &channel, &top, |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_NAME,
                    &SetInstrumentName {
                        source: top.clone(),
                        name: "ours".to_string(),
                        expect,
                    },
                )
            })
            .expect("the verb ran");
            assert!(!ours.written);
            assert_eq!(ours.hash, theirs.hash);
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    #[test]
    fn a_sidecar_write_in_between_refuses_the_undo_and_keeps_every_step() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_conflict");
            set_trim(&mut rig, &top, 0.5);
            rename(&mut rig, &strip, "renamed-strip");
            let theirs = sidecar_describes(&strip, "the sidecar's");

            for _ in 0..2 {
                let refused = undo(&mut rig);
                assert!(
                    matches!(&refused, Restored::Conflict { file } if *file == strip),
                    "{refused:?}"
                );
                assert_eq!(
                    hash(&rig, &strip),
                    theirs.hash,
                    "the sidecar's write stands"
                );
                assert!(rig.session.undo().note().is_some());
            }
        });
    }

    /// The editor writes, the sidecar writes over it, the editor writes again: the newest step
    /// still undoes onto the sidecar's state, and the conflict below it costs no redo.
    #[test]
    fn a_conflict_keeps_a_redo_that_still_lands() {
        within(HANG_SECS, || {
            let (mut rig, top, _) = drums("undo_conflict_redo");
            set_trim(&mut rig, &top, 0.5);
            let theirs = sidecar_describes(&top, "the sidecar's");
            rig.poll_until("the session reading the sidecar's write", |rig| {
                hash(rig, &top) == theirs.hash
            });
            set_trim(&mut rig, &top, 0.6);
            let ours = hash(&rig, &top);

            assert!(matches!(undo(&mut rig), Restored::Landed));
            assert_eq!(hash(&rig, &top), theirs.hash);
            assert!(matches!(undo(&mut rig), Restored::Conflict { .. }));
            assert_eq!(hash(&rig, &top), theirs.hash);

            assert!(matches!(redo(&mut rig), Restored::Landed));
            assert_eq!(hash(&rig, &top), ours);
        });
    }

    /// A subpatch gains an input, its parent wires a value into it, and the sidecar then writes
    /// the parent: undoing past that conflict must not take the input away from under the parent.
    #[test]
    fn undoing_past_a_conflict_never_strands_the_parent_on_a_subpatch_it_does_not_fit() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_conflict_parent");
            edit(&mut rig, &strip, |expect| {
                Verb::of(
                    names::ADD_INSTRUMENT_INTERFACE_INPUT,
                    &AddInstrumentInterfaceInput {
                        source: strip.clone(),
                        name: "drive".to_string(),
                        type_name: "f32".to_string(),
                        value: Some(json!(0.0)),
                        expect,
                        ..Default::default()
                    },
                )
            });
            let strip_with_drive = hash(&rig, &strip);
            edit(&mut rig, &top, |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_INPUT,
                    &SetInstrumentInput {
                        source: top.clone(),
                        address: "/kick_strip".to_string(),
                        input: "drive".to_string(),
                        value: json!(0.5),
                        expect,
                    },
                )
            });
            sidecar_describes(&top, "the sidecar's");

            assert!(matches!(undo(&mut rig), Restored::Conflict { .. }));
            assert!(matches!(undo(&mut rig), Restored::Conflict { .. }));
            assert_eq!(hash(&rig, &strip), strip_with_drive);
            let parent = rig.session.tree().top().read.as_ref().expect("reads");
            assert!(parent.report.ok, "{:?}", parent.report.errors);
            assert_eq!(rig.session.tree().faults(), Vec::<String>::new());
        });
    }

    /// Four writes to a server whose history keeps four states: by the last undo, the state
    /// before the first write has been pushed out.
    #[test]
    fn a_state_evicted_from_the_store_drops_its_step_and_every_step_behind_it() {
        within(HANG_SECS, || {
            let mut rig = Rig::keeping("undo_evicted", "default.json", 4);
            let voice = voice_source(&rig);
            let mut states = vec![hash(&rig, &voice)];
            for cutoff in [900.0, 1000.0, 1100.0, 1200.0] {
                assert!(set_cutoff(&mut rig, &voice, cutoff).written);
                states.push(hash(&rig, &voice));
            }

            for state in states[1..4].iter().rev() {
                assert!(matches!(undo(&mut rig), Restored::Landed));
                assert_eq!(&hash(&rig, &voice), state);
            }
            let refused = undo(&mut rig);
            let Restored::Forgotten {
                dropped: 1, why, ..
            } = &refused
            else {
                panic!("{refused:?}");
            };
            assert!(!why.is_empty());
            assert!(rig.session.undo().note().unwrap().contains(why.as_str()));
            assert_eq!(hash(&rig, &voice), states[1], "nothing written");
            assert!(matches!(undo(&mut rig), Restored::Nothing));
            assert!(rig.session.undo().note().is_some());
            assert!(
                matches!(redo(&mut rig), Restored::Landed),
                "the redo stack is kept"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_that_cannot_be_written_keeps_every_step() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_unwritable");
            set_trim(&mut rig, &top, 0.5);
            let original = hash(&rig, &strip);
            rename(&mut rig, &strip, "renamed-strip");
            let renamed = hash(&rig, &strip);
            let path = Path::new(&strip);
            // The in-process server stages every write in this sibling before renaming it over
            // the file. A directory there fails that write for any user, root included, where a
            // read-only parent does not; the file itself still reads, so the hash guard passes.
            let staging = path.with_file_name(format!(
                ".{}.{}.tmp",
                path.file_name().unwrap().to_string_lossy(),
                std::process::id()
            ));

            std::fs::create_dir(&staging).unwrap();
            let refused = undo(&mut rig);
            std::fs::remove_dir(&staging).unwrap();
            assert!(matches!(&refused, Restored::Rejected { .. }), "{refused:?}");
            assert_eq!(hash(&rig, &strip), renamed);
            let note = rig.session.undo().note().expect("a note");
            assert!(!note.trim_end().ends_with(':'), "{note:?} {refused:?}");
            assert!(
                note.contains("could not be written"),
                "{note:?} {refused:?}"
            );

            assert!(matches!(undo(&mut rig), Restored::Landed));
            assert_eq!(hash(&rig, &strip), original);
            assert!(
                matches!(undo(&mut rig), Restored::Landed),
                "the step behind it is kept"
            );
        });
    }

    #[test]
    fn a_rejected_restore_with_no_errors_still_says_why() {
        let step = Step {
            source: "/lib/pad.json".to_string(),
            before: "a".to_string(),
            after: "b".to_string(),
            beside: Vec::new(),
        };
        let result = EditResult {
            report: reuben_api::authoring::Report {
                ok: false,
                errors: Vec::new(),
                warnings: Vec::new(),
            },
            pre_existing: Vec::new(),
            written: false,
            hash: "b".to_string(),
            notes: vec!["pad.json could not be written; nothing was written".to_string()],
            zoom: String::new(),
            beside: Vec::new(),
            beside_changed: Vec::new(),
        };
        let note = (Restored::Rejected {
            step: step.clone(),
            result: result.clone(),
        })
        .note(Direction::Undo)
        .expect("a note");
        assert_eq!(
            note,
            "Cannot undo: pad.json was not written in that state.\n\
             pad.json could not be written; nothing was written"
        );
        let silent = EditResult {
            notes: Vec::new(),
            ..result
        };
        let note = (Restored::Rejected {
            step,
            result: silent,
        })
        .note(Direction::Redo)
        .expect("a note");
        assert_eq!(note, "Cannot redo: pad.json was not written in that state.");
    }

    #[test]
    fn a_forgotten_step_says_what_the_server_said() {
        let note = (Restored::Forgotten {
            step: Step {
                source: "/lib/pad.json".to_string(),
                before: "a".to_string(),
                after: "b".to_string(),
                beside: Vec::new(),
            },
            dropped: 2,
            why: "pad.json is not a document".to_string(),
        })
        .note(Direction::Undo)
        .expect("a note");
        assert_eq!(
            note,
            "Cannot undo pad.json: pad.json is not a document. 2 step(s) dropped."
        );
    }

    #[test]
    fn a_state_that_no_longer_validates_is_reported_and_its_step_stays() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_invalid");
            rename(&mut rig, &top, "renamed-drums");
            let renamed = hash(&rig, &top);

            // Every strip of the top-level file wires `filter`; the subpatch stops offering it.
            let theirs = remove_instrument_interface_input(
                &RemoveInstrumentInterfacePipe {
                    source: strip.clone(),
                    name: "filter".to_string(),
                    expect: None,
                },
                &FsResolver::for_document(&strip).stat_only(),
            )
            .expect("the verb ran")
            .output;
            assert!(theirs.written, "{:?}", theirs.report);

            let refused = undo(&mut rig);
            let Restored::Rejected { step, result } = &refused else {
                panic!("{refused:?}");
            };
            // The file as it is now fails the same way, so what stops the undo was already there.
            assert!(result.report.errors.is_empty(), "{result:?}");
            assert!(!result.pre_existing.is_empty(), "{result:?}");
            assert_eq!(step.source, top);
            assert_eq!(hash(&rig, &top), renamed, "nothing written");
            assert_eq!(rig.session.undo().next(Direction::Undo), Some(step));
            let note = rig.session.undo().note().expect("a note");
            assert!(note.contains(&result.pre_existing[0].message), "{note}");
        });
    }

    /// The server refuses to restore a file that no longer reads as a document, and a refused
    /// restore forgets the stack behind it.
    #[test]
    fn a_file_that_does_not_read_refuses_the_undo_and_forgets_the_stack() {
        within(HANG_SECS, || {
            let (mut rig, top, strip) = drums("undo_unreadable");
            set_trim(&mut rig, &top, 0.5);
            rename(&mut rig, &strip, "renamed-strip");
            let path = std::path::PathBuf::from(&strip);

            std::fs::write(&path, "{ not an instrument").unwrap();
            let refused = undo(&mut rig);
            let Restored::Forgotten {
                dropped: 2, why, ..
            } = &refused
            else {
                panic!("{refused:?}");
            };
            let note = rig.session.undo().note().expect("a note");
            assert!(!why.is_empty() && note.contains(why.as_str()), "{note}");
            assert!(!note.contains("no longer kept"), "{note}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "{ not an instrument",
                "nothing written"
            );
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    #[test]
    fn an_edit_with_no_engine_is_refused_and_writes_nothing() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_no_engine", "default.json");
            let voice = voice_source(&rig);
            let before = hash(&rig, &voice);
            let edit = write(&mut rig.session, &|| None, &voice, |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_NAME,
                    &SetInstrumentName {
                        source: voice.clone(),
                        name: "unwritten".to_string(),
                        expect,
                    },
                )
            });
            let refusal = edit.expect_err("nothing can be edited");
            assert_eq!(refusal.message, NO_ENGINE);
            assert!(
                matches!(rig.session.feedback(), Some(Feedback::Refused { .. })),
                "{:?}",
                rig.session.feedback()
            );
            assert_eq!(served(&rig, &voice), before, "nothing written");
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    #[test]
    fn an_edit_against_a_stale_view_is_a_conflict() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("edit_stale_view", "default.json");
            let voice = voice_source(&rig);
            let viewed = hash(&rig, &voice);

            // Another client of the same server, which the session has not heard from.
            let theirs = call_tool(
                names::SET_INSTRUMENT_NAME,
                &SetInstrumentName {
                    source: voice.clone(),
                    name: "renamed-by-another-client".to_string(),
                    expect: None,
                },
                &rig.channel(),
            )
            .expect("the server ran it")
            .output;
            let theirs: EditResult = serde_json::from_value(theirs).expect("an edit");
            assert!(theirs.written, "{:?}", theirs.report);
            assert_eq!(hash(&rig, &voice), viewed, "the view is stale");

            let ours = set_cutoff(&mut rig, &voice, 1200.0);
            assert!(!ours.written, "{:?}", ours.report);
            assert_eq!(ours.hash, theirs.hash, "nothing of ours landed");
            assert_eq!(served(&rig, &voice), theirs.hash);
            assert_eq!(
                rig.session.feedback(),
                Some(&Feedback::Conflict {
                    source: voice.clone()
                })
            );
            assert_eq!(hash(&rig, &voice), theirs.hash, "the view catches up");
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    /// A server whose history keeps one state holds only the newest side of an edit, so the state
    /// an undo returns to is already gone.
    #[test]
    fn undo_of_an_evicted_state_forgets_the_stack() {
        within(HANG_SECS, || {
            let mut rig = Rig::keeping("undo_evicted_one", "default.json", 1);
            let voice = voice_source(&rig);
            assert!(set_cutoff(&mut rig, &voice, 900.0).written);
            assert!(set_cutoff(&mut rig, &voice, 1000.0).written);
            let after = hash(&rig, &voice);

            let refused = undo(&mut rig);
            let Restored::Forgotten {
                dropped: 2, why, ..
            } = &refused
            else {
                panic!("{refused:?}");
            };
            assert!(!why.is_empty());
            assert!(rig.session.undo().note().unwrap().contains(why.as_str()));
            assert_eq!(served(&rig, &voice), after, "nothing written");
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    #[test]
    fn an_undo_with_no_engine_keeps_every_step() {
        within(HANG_SECS, || {
            let mut rig = Rig::open("undo_no_engine", "default.json");
            let voice = voice_source(&rig);
            assert!(set_cutoff(&mut rig, &voice, 900.0).written);
            let after = hash(&rig, &voice);

            let refused = restore(&mut rig.session, &|| None, Direction::Undo);
            assert!(matches!(&refused, Restored::Refused { .. }), "{refused:?}");
            assert_eq!(served(&rig, &voice), after, "nothing written");
            assert!(matches!(undo(&mut rig), Restored::Landed));
        });
    }

    // --- a file outside the tree: the open instrument's MIDI map ---------------------------------

    /// A rig on `lib/mapped.json`, whose one interface input `level` is an `f32` in 0..1. No
    /// `surfaces/` directory exists anywhere its MIDI map is looked for.
    fn mapped(test: &str) -> Rig {
        let scratch = Scratch::new(test);
        let lib = scratch.path("lib");
        std::fs::create_dir_all(&lib).expect("create the library directory");
        let top = lib.join("mapped.json");
        let doc = json!({
            "format_version": 3,
            "instrument": "mapped",
            "interface": {
                "inputs": {"level": {"type": "f32", "default": 0.5, "min": 0.0, "max": 1.0}},
                "outputs": {"out": {"from": "/osc.audio"}}
            },
            "nodes": [{"type": "oscillator", "address": "/osc"}]
        });
        std::fs::write(&top, doc.to_string()).expect("write the instrument");
        Rig::on(scratch, top)
    }

    /// The open instrument's MIDI map as the server reads it.
    fn midi_map(rig: &Rig) -> SurfaceView {
        let read = call_tool(
            names::DESCRIBE_INSTRUMENT_SURFACE,
            &DescribeInstrumentSurface {
                source: rig.top_source(),
                surface: SurfaceKind::Midi,
            },
            &rig.channel(),
        )
        .expect("the server reads the map")
        .output;
        serde_json::from_value(read).expect("a surface view")
    }

    /// Map `level` to controller `cc` on channel 1 at `index` of the MIDI map, guarded by the hash the map reads
    /// with now, as the editor's table writes it.
    fn map_level(rig: &mut Rig, index: Option<usize>, cc: i64) -> EditResult {
        let view = midi_map(rig);
        let top = rig.top_source();
        let channel = rig.channel_source();
        let result = write_to(
            &mut rig.session,
            &channel,
            &view.source,
            view.hash.clone(),
            |expect| {
                Verb::of(
                    names::SET_INSTRUMENT_SURFACE_CONTROL,
                    &SetInstrumentSurfaceControl {
                        source: top,
                        surface: SurfaceKind::Midi,
                        index,
                        control: SurfaceControl {
                            bind: "level".to_string(),
                            midi: Some(MidiSource {
                                kind: MidiKind::Cc,
                                channel: NumberPattern::Number(1),
                                cc: Some(NumberPattern::Number(cc)),
                            }),
                            ..Default::default()
                        },
                        expect,
                    },
                )
            },
        )
        .expect("the verb ran");
        assert!(result.written, "{:?}", result.report);
        result
    }

    #[test]
    fn a_write_that_creates_a_file_outside_the_tree_is_no_step() {
        within(HANG_SECS, || {
            let mut rig = mapped("map_create_no_step");
            assert!(!midi_map(&rig).exists);
            map_level(&mut rig, None, 1);
            assert!(midi_map(&rig).exists);
            assert_eq!(rig.session.undo().next(Direction::Undo), None);
            assert!(matches!(undo(&mut rig), Restored::Nothing));
        });
    }

    #[test]
    fn write_to_records_an_undo_step_for_a_file_outside_the_tree() {
        within(HANG_SECS, || {
            let mut rig = mapped("map_undo");
            let created = map_level(&mut rig, None, 1);
            let map = midi_map(&rig);
            let path = PathBuf::from(&map.source);
            assert!(
                path.ends_with("surfaces/mapped.midi.json"),
                "{}",
                path.display()
            );
            assert_eq!(
                path.parent().and_then(Path::parent),
                Some(rig.lib.as_path())
            );
            assert!(path.is_file(), "the map is created at {}", path.display());
            assert_eq!(map.hash.as_deref(), Some(created.hash.as_str()));
            let first = std::fs::read_to_string(&path).expect("read the map");

            let edited = map_level(&mut rig, Some(0), 74);
            assert_eq!(
                rig.session.undo().next(Direction::Undo),
                Some(&Step {
                    source: map.source.clone(),
                    before: created.hash.clone(),
                    after: edited.hash.clone(),
                    beside: Vec::new(),
                })
            );

            assert!(matches!(undo(&mut rig), Restored::Landed));
            assert_eq!(midi_map(&rig).hash, Some(created.hash.clone()));
            assert_eq!(std::fs::read_to_string(&path).expect("read the map"), first);
            assert!(matches!(redo(&mut rig), Restored::Landed));
            assert_eq!(midi_map(&rig).hash, Some(edited.hash));
        });
    }

    /// A map of three rows, each its own undo step bar the first.
    fn three_rows(rig: &mut Rig) {
        for (index, cc) in [(None, 1), (None, 2), (None, 3)] {
            map_level(rig, index, cc);
        }
        assert_eq!(midi_map(rig).controls.len(), 3);
    }

    fn remove_row(top: &str, index: usize) -> Box<dyn FnOnce(Option<String>) -> Verb> {
        let top = top.to_string();
        Box::new(move |expect| {
            crate::midi_map::verb(&top, &crate::surface_edit::Action::Remove(index))(expect)
        })
    }

    #[test]
    fn a_chain_of_removes_is_one_undo_step() {
        within(HANG_SECS, || {
            let mut rig = mapped("chain_removes");
            three_rows(&mut rig);
            let view = midi_map(&rig);
            let original = view.hash.clone().expect("a hash");
            let top = rig.top_source();
            let channel = rig.channel_source();
            let done = write_chain_to(
                &mut rig.session,
                &channel,
                &view.source,
                view.hash.clone(),
                vec![remove_row(&top, 2), remove_row(&top, 0)],
            )
            .expect("the chain ran");
            assert!(done.written);
            assert_eq!(midi_map(&rig).controls.len(), 1);
            assert_eq!(
                rig.session.undo().next(Direction::Undo),
                Some(&Step {
                    source: view.source.clone(),
                    before: original.clone(),
                    after: done.hash.clone(),
                    beside: Vec::new(),
                })
            );

            assert!(matches!(undo(&mut rig), Restored::Landed));
            let back = midi_map(&rig);
            assert_eq!(back.controls.len(), 3);
            assert_eq!(back.hash, Some(original));
        });
    }

    #[test]
    fn a_refused_link_stops_the_chain_and_undo_restores_the_start() {
        within(HANG_SECS, || {
            let mut rig = mapped("chain_refused");
            three_rows(&mut rig);
            let view = midi_map(&rig);
            let original = view.hash.clone().expect("a hash");
            let top = rig.top_source();
            let channel = rig.channel_source();
            let stopped = write_chain_to(
                &mut rig.session,
                &channel,
                &view.source,
                view.hash.clone(),
                vec![remove_row(&top, 0), remove_row(&top, 99)],
            );
            assert!(!matches!(&stopped, Ok(edit) if edit.written), "{stopped:?}");
            assert_eq!(midi_map(&rig).controls.len(), 2);
            assert!(matches!(
                rig.session.undo().next(Direction::Undo),
                Some(Step { before, .. }) if *before == original
            ));

            assert!(matches!(undo(&mut rig), Restored::Landed));
            assert_eq!(midi_map(&rig).hash, Some(original));
        });
    }
}
