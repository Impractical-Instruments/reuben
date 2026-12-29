//! The editor's whole frame driven through `egui_kittest`: widgets found by their AccessKit labels,
//! clicked and typed into, with no window and no audio device.

use std::path::{Path, PathBuf};

use eframe::egui;
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use reuben_api::authoring::{
    add_instrument_interface_input, new_instrument, AddInstrumentInterfaceInput, NewInstrument,
};
use reuben_api::FsResolver;
use serde_json::json;

use super::*;
use crate::audio::tests::two_devices;
use crate::canvas::Item;
use crate::config::test_support::TempConfig;
use crate::feedback::Feedback;
use crate::midi_learn::{Origin, WINDOW};
use crate::session::test_support::Scratch;
use crate::session::Listing;
use reuben_native::engine::{RunningEngine, StartError};
use reuben_native::test_support::within;

/// An instrument at `lib/ui.json` with one `f32` interface input, `gain`, at 0.5 in 0..1.
fn instrument(scratch: &Scratch) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("ui.json");
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    let seeded = new_instrument(
        &NewInstrument {
            source: source.clone(),
            name: "ui".to_string(),
        },
        &store,
    )
    .expect("the seed is written");
    assert!(seeded.output.written, "{:?}", seeded.output.report);
    let added = add_instrument_interface_input(
        &AddInstrumentInterfaceInput {
            source,
            name: "gain".to_string(),
            type_name: "f32".to_string(),
            value: Some(json!(0.5)),
            min: Some(0.0),
            max: Some(1.0),
            ..Default::default()
        },
        &store,
    )
    .expect("the input is added");
    assert!(added.output.written, "{:?}", added.output.report);
    top
}

/// The editor open on `top`, with an embedded headless engine playing it that binds no port:
/// `main`'s construction, repeated with test stand-ins.
fn editor(top: &Path, config: &TempConfig) -> Editor {
    editor_with(top, config, |config| config)
}

/// [`editor`], its engine started on the config `adjust` makes of the plain one.
fn editor_with(
    top: &Path,
    config: &TempConfig,
    adjust: impl FnOnce(EngineConfig) -> EngineConfig,
) -> Editor {
    editor_on(top, config, adjust, reuben_native::engine::start_headless)
}

/// [`editor`], its engine reporting an input device of `channels` channels.
fn editor_with_device_inputs(top: &Path, config: &TempConfig, channels: Option<u32>) -> Editor {
    editor_on(
        top,
        config,
        |config| config,
        move |config| {
            reuben_native::test_support::start_headless_with_device_inputs(config, channels)
        },
    )
}

/// [`editor_with`], its engine started by `start`.
fn editor_on(
    top: &Path,
    config: &TempConfig,
    adjust: impl FnOnce(EngineConfig) -> EngineConfig,
    start: impl FnOnce(EngineConfig) -> Result<RunningEngine, StartError>,
) -> Editor {
    let engine = Engine::start_with(
        adjust(EngineConfig {
            engine_addr: None,
            osc_in: None,
            ..EngineConfig::new(Instrument::Path(top.to_path_buf()))
        }),
        start,
    );
    let session = Session::open(&top.display().to_string(), &|| engine.channel());
    let mut canvas = Canvas::empty();
    let mut inspector = Inspector::default();
    view(&mut canvas, &mut inspector, &session);
    let mut files = Files::new(config.dir());
    files.opened(&top.display().to_string());
    let (follow, latest) = follower(engine.channel(), || {});
    let controls = Controls::open(Some(&top.display().to_string()), &|| engine.channel());
    let midi_map = MidiMap::open(Some(&top.display().to_string()), &|| engine.channel());
    let mixer = MixerView::load(&top.display().to_string(), &|| engine.channel());
    Editor {
        engine,
        audio: AudioSettings::load_with(config.dir(), two_devices),
        appearance: Appearance::load(config.dir()),
        controls,
        midi_map,
        mixer,
        side: Side::default(),
        pattern: PatternPanel::new(config.dir()),
        canvas,
        inspector,
        session: Some(session),
        files,
        close_refused: None,
        held: HeldSwaps::new(|| {}),
        learn: MidiLearn::new(|| {}),
        meters: MeterStrip::new(|| {}),
        master: MasterFaders::default(),
        follow,
        latest,
        title: String::new(),
        settings: Settings::default(),
        connect: Connect::new(config.dir(), None),
        launch: headless_launch(local_flags()),
    }
}

/// The engine flags the test editors' own engine starts with on Engine › Disconnect: OSC-in on an
/// ephemeral loopback port.
fn local_flags() -> EngineFlags {
    EngineFlags {
        osc_in: Some("127.0.0.1:0".to_string()),
        ..EngineFlags::default()
    }
}

/// What the test editors' own engine starts again from: `flags`, headless, with no engine channel
/// bound, and with no OSC-in when its port is taken, as [`Engine::start`] falls back.
fn headless_launch(flags: EngineFlags) -> Launch {
    Launch {
        flags,
        roots: LibraryRoots::default(),
        start: |config| {
            Engine::start_or_headless(
                EngineConfig {
                    engine_addr: None,
                    ..config
                },
                reuben_native::engine::start_headless,
                reuben_native::engine::start_headless,
            )
        },
    }
}

fn harness(editor: Editor) -> Harness<'static, Editor> {
    harness_titled(editor).0
}

/// The title the last frame asked the window to take, if it sent one.
fn title_sent(harness: &Harness<'_, Editor>) -> Option<String> {
    harness
        .output()
        .viewport_output
        .get(&egui::ViewportId::ROOT)?
        .commands
        .iter()
        .rev()
        .find_map(|command| match command {
            egui::ViewportCommand::Title(title) => Some(title.clone()),
            _ => None,
        })
}

/// Step one frame, sleeping after it so other threads get to run, and push the title it sent, if
/// any, onto `titles`.
fn step_noting_titles(harness: &mut Harness<'_, Editor>, titles: &mut Vec<String>) {
    harness.run_steps(1);
    titles.extend(title_sent(harness));
    std::thread::sleep(std::time::Duration::from_millis(10));
}

/// [`harness`], and every title its first frames sent.
fn harness_titled(editor: Editor) -> (Harness<'static, Editor>, Vec<String>) {
    let mut editor = Some(editor);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_eframe(move |cc| {
            theme::install(&cc.egui_ctx, egui::ThemePreference::System);
            // The kittest harness drives one native window, so the Settings window is drawn
            // inside it.
            cc.egui_ctx.set_embed_viewports(true);
            // Tooltips up at once, so a test hovers and reads without waiting out the delay.
            cc.egui_ctx.all_styles_mut(|style| {
                style.interaction.tooltip_delay = 0.0;
                style.interaction.show_tooltips_only_when_still = false;
            });
            editor.take().expect("built once")
        });
    let mut titles = Vec::new();
    for _ in 0..4 {
        step_noting_titles(&mut harness, &mut titles);
    }
    (harness, titles)
}

/// `gain`'s range as the session reads the document now.
fn range(harness: &Harness<'_, Editor>) -> (Option<f64>, Option<f64>) {
    let session = harness.state().session.as_ref().expect("a session");
    let top = session.viewed().read.as_ref().expect("the document reads");
    let gain = (top.inputs.iter())
        .find(|p| p.port.name == "gain")
        .expect("gain is an input");
    (gain.port.min, gain.port.max)
}

/// Select all of the focused box labelled `label` and type `text` over it.
fn replace_text(harness: &mut Harness<'_, Editor>, label: &str, text: &str) {
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness.get_by_label(label).type_text(text);
    harness.run_steps(2);
}

#[test]
fn typing_min_then_clicking_max_writes_both() {
    let scratch = Scratch::new("ui_min_then_max");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let mut harness = harness(editor);

    harness.get_by_label("min").focus();
    harness.run_steps(2);
    replace_text(&mut harness, "min", "0.1");
    // Focus leaves min for max in one frame: min is written as max takes focus.
    harness.get_by_label("max").click();
    harness.run_steps(2);
    replace_text(&mut harness, "max", "2");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(range(&harness), (Some(0.1), Some(2.0)));
}

#[test]
fn a_key_typed_the_frame_after_clicking_from_min_to_max_still_lands() {
    let scratch = Scratch::new("ui_click_then_type");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let mut harness = harness(editor);

    harness.get_by_label("min").focus();
    harness.run_steps(2);
    replace_text(&mut harness, "min", "0.1");
    // The frame min is written in, max takes focus. The editor draws a frame only on input, so the
    // next frame can be the one carrying the first key.
    harness.get_by_label("max").click();
    harness.run_steps(1);
    harness.get_by_label("max").type_text("0");
    harness.run_steps(1);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(range(&harness), (Some(0.1), Some(10.0)));
}

#[test]
fn typing_in_the_inspector_then_clicking_another_tab_writes_what_was_typed() {
    let scratch = Scratch::new("ui_inspector_then_tab");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let mut harness = harness(editor);

    harness.get_by_label("min").focus();
    harness.run_steps(2);
    replace_text(&mut harness, "min", "0.1");
    harness.get_by_label("Pattern").click();
    harness.run_steps(4);

    assert!(
        harness.query_by_label("min").is_none(),
        "the inspector is hidden"
    );
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(range(&harness).0, Some(0.1));
}

#[test]
fn the_controls_title_row_carries_no_caption_about_where_the_panel_came_from() {
    let scratch = Scratch::new("ui_controls_caption");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let harness = harness(editor(&top, &config));

    assert!(harness.query_by_label("CONTROLS").is_some());
    // The menu bar's Edit, and the panel's own.
    assert_eq!(harness.query_all_by_label("Edit").count(), 2);
    assert!(harness
        .query_by_label("from the instrument's surface doc")
        .is_none());
    assert!(harness
        .query_by_label("generated from the instrument's interface")
        .is_none());
}

#[test]
fn picking_a_box_brings_the_inspector_forward_over_the_pattern_panel() {
    let scratch = Scratch::new("ui_pick_inspects");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("Pattern").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("PATTERN FILE").is_some());
    (harness.state_mut().canvas).pick(Item::Input("gain".to_string()));
    harness.run_steps(2);
    assert!(harness.query_by_label("PATTERN FILE").is_none());
    assert!(
        harness.query_by_label("min").is_some(),
        "the inspector shows the pick"
    );

    harness.get_by_label("Inspector").click();
    harness.run_steps(2);
    assert!(
        harness.query_by_label("min").is_none(),
        "clicking the shown tab closes the area"
    );
}

#[test]
fn a_closed_side_area_leaves_a_strip_of_tabs_that_reopens_it() {
    let scratch = Scratch::new("ui_side_strip");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let mut harness = harness(editor);

    // Open: the tabs head the panel, which is on the right, below the menu row.
    let open = harness.get_by_label("Inspector").rect();
    assert!(open.left() > 600.0, "the tabs are in the side area");
    assert!(open.width() > open.height(), "the tabs read across");
    let row: Vec<_> = ["Inspector", "Pattern", "MIDI map"]
        .map(|label| harness.get_by_label(label).rect())
        .into();
    assert!(
        row.windows(2)
            .all(|pair| pair[0].top() == pair[1].top() && pair[0].left() < pair[1].left()),
        "the tabs share a row: {row:?}"
    );
    assert!(harness.query_by_label("min").is_some());

    harness.get_by_label("Inspector").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("min").is_none(), "the area closed");
    let strip = harness.get_by_label("Inspector").rect();
    assert!(
        strip.left() > 1200.0,
        "the strip is at the right edge: {strip:?}"
    );
    assert!(strip.height() > strip.width(), "the tabs read sideways");
    assert!(harness.query_by_label("Pattern").is_some());
    assert!(harness.query_by_label("MIDI map").is_some());

    harness.get_by_label("Pattern").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("PATTERN FILE").is_some());
    let reopened = harness.get_by_label("Pattern").rect();
    assert!(
        reopened.width() > reopened.height(),
        "the tabs read across again"
    );
}

#[test]
fn the_edit_banner_leaves_the_inspector_uncovered() {
    let scratch = Scratch::new("ui_banner");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let session = editor.session.as_mut().expect("a session");
    *session.feedback_mut() = Some(Feedback::Conflict {
        source: top.display().to_string(),
    });
    let mut harness = harness(editor);
    harness.run_steps(2);

    // The banner is in the message strip, so it stops above the inspector's heading, the selected
    // pipe's name.
    let inspector = harness.get_by_label("gain").rect().top();
    for part in ["did not land", "Dismiss"] {
        let rect = harness.get_by_label_contains(part).rect();
        assert!(
            rect.bottom() <= inspector,
            "the banner's {part:?} at {rect:?} reaches the inspector at y = {inspector}"
        );
        let window = harness.ctx.content_rect();
        assert!(
            rect.right() <= window.right(),
            "the banner's {part:?} at {rect:?} leaves the window {window:?}"
        );
    }
}

#[test]
fn undo_in_the_edit_menu_steps_the_session_back() {
    let scratch = Scratch::new("ui_menu_row_undo");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Input("gain".to_string())));
    let mut harness = harness(editor);

    harness.get_by_label("min").focus();
    harness.run_steps(2);
    replace_text(&mut harness, "min", "0.1");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);
    assert_eq!(range(&harness), (Some(0.1), Some(1.0)));

    open_menu(&mut harness, "Edit");
    harness.get_by_label_contains("Undo").click();
    harness.run_steps(4);
    assert_eq!(range(&harness), (Some(0.0), Some(1.0)));
}

#[test]
fn the_menu_row_says_nothing_of_playing_and_no_files_are_listed() {
    let scratch = Scratch::new("ui_menu_row_status");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let harness = harness(editor(&top, &config));

    assert!(harness.query_by_label_contains("Playing").is_none());
    assert!(harness.query_by_label_contains("instrument:").is_none());
    let canvas = harness.get_by_label("Add node").rect();
    assert!(harness.query_by_label("FILES").is_none());
    assert!(harness.query_by_label_contains("node(s)").is_none());
    // Nothing stands between the window's left edge and the canvas.
    assert!(canvas.left() < 40.0, "the canvas starts at {canvas:?}");
}

/// Open the menu bar's menu titled `title`; the controls panel has an Edit button of its own, so
/// the menu is the first match.
fn open_menu(harness: &mut Harness<'_, Editor>, title: &str) {
    harness
        .get_all_by_label(title)
        .next()
        .expect("a menu of that title")
        .click();
    harness.run_steps(2);
}

/// File › Close, then the frames the close takes to show.
fn file_close(harness: &mut Harness<'_, Editor>) {
    open_menu(harness, "File");
    harness.get_by_label("Close").click();
    harness.run_steps(4);
}

#[test]
fn the_menu_row_draws_no_undo_buttons_of_its_own() {
    let scratch = Scratch::new("ui_menu_row_no_buttons");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let harness = harness(editor(&top, &config));

    assert!(harness.query_by_label_contains("Undo").is_none());
    assert!(harness.query_by_label_contains("Redo").is_none());
    assert!(harness.query_by_label("Theme").is_none());
}

/// An editor whose engine has nothing to restart, so a pick of an audio setting stores the choice
/// and opens no audio device.
fn editor_without_engine(top: &Path, config: &TempConfig) -> Editor {
    let mut editor = editor(top, config);
    editor.engine.shutdown();
    editor.engine = Engine::idle();
    editor
}

/// Open the Settings window from the File menu.
fn open_settings(harness: &mut Harness<'_, Editor>) {
    open_menu(harness, "File");
    harness.get_by_label_contains("Settings").click();
    harness.run_steps(3);
}

/// Open the combo box showing `shown` and pick `item` in it.
fn pick_from(harness: &mut Harness<'_, Editor>, shown: &str, item: &str) {
    harness
        .get_by(|node| {
            node.role() == egui::accesskit::Role::ComboBox && node.value().as_deref() == Some(shown)
        })
        .click();
    harness.run_steps(3);
    harness.get_by_label(item).click();
    harness.run_steps(3);
}

/// Whether each of `values` is what some combo box shows as chosen.
fn shows(harness: &Harness<'_, Editor>, values: &[&str]) {
    for value in values {
        harness.get_by(|node| {
            node.role() == egui::accesskit::Role::ComboBox && node.value().as_deref() == Some(value)
        });
    }
}

#[test]
fn settings_opens_from_the_file_menu_and_from_ctrl_comma() {
    let scratch = Scratch::new("ui_settings_open");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));
    assert!(harness.query_by_label("Appearance").is_none());

    open_settings(&mut harness);
    harness.get_by_label("Appearance");
    harness.get_by_label("Output");

    let mut harness = self::harness(editor_without_engine(&top, &config));
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    harness.run_steps(3);
    harness.get_by_label("Appearance");
    harness.get_by_label("Output");
}

#[test]
fn a_close_request_hides_settings_and_the_shortcut_brings_it_back() {
    let scratch = Scratch::new("ui_settings_close");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));
    open_settings(&mut harness);

    // The embedded window shares the root viewport, so the request arrives on it.
    harness
        .input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    harness.run_steps(2);
    assert!(harness.query_by_label("Appearance").is_none());

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    harness.run_steps(3);
    harness.get_by_label("Appearance");
}

#[test]
fn the_file_menu_shows_the_settings_shortcut() {
    let scratch = Scratch::new("ui_settings_shortcut_text");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));

    open_menu(&mut harness, "File");
    let shortcut = harness.ctx.format_shortcut(&egui::KeyboardShortcut::new(
        egui::Modifiers::COMMAND,
        egui::Key::Comma,
    ));
    harness.get_by_label_contains(&shortcut);
}

#[test]
fn a_device_rate_and_buffer_picked_in_settings_are_chosen_and_kept() {
    let scratch = Scratch::new("ui_settings_audio");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));
    open_settings(&mut harness);

    pick_from(&mut harness, "Default device (Built-in)", "USB Audio");
    pick_from(&mut harness, "Device default (48000 Hz)", "96000 Hz");
    pick_from(&mut harness, "Device default", "128 frames");
    shows(&harness, &["USB Audio", "96000 Hz", "128 frames"]);

    // A later launch finds the same choice in the same place.
    let mut later = self::harness(editor_without_engine(&top, &config));
    open_settings(&mut later);
    shows(&later, &["USB Audio", "96000 Hz", "128 frames"]);
}

#[test]
fn each_audio_setting_sits_on_its_own_line() {
    let scratch = Scratch::new("ui_settings_rows");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));
    open_settings(&mut harness);

    let rects: Vec<_> = ["Output", "Sample rate", "Buffer size"]
        .iter()
        .map(|label| harness.get_by_label(label).rect())
        .collect();
    for pair in rects.windows(2) {
        assert!(pair[1].top() >= pair[0].bottom(), "{pair:?}");
    }
}

#[test]
fn an_attached_editor_is_told_who_owns_the_audio_device_and_offers_no_choice() {
    let config = TempConfig::new();
    let mut harness = harness(attached("127.0.0.1:9".to_string(), &config, None));
    open_settings(&mut harness);

    harness.get_by_label("The engine on 127.0.0.1:9 owns its audio device.");
    for absent in ["Output", "Sample rate", "Buffer size", "Refresh"] {
        assert!(harness.query_by_label(absent).is_none(), "{absent}");
    }
    harness.get_by_label("Appearance");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_theme_picked_in_settings_applies_and_is_kept() {
    let scratch = Scratch::new("ui_settings_theme");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_without_engine(&top, &config));
    open_settings(&mut harness);

    harness.get_by_label("Dark").click();
    harness.run_steps(3);
    assert_eq!(
        harness.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::Dark
    );
    assert_eq!(
        Appearance::load(config.dir()).choice(),
        crate::appearance::ThemeChoice::Dark
    );
}

#[test]
fn a_theme_that_could_not_be_saved_is_said_in_settings_and_not_in_the_strip() {
    let scratch = Scratch::new("ui_settings_theme_notice");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    std::fs::create_dir_all(&config.path).expect("mkdir");
    std::fs::write(config.path.join("appearance.json"), "{not json").expect("seed");
    let mut harness = harness(editor_without_engine(&top, &config));
    assert!(harness.query_by_label_contains("warning:").is_none());

    open_settings(&mut harness);
    harness.get_by_label_contains("appearance.json");
}

#[test]
fn undo_and_redo_are_disabled_with_an_empty_history() {
    let scratch = Scratch::new("ui_edit_menu_empty");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    open_menu(&mut harness, "Edit");
    assert!(harness
        .get_by_label_contains("Undo")
        .accesskit_node()
        .is_disabled());
    assert!(harness
        .get_by_label_contains("Redo")
        .accesskit_node()
        .is_disabled());
}

#[test]
fn the_help_menu_holds_the_repo_link() {
    let scratch = Scratch::new("ui_help_menu");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    open_menu(&mut harness, "Help");
    harness.get_by_label("reuben on GitHub").click();
    let mut opened = false;
    for _ in 0..3 {
        harness.step();
        opened |= harness.output().platform_output.commands.iter().any(|c| {
            matches!(c, egui::OutputCommand::OpenUrl(u) if u.url == "https://github.com/Impractical-Instruments/reuben")
        });
    }
    assert!(opened);
}

/// [`step_until`], for a `done` that looks at what the harness draws.
fn wait_for(
    harness: &mut Harness<'_, Editor>,
    what: &str,
    done: impl Fn(&Harness<'_, Editor>) -> bool,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done(harness) {
        assert!(std::time::Instant::now() < deadline, "never {what}");
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Whether the menu item or button whose label holds `label` is drawn and greyed.
fn greyed(harness: &Harness<'_, Editor>, label: &str) -> bool {
    use egui_kittest::kittest::NodeT;
    harness
        .get_by_label_contains(label)
        .accesskit_node()
        .is_disabled()
}

/// An editor on an embedded engine with `top` closed, so nothing is open.
fn emptied(top: &Path, config: &TempConfig) -> Harness<'static, Editor> {
    let mut harness = harness(editor(top, config));
    file_close(&mut harness);
    harness.get_by_label(EMPTY_WINDOW);
    harness
}

#[test]
fn file_open_lists_the_library_and_opens_the_one_clicked() {
    let scratch = Scratch::new("ui_file_open");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);

    open_menu(&mut harness, "File");
    harness.get_by_label("Open…").click();
    wait_for(&mut harness, "listed the library", |h| {
        h.query_by_label("ui").is_some()
    });
    harness.run_steps(3);
    harness.get_by_label("ui").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert!(session.top().ends_with("ui.json"), "{}", session.top());
    assert!(harness.query_by_label(EMPTY_WINDOW).is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_open_filters_what_the_library_lists() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_file_open_filter");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);

    open_menu(&mut harness, "File");
    harness.get_by_label("Open…").click();
    wait_for(&mut harness, "listed the library", |h| {
        h.query_by_label("ui").is_some()
    });
    harness.get_by_role(Role::TextInput).focus();
    harness.run_steps(2);
    harness
        .get_by_role(Role::TextInput)
        .type_text("zzz-no-such");
    harness.run_steps(2);
    assert!(harness.query_by_label("ui").is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_new_instrument_makes_one_by_the_typed_name_and_opens_it() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_file_new_instrument");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);

    open_menu(&mut harness, "File");
    harness.get_by_label("New Instrument…").click();
    harness.run_steps(2);
    harness.get_by_role(Role::TextInput).focus();
    harness.run_steps(2);
    harness.get_by_role(Role::TextInput).type_text("fresh");
    wait_for(&mut harness, "read the library", |h| !greyed(h, "Create"));
    harness.run_steps(3);
    harness.get_by_label("Create").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert!(session.top().ends_with("fresh.json"), "{}", session.top());
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_create_the_server_refuses_is_said_in_the_strip_and_can_be_dismissed() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_file_new_refused");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);

    open_menu(&mut harness, "File");
    harness.get_by_label("New Instrument…").click();
    harness.run_steps(2);
    harness.get_by_role(Role::TextInput).focus();
    harness.run_steps(2);
    // `ui.json` is there already, so the server refuses to write over it.
    harness.get_by_role(Role::TextInput).type_text("ui");
    wait_for(&mut harness, "read the library", |h| !greyed(h, "Create"));
    harness.run_steps(3);
    harness.get_by_label("Create").click();
    harness.run_steps(4);

    harness.get_by_label_contains("ui.json");
    assert!(harness.state().session.is_none());
    harness.run_steps(3);
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("Dismiss").is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_open_recent_is_greyed_with_nothing_recent() {
    let scratch = Scratch::new("ui_file_recent_none");
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &TempConfig::new());

    // Nothing was recorded in another config directory.
    harness.state_mut().files = Files::new(TempConfig::new().dir());
    open_menu(&mut harness, "File");
    harness.run_steps(2);
    assert!(greyed(&harness, "Open Recent"));
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_open_recent_reopens_the_last_instrument() {
    let scratch = Scratch::new("ui_file_recent");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);

    open_menu(&mut harness, "File");
    wait_for(&mut harness, "offered the recent instrument", |h| {
        !greyed(h, "Open Recent")
    });
    harness.get_by_label_contains("Open Recent").click();
    harness.run_steps(3);
    harness.get_by_label("ui").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert!(session.top().ends_with("ui.json"), "{}", session.top());
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_open_file_is_offered_only_while_the_editors_own_engine_runs() {
    let scratch = Scratch::new("ui_file_open_file");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    open_menu(&mut harness, "File");
    assert!(!greyed(&harness, "Open File…"));

    // The engine is read afresh each frame: swapped, the same menu follows it.
    harness.state_mut().engine.shutdown();
    harness.state_mut().engine = Engine::not_started("io-map does-not-exist.json: no such file");
    harness.run_steps(2);
    assert!(greyed(&harness, "Open File…"));

    harness.state_mut().engine = attached("127.0.0.1:1".to_string(), &config, None).engine;
    harness.run_steps(2);
    assert!(greyed(&harness, "Open File…"));
}

#[test]
fn an_open_the_server_refuses_is_said_in_the_strip() {
    let scratch = Scratch::new("ui_file_open_refused");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);
    // The recent list still holds it, but the server no longer offers it.
    std::fs::remove_file(&top).expect("remove the instrument");

    open_menu(&mut harness, "File");
    wait_for(&mut harness, "offered the recent list", |h| {
        !greyed(h, "Open Recent")
    });
    harness.get_by_label_contains("Open Recent").click();
    harness.run_steps(3);
    harness.get_by_label("ui").click();
    harness.run_steps(4);

    harness.get_by_label_contains("was not opened");
    assert!(harness.state().session.is_none());
    harness.get_by_label(EMPTY_WINDOW);
    harness.state_mut().engine.shutdown();
}

#[test]
fn the_edit_shortcuts_do_not_reach_the_instrument_under_a_file_dialog() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::SetInstrumentDescription;

    let scratch = Scratch::new("ui_file_dialog_shortcuts");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    {
        let editor = harness.state_mut();
        let session = editor.session.as_mut().expect("a session");
        let engine = &editor.engine;
        let source = top.display().to_string();
        let edited = crate::edit::write(session, &|| engine.channel(), &source, |expect| {
            crate::edit::Verb::of(
                names::SET_INSTRUMENT_DESCRIPTION,
                &SetInstrumentDescription {
                    source: source.clone(),
                    description: Some("edited".to_string()),
                    expect,
                },
            )
        })
        .expect("the verb ran");
        assert!(edited.written, "{:?}", edited.report);
    }
    let edited = std::fs::read(&top).expect("read");
    harness.run_steps(3);

    open_menu(&mut harness, "File");
    harness.get_by_label("Open…").click();
    harness.run_steps(3);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    harness.run_steps(4);
    assert_eq!(
        std::fs::read(&top).expect("read"),
        edited,
        "undone under the dialog"
    );
    assert!(harness.query_by_label("Appearance").is_none());
    harness.get_by_label("Cancel").click();
    harness.run_steps(3);

    // The Connect dialog owns the keyboard as well.
    open_menu(&mut harness, "Engine");
    harness.get_by_label("Connect to Engine…").click();
    harness.run_steps(3);
    assert!(connect_dialog_shown(&harness));
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    harness.run_steps(4);
    assert_eq!(
        std::fs::read(&top).expect("read"),
        edited,
        "undone under the connect dialog"
    );
    assert!(harness.query_by_label("Appearance").is_none());

    // The same key, with the dialog gone, does undo.
    harness.get_by_label("Cancel").click();
    harness.run_steps(3);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    wait_for(&mut harness, "undone", |_| {
        std::fs::read(&top).is_ok_and(|now| now != edited)
    });
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_close_closes_the_session() {
    let scratch = Scratch::new("ui_file_close");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    assert!(harness.state().session.is_some());

    open_menu(&mut harness, "File");
    harness.get_by_label("Close").click();
    harness.run_steps(4);
    assert!(harness.state().session.is_none());
    open_menu(&mut harness, "File");
    assert!(harness.get_by_label("Close").accesskit_node().is_disabled());
}

#[test]
fn the_window_title_follows_the_open_instrument() {
    let scratch = Scratch::new("ui_title_local");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let (mut harness, _) = harness_titled(editor(&top, &config));
    // The harness's own first frames sent the title before a test can see them: forget it, so
    // the next frame sends it again.
    let mut titles = Vec::new();
    harness.state_mut().title.clear();
    step_noting_titles(&mut harness, &mut titles);
    assert_eq!(titles, ["ui — reuben"]);

    // Frames where nothing changed send none.
    for _ in 0..3 {
        step_noting_titles(&mut harness, &mut titles);
    }
    assert_eq!(titles, ["ui — reuben"]);

    open_menu(&mut harness, "File");
    harness.get_by_label("Close").click();
    for _ in 0..4 {
        step_noting_titles(&mut harness, &mut titles);
    }
    assert_eq!(titles, ["ui — reuben", "reuben"]);
}

#[test]
fn the_window_title_carries_the_attached_address_and_follows_another_clients_open() {
    use reuben_api::engine::{open_instrument, OpenInstrument};
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_title_attached");
    let config = TempConfig::new();
    let other = instrument(&scratch);
    let top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();

        let (mut harness, mut titles) = harness_titled(attached(addr.clone(), &config, None));
        let attached_to = format!("attached — reuben ({addr})");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while harness.state().title != attached_to {
            assert!(
                std::time::Instant::now() < deadline,
                "never titled: {titles:?}"
            );
            step_noting_titles(&mut harness, &mut titles);
        }
        // Forget the title, so the next frame sends it where this test can see it.
        harness.state_mut().title.clear();
        titles.clear();
        step_noting_titles(&mut harness, &mut titles);
        assert_eq!(titles, [attached_to]);
        titles.clear();

        // Another client opens a different instrument on the engine.
        let answer = open_instrument(
            &OpenInstrument {
                name: other.display().to_string(),
                expect: None,
            },
            &played.channel(),
        )
        .expect("the open reached the engine");
        assert!(answer.output.report.report.ok, "{}", answer.summary);
        let followed = format!("ui — reuben ({addr})");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !titles.contains(&followed) {
            assert!(
                std::time::Instant::now() < deadline,
                "never followed: {titles:?}"
            );
            step_noting_titles(&mut harness, &mut titles);
        }
        assert_eq!(titles, [followed], "the old title is not sent again");

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

/// Write an instrument at `lib/attached.json`, `level` resting at `level`, whose `level` input
/// comes back out on OSC-out.
fn echoing(scratch: &Scratch, level: f64) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("attached.json");
    let text = json!({
        "format_version": 3,
        "instrument": "attached",
        "interface": {
            "inputs": {"level": {"type": "f32", "default": level, "min": 0.0, "max": 1.0}},
            "outputs": {"out": {"from": "/osc.audio"}}
        },
        "nodes": [
            {"type": "oscillator", "address": "/osc"},
            {"type": "osc_out", "address": "/level_echo", "inputs": {"in": {"from": "/level"}}}
        ]
    })
    .to_string();
    std::fs::write(&top, text).expect("write the instrument");
    top
}

/// The editor as `main` builds it for `--attach addr`, showing `session` if it is given one.
fn attached(addr: String, config: &TempConfig, session: Option<Session>) -> Editor {
    attached_with(addr, None, config, session)
}

/// [`attached`], for `--attach addr --token …`.
fn attached_with(
    addr: String,
    token: Option<reuben_api::engine::Token>,
    config: &TempConfig,
    session: Option<Session>,
) -> Editor {
    let engine = Engine::attach(addr, token, || {});
    let (follow, latest) = follower(engine.channel(), || {});
    Editor {
        engine,
        audio: AudioSettings::load_with(config.dir(), two_devices),
        appearance: Appearance::load(config.dir()),
        controls: Controls::open(None, &|| None),
        midi_map: MidiMap::default(),
        mixer: MixerView::default(),
        side: Side::default(),
        pattern: PatternPanel::new(config.dir()),
        canvas: Canvas::empty(),
        inspector: Inspector::default(),
        session,
        files: Files::new(config.dir()),
        close_refused: None,
        held: HeldSwaps::new(|| {}),
        learn: MidiLearn::new(|| {}),
        meters: MeterStrip::new(|| {}),
        master: MasterFaders::default(),
        follow,
        latest,
        title: String::new(),
        settings: Settings::default(),
        connect: Connect::new(config.dir(), None),
        launch: headless_launch(local_flags()),
    }
}

/// The `level` resting value of the document `played` has installed: its file, read through the
/// server, and only while that file is what plays (its hash is the installed one). `Null` until
/// then.
fn installed_level(played: &reuben_native::engine::RunningEngine) -> serde_json::Value {
    let channel = played.channel();
    let playing = channel.get_document().unwrap();
    let Some(source) = playing.source else {
        return serde_json::Value::Null;
    };
    let read =
        reuben_api::engine::call_tool("read_instrument", &json!({ "source": source }), &channel)
            .expect("the server reads what it plays")
            .output;
    let read: reuben_api::authoring::InstrumentStructure =
        serde_json::from_value(read).expect("a read_instrument answer");
    if read.hash != playing.content_hash {
        return serde_json::Value::Null;
    }
    read.inputs
        .into_iter()
        .find(|input| input.port.name == "level")
        .and_then(|input| input.port.default)
        .unwrap_or_default()
}

/// Step the harness until `done`, sleeping between steps so the link's thread and the session's
/// Swap get to run.
fn step_until(harness: &mut Harness<'_, Editor>, what: &str, done: impl Fn(&Editor) -> bool) {
    wait_for(harness, what, |harness| done(harness.state()));
}

#[test]
fn an_editor_attached_to_a_running_engine_plays_it_and_swaps_its_saves() {
    use reuben_api::render::Arg;
    use reuben_native::engine::EngineConfig;
    use reuben_native::osc;
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("an OSC-out sink");
    sink.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("a read timeout");
    let target = sink.local_addr().expect("bound").to_string();

    within(crate::engine::test_support::HANG_SECS, move || {
        // `reuben play`, started by someone else.
        let played = start_headless(EngineConfig {
            osc_out: Some(target),
            ..crate::engine::test_support::config(top.clone())
        })
        .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();

        let mut harness = harness(attached(addr, &config, None));

        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor.session.is_some()
        });
        assert_eq!(
            harness.state().session.as_ref().unwrap().top(),
            top.display().to_string()
        );
        assert_eq!(harness.state().controls.binds(), vec!["level"]);
        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains(&format!(
            "Attached to the engine on {}",
            played.engine_addr().unwrap()
        ));
        harness.get_by_label_contains("Engine: Attached, answering");

        // Moving the fader reaches the engine it is attached to.
        control_slider(&harness).focus();
        harness.run_steps(1);
        harness.key_press(egui::Key::ArrowRight);
        harness.run_steps(2);
        let mut buf = [0u8; 1024];
        loop {
            let n = sink.recv(&mut buf).expect("the level came back");
            let echoed = osc::decode(&buf[..n]).expect("decode");
            if echoed.iter().any(|m| m.args != vec![Arg::F32(0.2)]) {
                break;
            }
        }

        // Saving the file Swaps it in. The engine holds the document as it migrated it, so the
        // saved value is what is compared.
        echoing(&scratch, 0.7);
        step_until(&mut harness, "swapped the save in", |_| {
            installed_level(&played) == json!(0.7)
        });

        harness.state_mut().engine.shutdown();
        played
            .channel()
            .ping()
            .expect("closing the editor stopped nothing");
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn an_editor_attached_with_the_token_follows_a_token_server() {
    use reuben_api::engine::Token;
    use reuben_native::engine::EngineConfig;
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached_token");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let token = Token::new("s3cret").expect("a token");
        let played = start_headless(EngineConfig {
            engine_addr: Some("0.0.0.0:0".to_string()),
            token: Some(token.clone()),
            ..crate::engine::test_support::config(top.clone())
        })
        .expect("the engine starts with a token");
        let port = played.engine_addr().expect("bound").port();
        let addr = format!("127.0.0.1:{port}");

        let mut admitted = harness(attached_with(addr.clone(), Some(token), &config, None));
        step_until(&mut admitted, "opened what the engine plays", |editor| {
            editor.session.is_some()
        });
        assert_eq!(
            admitted.state().session.as_ref().unwrap().top(),
            top.display().to_string()
        );
        assert_eq!(admitted.state().controls.binds(), vec!["level"]);
        admitted.state_mut().engine.shutdown();

        let wrong = Token::new("guess").expect("a token");
        let mut refused = harness(attached_with(addr.clone(), Some(wrong), &config, None));
        step_until(&mut refused, "said the engine refused it", |editor| {
            editor
                .engine
                .link()
                .is_some_and(|link| link.refusal().is_some())
        });
        hover_indicator(&mut refused, "Engine");
        refused.get_by_label_contains("Engine: Refused");
        refused.get_by_label_contains("the engine refused this token");
        assert!(
            refused.state().session.is_none(),
            "a refused editor opens nothing"
        );
        refused.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

/// A proxy in front of the engine channel at `engine` that forwards every exchange, except that
/// it holds each `Send` while `stalled` is set, as a stopped `reuben play` would. Counts the sends
/// that reached it.
struct Stalling {
    addr: String,
    stalled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sends: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Stalling {
    fn before(engine: String) -> Self {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::Ordering;
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a proxy port");
        let addr = listener.local_addr().expect("bound").to_string();
        let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::spawn({
            let (stalled, sends) = (Arc::clone(&stalled), Arc::clone(&sends));
            move || {
                for client in listener.incoming() {
                    let Ok(client) = client else { return };
                    let (stalled, sends, engine) =
                        (Arc::clone(&stalled), Arc::clone(&sends), engine.clone());
                    std::thread::spawn(move || {
                        let mut line = String::new();
                        if BufReader::new(&client).read_line(&mut line).is_err() {
                            return;
                        }
                        let request = serde_json::from_str(&line);
                        if let Ok(reuben_api::engine::Request::Send { .. }) = request {
                            sends.fetch_add(1, Ordering::AcqRel);
                            while stalled.load(Ordering::Acquire) {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                        let Ok(upstream) = std::net::TcpStream::connect(&engine) else {
                            return;
                        };
                        let _ = (&upstream).write_all(line.as_bytes());
                        let mut reply = String::new();
                        let _ = BufReader::new(&upstream).read_line(&mut reply);
                        let _ = (&client).write_all(reply.as_bytes());
                    });
                }
            }
        });
        Self {
            addr,
            stalled,
            sends,
        }
    }
}

#[test]
fn a_fader_moved_while_the_attached_engine_stalls_never_holds_the_window() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use reuben_api::render::Arg;
    use reuben_native::engine::EngineConfig;
    use reuben_native::osc;
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached_stall");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("an OSC-out sink");
    sink.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let target = sink.local_addr().expect("bound").to_string();

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(EngineConfig {
            osc_out: Some(target),
            ..crate::engine::test_support::config(top.clone())
        })
        .expect("the engine starts");
        let proxy = Stalling::before(played.engine_addr().expect("bound").to_string());
        let mut harness = harness(attached(proxy.addr.clone(), &config, None));
        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor.session.is_some()
        });

        proxy.stalled.store(true, Ordering::Release);
        for press in 0..5 {
            control_slider(&harness).focus();
            harness.run_steps(1);
            let started = Instant::now();
            harness.key_press(egui::Key::ArrowRight);
            harness.run_steps(1);
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "a frame waited {:?} on the stalled engine",
                started.elapsed()
            );
            if press == 0 {
                // The rest of the drag queues behind the first send, held at the engine.
                let deadline = Instant::now() + Duration::from_secs(5);
                while proxy.sends.load(Ordering::Acquire) == 0 {
                    assert!(Instant::now() < deadline, "the first send never left");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        let newest = harness.state().controls.value("level").expect("a value");
        assert!(newest > 0.24, "the fader moved on each press, to {newest}");
        proxy.stalled.store(false, Ordering::Release);

        // The newest value arrives.
        let mut buf = [0u8; 1024];
        loop {
            let n = sink.recv(&mut buf).expect("the newest level came back");
            let echoed = osc::decode(&buf[..n]).expect("decode");
            if echoed
                .iter()
                .any(|m| m.args == vec![Arg::F32(newest as f32)])
            {
                break;
            }
        }

        // One send was held; the four values dragged past behind it went as one more. A slow
        // machine can time the held one out, and a ping then lets one more through.
        let sends = proxy.sends.load(Ordering::Acquire);
        assert!(
            (2..=3).contains(&sends),
            "{sends} sends for a five-value drag"
        );
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_file_changed_before_attaching_is_followed_by_the_engine() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached_stale");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        // Changed on disk before the editor attaches: the engine follows it, not the editor.
        echoing(&scratch, 0.7);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(attached(addr, &config, None));
        step_until(&mut harness, "swapped in what is on disk", |_| {
            installed_level(&played) == json!(0.7)
        });
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn an_engine_playing_another_file_has_it_opened_not_the_shown_one_swapped_over_it() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached_other");
    let config = TempConfig::new();
    let shown = instrument(&scratch);
    let other = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(other.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        // Shown while the engine was down.
        let session = Session::open(&shown.display().to_string(), &|| None);
        assert_eq!(session.status(), &Status::NoEngine);
        let mut harness = harness(attached(addr, &config, Some(session)));
        let other_name = other.display().to_string();
        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor
                .session
                .as_ref()
                .is_some_and(|s| s.top() == other_name)
        });
        harness.run_steps(4);
        let installed = played.channel().get_document().unwrap();
        assert_eq!(installed.source, Some(other.display().to_string()));
        assert_eq!(installed_level(&played), json!(0.2));
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_session_saying_nothing_plays_is_current_once_the_engine_answers_with_its_files() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_attached_back");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        // Opened while the engine was not answering; it came back on the same files.
        let session = Session::open(&top.display().to_string(), &|| None);
        assert_eq!(session.status(), &Status::NoEngine);
        let mut harness = harness(attached(addr, &config, Some(session)));
        step_until(&mut harness, "said the files play", |editor| {
            editor.session.as_ref().unwrap().status() == &Status::Current
        });
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn the_meter_strip_reads_the_engine_the_editor_is_attached_to() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_meters_attached");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played =
            start_headless(crate::engine::test_support::config(top)).expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(attached(addr, &config, None));
        // A headless engine meters no device, and answers so over the engine channel.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while harness
            .query_by_label("Meters: the engine has no audio device")
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the strip never read the engine"
            );
            harness.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn with_no_engine_the_meter_strip_says_so() {
    let scratch = Scratch::new("ui_meters_idle");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.engine = Engine::idle();
    let harness = harness(editor);
    harness.get_by_label("Meters: no engine to read");
}

#[test]
fn the_meters_ride_the_right_edge_of_the_controls_panel() {
    let scratch = Scratch::new("ui_meters_beside_controls");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.engine = Engine::idle();
    let harness = harness(editor);
    let controls = harness.get_by_label("CONTROLS").rect();
    let meters = harness.get_by_label("Meters: no engine to read").rect();
    assert!(meters.left() > controls.right(), "{meters:?} {controls:?}");
    assert!(
        meters.right() > 1280.0 - 200.0,
        "against the window's right edge: {meters:?}"
    );
    assert!(
        (meters.top() - controls.top()).abs() < 24.0,
        "in the controls panel's band: {meters:?} {controls:?}"
    );
}

/// Write an instrument at `lib/shared.json` whose one resource, `take`, is read by thirteen
/// granulators.
fn shared(scratch: &Scratch) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("shared.json");
    let nodes: Vec<_> = (1..=13)
        .map(|n| json!({"type": "granulator", "address": format!("/loop{n}"), "sample": "take"}))
        .collect();
    let text = json!({
        "format_version": 3,
        "instrument": "shared",
        "resources": {"take": "samples/take.wav"},
        "nodes": nodes
    })
    .to_string();
    std::fs::write(&top, text).expect("write the instrument");
    top
}

#[test]
fn a_resource_read_by_many_nodes_leaves_the_inspector_the_side_areas_default_width() {
    let scratch = Scratch::new("ui_resource_readers");
    let config = TempConfig::new();
    let top = shared(&scratch);
    let mut harness = harness(editor(&top, &config));
    harness.run_steps(2);

    // The side area is the rightmost panel, so its width is the window's right edge less the
    // heading's left, give or take the panel's margin.
    let heading = harness.get_by_label("RESOURCES").rect();
    let width = 1280.0 - heading.left();
    assert!(
        width <= SIDE_AREA_WIDTH,
        "the inspector is {width} wide, past the side area's default of {SIDE_AREA_WIDTH}"
    );
    for button in ["Repoint…", "Remove"] {
        let rect = harness.get_by_label(button).rect();
        assert!(
            rect.right() <= 1280.0,
            "{button} at {rect:?} is off the window"
        );
    }
}

/// Write an instrument at `lib/metered.json`: an oscillator `/osc` into an output `/out`, and an
/// `osc_out` `/echo` of its `level` input, which has no Signal output.
fn metered(scratch: &Scratch) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("metered.json");
    let text = json!({
        "format_version": 3,
        "instrument": "metered",
        "interface": {
            "inputs": {"level": {"type": "f32", "default": 0.5, "min": 0.0, "max": 1.0}},
            "outputs": {"out": {"from": "/out.audio"}}
        },
        "nodes": [
            {"type": "oscillator", "address": "/osc"},
            {"type": "output", "address": "/out", "inputs": {"audio": {"from": "/osc"}}},
            {"type": "osc_out", "address": "/echo", "inputs": {"in": {"from": "/level"}}}
        ]
    })
    .to_string();
    std::fs::write(&top, text).expect("write the instrument");
    top
}

#[test]
fn deleting_a_box_on_the_canvas_fixes_the_rest_where_they_are_drawn() {
    let scratch = Scratch::new("ui_delete_moves_nothing");
    let config = TempConfig::new();
    let top = metered(&scratch);
    let mut harness = harness(editor(&top, &config));

    let osc = harness.get_by_label("/osc level").rect().center();
    harness.drag_at(osc);
    harness.run_steps(1);
    harness.drop_at(osc);
    harness.run_steps(2);
    harness.key_press(egui::Key::Delete);
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    let doc = session.viewed().read.as_ref().expect("it reads");
    let left: Vec<(&str, bool)> = (doc.nodes.iter())
        .map(|n| (n.address.as_str(), n.layout.is_some()))
        .collect();
    assert_eq!(left, [("/out", true), ("/echo", true)]);
    assert!(doc.inputs.iter().all(|pipe| pipe.layout.is_some()));
    assert!(doc.outputs.iter().all(|pipe| pipe.layout.is_some()));
    harness.state_mut().engine.shutdown();
}

#[test]
fn renaming_a_node_to_a_taken_address_is_refused_as_one_edit() {
    let scratch = Scratch::new("ui_rename_taken");
    let config = TempConfig::new();
    let top = metered(&scratch);
    let mut harness = harness(editor(&top, &config));

    let osc = harness.get_by_label("/osc level").rect().center();
    harness.drag_at(osc);
    harness.run_steps(1);
    harness.drop_at(osc);
    harness.run_steps(2);
    harness.key_press(egui::Key::F2);
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness.event(egui::Event::Text("/out".to_string()));
    harness.run_steps(1);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);

    harness.get_by_label(
        "Your edit to metered.json could not be made: a node already exists at address `/out`",
    );
    harness.state_mut().engine.shutdown();
}

/// The editor showing `shown`, with an embedded headless engine started on `played`.
fn playing(shown: &Path, played: PathBuf, config: &TempConfig) -> Harness<'static, Editor> {
    let mut editor = editor(shown, config);
    editor.engine = Engine::start_with(
        crate::engine::test_support::config(played),
        reuben_native::test_support::start_headless,
    );
    harness(editor)
}

/// Step until the canvas shows `/osc` playing, failing after a few seconds.
fn until_osc_level(harness: &mut Harness<'_, Editor>) {
    use egui_kittest::kittest::NodeT;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let floor = f64::from(meter_strip::SCALE_FLOOR_DBFS);
    loop {
        let level = (harness.query_by_label("/osc level"))
            .and_then(|node| node.accesskit_node().numeric_value());
        if level.is_some_and(|level| level > floor) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "/osc never showed a level: {level:?}"
        );
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Step while the strip reads the engine, then check `/osc` shows an empty track and the engine
/// was asked to meter nothing.
fn assert_no_osc_level(harness: &mut Harness<'_, Editor>) {
    use egui_kittest::kittest::NodeT;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (harness.query_by_label("Meters: the engine has no audio device")).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the strip never read the engine"
        );
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Long enough for several more polls, any of which would carry a probe set.
    for _ in 0..20 {
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let osc = harness.get_by_label("/osc level");
    assert_eq!(osc.accesskit_node().numeric_value(), None, "an empty track");
    assert_eq!(osc.value().as_deref(), Some("no level"));
    let channel = harness.state().engine.channel().expect("the engine runs");
    let probed = channel.get_meters().expect("meters").probes;
    assert!(
        probed.is_empty(),
        "the engine was asked to meter {probed:?}"
    );
}

#[test]
fn a_playing_node_shows_its_level_on_the_canvas() {
    let scratch = Scratch::new("ui_node_meters");
    let config = TempConfig::new();
    let top = metered(&scratch);
    reuben_native::test_support::within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = playing(&top, top.clone(), &config);
        until_osc_level(&mut harness);
        let echo = Item::Node("/echo".to_string());
        assert!(
            harness.state().canvas.draws(&echo),
            "the /echo box is drawn"
        );
        assert!(harness.query_by_label("/echo level").is_none());
        harness.state_mut().engine.shutdown();
    });
}

/// `reuben-editor <relative path>`: the server names the instrument by its absolute path, and the
/// session opened at launch must name it the same way for its nodes to meter.
#[test]
fn an_instrument_named_by_a_relative_path_at_launch_shows_its_level() {
    let scratch = Scratch::new("ui_node_meters_relative");
    let config = TempConfig::new();
    let top = metered(&scratch);
    let cwd = std::env::current_dir().expect("a working directory");
    let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    let relative = up.join(top.strip_prefix("/").expect("an absolute scratch path"));
    assert!(relative.is_relative() && relative.is_file(), "{relative:?}");
    reuben_native::test_support::within(crate::engine::test_support::HANG_SECS, move || {
        let mut editor = editor(&top, &config);
        let lib = top.parent().expect("in a directory").to_path_buf();
        editor.engine = Engine::start_with(
            crate::engine::test_support::silent(&lib),
            reuben_native::test_support::start_headless,
        );
        let session = launched(&relative, &mut editor.engine, &editor.held, || {})
            .expect("the server opens it");
        editor.canvas = Canvas::empty();
        view(&mut editor.canvas, &mut editor.inspector, &session);
        editor.session = Some(session);
        let mut harness = harness(editor);
        until_osc_level(&mut harness);
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn a_node_of_a_file_the_engine_does_not_play_shows_no_level() {
    let scratch = Scratch::new("ui_node_meters_other");
    let config = TempConfig::new();
    let played = metered(&scratch);
    // The same nodes in another file: the engine's `/osc` is not this file's.
    let shown = played.with_file_name("shown.json");
    std::fs::copy(&played, &shown).expect("copy the instrument");
    reuben_native::test_support::within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = playing(&shown, played, &config);
        assert_no_osc_level(&mut harness);
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn opening_a_subpatch_on_the_canvas_probes_its_nodes_instead() {
    let scratch = Scratch::new("ui_node_meters_enter");
    let config = TempConfig::new();
    let top = crate::session::test_support::probed(&scratch);
    let mut harness = harness(editor(&top, &config));
    let path = |p: &str| vec![p.to_string()];
    let before = harness.state().canvas.probe_paths().to_vec();
    assert!(before.contains(&path("/bass/filter")), "{before:?}");
    assert!(!before.contains(&path("/bass/osc")), "{before:?}");

    harness.state_mut().canvas.open_nested("/bass");
    harness.run_steps(2);
    assert_eq!(
        harness.state().canvas.probe_paths(),
        [path("/bass/osc"), path("/bass/filter")]
    );
}
#[test]
fn an_attached_edit_keeps_its_level_once_its_swap_lands() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_node_meters_attached_edit");
    let config = TempConfig::new();
    let top = metered(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        let mut editor = attached(addr, &config, None);
        let session = Session::open(&top.display().to_string(), &|| editor.engine.channel());
        view(&mut editor.canvas, &mut editor.inspector, &session);
        editor.session = Some(session);
        editor.files.opened(&top.display().to_string());
        let mut harness = harness(editor);
        until_osc_level(&mut harness);

        let before = installed_hash(&played);
        let text = std::fs::read_to_string(&top).expect("read the instrument");
        std::fs::write(&top, text.replace("0.5", "0.25")).expect("write the instrument");
        // The link asks the engine what it plays once a second; the engine follows the write well
        // inside that, so the frame the session reads it on knows what plays from the event.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let editor = harness.state_mut();
            let session = editor.session.as_ref().expect("a session");
            let read = session.tree().documents()[0].hash().map(str::to_string);
            let landed = session.status() == &Status::Current
                && read != before
                && read == installed_hash(&played);
            if landed {
                assert!(editor.metered(), "metered on the frame the Swap lands");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the Swap never landed"
            );
            harness.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        until_osc_level(&mut harness);

        // Another client's open of another file: the link's report of it replaces what the
        // editor's own Swap noted.
        let other = top.with_file_name("other.json");
        std::fs::copy(&top, &other).expect("copy the instrument");
        let opened = reuben_api::engine::open_instrument(
            &reuben_api::engine::OpenInstrument {
                name: other.display().to_string(),
                expect: None,
            },
            &played.channel(),
        )
        .expect("the open ran");
        assert!(opened.output.report.report.ok, "{:?}", opened.output);
        let other_source = other.display().to_string();
        step_until(&mut harness, "saw the other client's open", |editor| {
            editor.engine.plays().map(|p| p.source.as_str()) == Some(other_source.as_str())
        });
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

/// The content hash of what `played` has installed.
fn installed_hash(played: &reuben_native::engine::RunningEngine) -> Option<String> {
    Some(played.channel().get_document().ok()?.content_hash)
}
#[test]
fn an_open_back_to_what_the_link_last_reported_is_still_followed() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_node_meters_swap_back");
    let config = TempConfig::new();
    let shown = metered(&scratch);
    // The same nodes in another file, which the engine plays first.
    let first = shown.with_file_name("first.json");
    std::fs::copy(&shown, &first).expect("copy the instrument");
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(first.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(attached(addr, &config, None));
        let first_name = first.display().to_string();
        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor
                .session
                .as_ref()
                .is_some_and(|s| s.top() == first_name)
        });

        // The user opens another file; its Swap lands.
        let ctx = harness.ctx.clone();
        harness.state_mut().open(&shown.display().to_string(), &ctx);
        let shown_source = shown.display().to_string();
        step_until(&mut harness, "noted the Swap it made", |editor| {
            let session = editor.session.as_ref().expect("a session");
            session.status() == &Status::Current
                && editor.engine.plays().map(|p| p.source.as_str()) == Some(shown_source.as_str())
        });
        // Another client opens the first file again at once, before the link's next probe: the
        // same file and content the link last reported.
        let opened = reuben_api::engine::open_instrument(
            &reuben_api::engine::OpenInstrument {
                name: first.display().to_string(),
                expect: None,
            },
            &played.channel(),
        )
        .expect("the open ran");
        assert!(opened.output.report.report.ok, "{:?}", opened.output);

        // Until the editor follows it, the shown file's boxes must not take its levels.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let editor = harness.state_mut();
            let top = editor
                .session
                .as_ref()
                .expect("a session")
                .top()
                .to_string();
            if top == first_name {
                break;
            }
            let plays = editor.engine.plays().map(|p| p.source.clone());
            if plays.as_deref() == Some(first.display().to_string().as_str()) {
                assert!(
                    !editor.metered(),
                    "the shown file metered while the first plays"
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never saw the engine play the first file again"
            );
            harness.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

/// An open of another instrument the embedded engine let through — another client's, or a held
/// one the user accepted — is followed, so the canvas never draws one instrument while another
/// plays.
#[test]
fn an_open_by_another_client_reopens_the_embedded_session_on_it() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_embedded_follows_open");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let other = top.with_file_name("other.json");
    std::fs::copy(&top, &other).expect("copy the instrument");
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let name = other.display().to_string();
        let channel = harness.state().engine.channel().expect("the engine runs");
        let opened = channel.open(name.clone(), None).expect("the open ran");
        assert!(
            matches!(opened, reuben_api::engine::SwapOutcome::Installed(ref r) if r.report.ok),
            "{opened:?}"
        );
        step_until(&mut harness, "followed the open", |editor| {
            editor.session.as_ref().is_some_and(|s| s.top() == name)
        });
        let editor = harness.state();
        assert_eq!(editor.canvas.instrument(), Some(name.as_str()));
        harness.state_mut().engine.shutdown();
    });
}

/// Another client's edit to the open built-in moves what plays to its copy in the user library, and
/// the editor follows it there, keeping the live value the engine kept, so its own next edit lands
/// on the copy rather than being turned away by the `expect` guard of a document it no longer has
/// open.
#[test]
fn an_edit_by_another_client_that_copies_the_open_built_in_is_followed() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::{SetInstrumentDescription, SetInstrumentName};
    use reuben_api::engine::call_tool;
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_follows_builtin_copy");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let lib = top.parent().expect("in the library").to_path_buf();
    let user = scratch.path("user");
    let copy = user.join("ui.json").display().to_string();
    within(crate::engine::test_support::HANG_SECS, move || {
        let built_in = Some(lib.clone());
        let mut harness = harness(editor_with(&top, &config, |config| EngineConfig {
            instrument_root: Some(user.clone()),
            builtin_root: built_in,
            ..config
        }));
        let live = nudge_gain(&mut harness);
        let channel = harness.state().engine.channel().expect("the engine runs");
        let renamed = SetInstrumentName {
            source: top.display().to_string(),
            name: "elsewhere".to_string(),
            expect: None,
        };
        let answer = call_tool(names::SET_INSTRUMENT_NAME, &renamed, &channel).expect("ran");
        assert_eq!(answer.output["written"], true, "{}", answer.output);
        step_until(&mut harness, "followed the copy", |editor| {
            editor.session.as_ref().is_some_and(|s| s.top() == copy)
        });
        harness.run_steps(2);
        assert_eq!(
            harness.state().controls.value("gain"),
            Some(live),
            "the move kept the live value, as the engine did"
        );

        let editor = harness.state_mut();
        let session = editor.session.as_mut().expect("a session");
        let engine = &editor.engine;
        let source = copy.clone();
        let edited = crate::edit::write(session, &|| engine.channel(), &source, |expect| {
            crate::edit::Verb::of(
                names::SET_INSTRUMENT_DESCRIPTION,
                &SetInstrumentDescription {
                    source: source.clone(),
                    description: Some("mine".to_string()),
                    expect,
                },
            )
        })
        .expect("the verb ran");
        assert!(edited.written, "{:?}", edited.report);
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn with_no_engine_the_open_dialog_says_so_rather_than_reading() {
    let scratch = Scratch::new("ui_open_no_engine");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.engine = Engine::not_started("io-map does-not-exist.json: no such file");
    editor.session = None;
    let mut harness = harness(editor);
    open_menu(&mut harness, "File");
    harness.get_by_label("Open…").click();
    harness.run_steps(2);
    harness.get_by_label(file::NO_ENGINE);
    assert!(harness.query_by_label("Reading the library…").is_none());
}

#[test]
fn a_control_keeps_its_setting_across_an_edit_and_starts_over_when_reopened() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::SetInstrumentInterfaceInputMeta;
    use reuben_api::engine::call_tool;
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_controls_follow_the_carry_rule");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let source = top.display().to_string();
        control_slider(&harness).focus();
        harness.run_steps(1);
        harness.key_press(egui::Key::ArrowRight);
        harness.run_steps(1);
        let moved = harness.state().controls.value("gain").expect("a value");
        assert!(moved > 0.5, "the fader moved, to {moved}");

        // An edit that leaves `gain`'s default, type and range alone keeps the setting, as the
        // engine keeps the live value.
        let channel = harness.state().engine.channel().expect("the engine runs");
        let args = SetInstrumentInterfaceInputMeta {
            source: source.clone(),
            name: "gain".to_string(),
            unit: Some("dB".to_string()),
            ..Default::default()
        };
        call_tool(names::SET_INSTRUMENT_INTERFACE_INPUT_META, &args, &channel)
            .expect("the edit is accepted");
        step_until(&mut harness, "reloaded the edit", |editor| {
            let session = editor.session.as_ref().expect("a session");
            let read = session.viewed().read.as_ref().expect("the document reads");
            (read.inputs.iter()).any(|p| p.port.name == "gain" && p.port.unit == "dB")
        });
        harness.run_steps(2);
        assert_eq!(harness.state().controls.value("gain"), Some(moved));

        // Opening it again starts every input from the document, and the panel with it.
        let opened = channel.open(source, None).expect("the open ran");
        assert!(
            matches!(opened, reuben_api::engine::SwapOutcome::Installed(ref r) if r.report.ok),
            "{opened:?}"
        );
        step_until(&mut harness, "reset the panel", |editor| {
            editor.controls.value("gain") == Some(0.5)
        });
        harness.state_mut().engine.shutdown();
    });
}

/// Move `gain`'s fader up one step and return where it landed.
fn nudge_gain(harness: &mut Harness<'_, Editor>) -> f64 {
    control_slider(harness).focus();
    harness.run_steps(1);
    harness.key_press(egui::Key::ArrowRight);
    harness.run_steps(1);
    let moved = harness.state().controls.value("gain").expect("a value");
    assert!(moved > 0.5, "the fader moved, to {moved}");
    moved
}

#[test]
fn a_control_follows_the_engine_through_a_range_edit_and_a_failed_open() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::{RemoveInstrumentNode, SetInstrumentInterfaceInputMeta};
    use reuben_api::engine::call_tool;
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_controls_follow_the_engine");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let source = top.display().to_string();
        let channel = harness.state().engine.channel().expect("the engine runs");

        // A range edit keeps the live value, clamped into the new range, and the panel follows.
        let moved = nudge_gain(&mut harness);
        let max = (0.5 + moved) / 2.0;
        let args = SetInstrumentInterfaceInputMeta {
            source: source.clone(),
            name: "gain".to_string(),
            max: Some(max),
            ..Default::default()
        };
        call_tool(names::SET_INSTRUMENT_INTERFACE_INPUT_META, &args, &channel)
            .expect("the edit is accepted");
        step_until(&mut harness, "clamp gain after the range edit", |editor| {
            editor.controls.value("gain") == Some(max)
        });

        // Reopened while it does not load, the instrument plays nothing; the edit that makes it
        // load again starts every input from the document, and the panel with it.
        let moved = nudge_gain(&mut harness);
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&top).expect("read")).expect("json");
        doc["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(json!({"type": "no_such_operator", "address": "/x"}));
        std::fs::write(&top, doc.to_string()).expect("write the broken instrument");
        channel.open(source.clone(), None).expect("the open ran");
        step_until(&mut harness, "held the broken instrument", |editor| {
            matches!(
                editor.session.as_ref().map(|s| s.status()),
                Some(Status::Held(_))
            )
        });
        harness.run_steps(2);
        assert_eq!(harness.state().controls.value("gain"), Some(moved));
        let fix = RemoveInstrumentNode {
            source,
            address: "/x".to_string(),
            expect: None,
        };
        call_tool(names::REMOVE_INSTRUMENT_NODE, &fix, &channel).expect("the fix is accepted");
        step_until(&mut harness, "reset gain after the fix", |editor| {
            editor.controls.value("gain") == Some(0.5)
        });
        harness.state_mut().engine.shutdown();
    });
}

/// The routes of the MIDI map's rows, as the table last read them.
fn routes(harness: &Harness<'_, Editor>) -> Vec<String> {
    (harness.state().midi_map.model().rows.iter())
        .map(|row| {
            row.midi
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default()
        })
        .collect()
}

/// Run frames for `span`, stepping the harness the way `step_until` does.
fn step_for(harness: &mut Harness<'_, Editor>, span: std::time::Duration) {
    let until = std::time::Instant::now() + span;
    while std::time::Instant::now() < until {
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn send_cc(harness: &Harness<'_, Editor>, controller: u8) {
    let channel = harness.state().engine.channel().expect("the engine runs");
    channel
        .send_midi(
            format!("/midi/1/cc/{controller}"),
            vec![reuben_api::engine::ControlArg::F32(0.5)],
        )
        .expect("the message is sent");
}

#[test]
fn an_armed_input_learns_the_next_cc() {
    let scratch = Scratch::new("ui_learn_arms");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });

    harness.state_mut().learn.arm("gain", Origin::Append);
    // The first answer only fixes the cursor, so the message goes after it.
    step_for(&mut harness, std::time::Duration::from_millis(300));
    send_cc(&harness, 74);
    step_until(&mut harness, "write the learned route", |editor| {
        editor.midi_map.model().rows.len() == 1
    });
    assert_eq!(routes(&harness), ["cc 74 on channel 1"]);
    assert!(harness.state().learn.armed().is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn opening_another_instrument_disarms() {
    let scratch = Scratch::new("ui_learn_open");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let other = top.with_file_name("other.json");
    std::fs::copy(&top, &other).expect("copy the instrument");
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });

    harness.state_mut().learn.arm("gain", Origin::Append);
    step_for(&mut harness, std::time::Duration::from_millis(100));
    let ctx = harness.ctx.clone();
    harness.state_mut().open(&other.display().to_string(), &ctx);
    assert!(harness.state().learn.armed().is_none());
    send_cc(&harness, 74);
    step_for(&mut harness, WINDOW * 4);

    let editor = harness.state();
    assert!(editor.learn.armed().is_none());
    assert!(editor.midi_map.model().rows.is_empty());
    assert!(!scratch.path("lib/surfaces/ui.midi.json").exists());
    assert!(!scratch.path("lib/surfaces/other.midi.json").exists());
    harness.state_mut().engine.shutdown();
}

/// The MIDI map tab open with one row, `gain` on `cc 1 on channel 1`, and the poll's first answer
/// in, so a message sent now is new.
fn table_with_one_row(harness: &mut Harness<'_, Editor>) {
    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);
    assert_eq!(routes(harness), ["cc 1 on channel 1"]);
    step_until(harness, "hear the engine's inputs", |editor| {
        editor.learn.inputs().is_some()
    });
}

fn send_midi_on(harness: &Harness<'_, Editor>, channel: u8, controller: u8) {
    let engine = harness.state().engine.channel().expect("the engine runs");
    engine
        .send_midi(
            format!("/midi/{channel}/cc/{controller}"),
            vec![reuben_api::engine::ControlArg::F32(0.5)],
        )
        .expect("the message is sent");
}

#[test]
fn learning_a_row_replaces_its_route() {
    let scratch = Scratch::new("ui_learn_row");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    table_with_one_row(&mut harness);

    harness.get_by_label("learn").click();
    harness.run_steps(2);
    assert!(matches!(
        harness.state().learn.armed(),
        Some((_, Origin::Row(0)))
    ));
    step_for(&mut harness, std::time::Duration::from_millis(300));
    send_midi_on(&harness, 1, 74);
    step_until(&mut harness, "replace the route", |editor| {
        editor.learn.armed().is_none()
    });
    step_for(&mut harness, WINDOW);
    assert_eq!(routes(&harness), ["cc 74 on channel 1"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn plus_learn_appends_a_route() {
    let scratch = Scratch::new("ui_learn_append");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    table_with_one_row(&mut harness);

    harness.get_by_label("+ learn").click();
    harness.run_steps(2);
    harness
        .get_all_by_label("gain")
        .last()
        .expect("an item")
        .click();
    harness.run_steps(2);
    assert!(matches!(
        harness.state().learn.armed(),
        Some((_, Origin::Append))
    ));
    step_for(&mut harness, std::time::Duration::from_millis(300));
    send_midi_on(&harness, 2, 20);
    step_until(&mut harness, "append the route", |editor| {
        editor.midi_map.model().rows.len() == 2
    });
    assert_eq!(
        routes(&harness),
        ["cc 1 on channel 1", "cc 20 on channel 2"]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_matching_row_lights_up() {
    let scratch = Scratch::new("ui_learn_lit");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    table_with_one_row(&mut harness);

    assert!(harness.state().midi_map.lit().is_empty());
    send_midi_on(&harness, 2, 1);
    step_for(&mut harness, WINDOW);
    assert!(
        harness.state().midi_map.lit().is_empty(),
        "channel 2 is not row 0's"
    );
    send_midi_on(&harness, 1, 1);
    step_until(&mut harness, "light row 0", |editor| {
        editor.midi_map.lit().contains(&0)
    });
    harness.state_mut().engine.shutdown();
}

#[test]
fn escape_in_a_field_reverts_the_draft_and_keeps_learn_armed() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_learn_escape");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    table_with_one_row(&mut harness);

    harness.get_by_label("learn").click();
    harness.run_steps(2);
    harness.get_by_role_and_label(Role::TextInput, "1").focus();
    harness.run_steps(2);
    (harness.get_by_role_and_label(Role::TextInput, "1")).type_text("-4");
    harness.run_steps(2);
    assert_eq!(harness.state().midi_map.drafted(0), Some("1-4"));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(4);
    assert_eq!(harness.state().midi_map.drafted(0), Some("1"));
    assert!(harness.state().learn.armed().is_some());

    harness.key_press(egui::Key::Escape);
    harness.run_steps(4);
    assert!(harness.state().learn.armed().is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn editing_a_channel_and_pressing_enter_emits_one_set() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_midi_map_channel");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);
    assert_eq!(routes(&harness), ["cc 1 on channel 1"]);
    assert!(
        scratch.path("lib/surfaces/ui.midi.json").is_file(),
        "the map is created beside the instrument"
    );

    let written = crate::edit::test_support::writes();
    harness.get_by_role_and_label(Role::TextInput, "1").focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    (harness.get_by_role_and_label(Role::TextInput, "1")).type_text("1-4,10");
    harness.run_steps(2);
    assert_eq!(
        crate::edit::test_support::writes(),
        written,
        "nothing is written while typing"
    );
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);

    assert_eq!(crate::edit::test_support::writes(), written + 1);
    assert_eq!(routes(&harness), ["cc 1 on channel 1-4,10"]);
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
}

#[test]
fn escape_in_a_channel_field_puts_the_map_back_and_writes_nothing() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_midi_map_escape");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);
    assert_eq!(routes(&harness), ["cc 1 on channel 1"]);

    let written = crate::edit::test_support::writes();
    harness.get_by_role_and_label(Role::TextInput, "1").focus();
    harness.run_steps(2);
    (harness.get_by_role_and_label(Role::TextInput, "1")).type_text("-4");
    harness.run_steps(2);
    assert_eq!(harness.state().midi_map.drafted(0), Some("1-4"));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(4);

    assert_eq!(crate::edit::test_support::writes(), written);
    assert_eq!(routes(&harness), ["cc 1 on channel 1"]);
    assert_eq!(harness.state().midi_map.drafted(0), Some("1"));
}

#[test]
fn typing_a_channel_then_clicking_another_tab_writes_it() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_midi_map_then_tab");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);
    assert_eq!(routes(&harness), ["cc 1 on channel 1"]);

    let written = crate::edit::test_support::writes();
    harness.get_by_role_and_label(Role::TextInput, "1").focus();
    harness.run_steps(2);
    (harness.get_by_role_and_label(Role::TextInput, "1")).type_text("-4");
    harness.run_steps(2);
    harness.get_by_label("Inspector").click();
    harness.run_steps(4);

    assert_eq!(crate::edit::test_support::writes(), written + 1);
    assert_eq!(routes(&harness), ["cc 1 on channel 1-4"]);
}

#[test]
fn a_midi_map_row_lines_up_under_the_table_header() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_midi_map_columns");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);

    let header = harness.get_by_label("Channel").rect();
    let field = harness.get_by_role_and_label(Role::TextInput, "1").rect();
    assert!(
        (header.left() - field.left()).abs() < 1.0,
        "the channel field starts at x {} but its header at x {}",
        field.left(),
        header.left()
    );
    assert!(
        field.width() >= 72.0,
        "the channel field is {} wide, too narrow for a pattern such as 1-4,10",
        field.width()
    );
    let header = harness.get_by_label("Kind").rect();
    let kind = harness
        .get_by(|node| node.role() == Role::ComboBox && node.value().as_deref() == Some("cc"))
        .rect();
    assert!(
        (header.left() - kind.left()).abs() < 1.0,
        "the kind picker starts at x {} but its header at x {}",
        kind.left(),
        header.left()
    );
}

#[test]
fn only_a_cc_row_has_a_cc_field() {
    use egui::accesskit::Role;
    use egui_kittest::kittest::NodeT;
    use reuben_api::engine::call_tool;

    let scratch = Scratch::new("ui_midi_map_cc");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("MIDI map").click();
    harness.run_steps(2);
    harness.get_by_label("+ add").click();
    harness.run_steps(4);
    assert_eq!(routes(&harness), ["cc 1 on channel 1"]);
    let cc = harness.get_by_role_and_label(Role::TextInput, "CC");
    assert!(
        !cc.accesskit_node().is_disabled(),
        "the cc row's CC field takes typing"
    );

    // The same row on a kind that has no controller, as the Kind picker would write it.
    let channel = harness.state().engine.channel().expect("the engine runs");
    let args = json!({
        "source": top.display().to_string(), "surface": "midi", "index": 0,
        "control": {"bind": "gain", "midi": {"kind": "pressure", "channel": 1}}
    });
    let set = call_tool("set_instrument_surface_control", &args, &channel).expect("the edit ran");
    assert_eq!(set.output["written"], true, "{}", set.output);
    step_until(&mut harness, "reload the pressure row", |editor| {
        let rows = &editor.midi_map.model().rows;
        rows.len() == 1 && rows[0].midi.as_ref().map(|m| m.cc.is_none()) == Some(true)
    });
    harness.run_steps(2);
    assert!(
        harness
            .query_by_role_and_label(Role::TextInput, "CC")
            .is_none(),
        "a pressure row has no CC field to type in"
    );
    harness.state_mut().engine.shutdown();
}

/// Write an instrument at `lib/patterned.json` whose `pattern` interface input feeds a `pattern`
/// node, so a string sent to `/pattern/in` is compiled, or refused, as pattern text.
fn patterned(scratch: &Scratch) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("patterned.json");
    let text = json!({
        "format_version": 3,
        "instrument": "patterned",
        "interface": {
            "inputs": {"pattern": {"type": "str", "default": "0"}},
            "outputs": {"out": {"from": "/osc.audio"}}
        },
        "nodes": [
            {"type": "clock", "address": "/clock"},
            {
                "type": "pattern",
                "address": "/melody",
                "inputs": {
                    "pat": {"from": "/pattern"},
                    "beat": {"from": "/clock.beat"},
                    "phase": {"from": "/clock.phase"}
                }
            },
            {"type": "oscillator", "address": "/osc"}
        ]
    })
    .to_string();
    std::fs::write(&top, text).expect("write the instrument");
    top
}

/// The editor playing [`patterned`], its pattern panel shown through the side area's tab and open on
/// a pattern file in `scratch` holding `text`, the text box focused with the caret at its start.
fn pattern_panel(
    scratch: &Scratch,
    config: &TempConfig,
    text: &str,
) -> (Harness<'static, Editor>, PathBuf) {
    let top = patterned(scratch);
    let mut harness = harness(editor(&top, config));
    harness.get_by_label("Pattern").click();
    harness.run_steps(2);
    let file = scratch.path("live.rpat");
    std::fs::write(&file, text).expect("seed the pattern file");
    harness.state_mut().pattern.open(file.clone());
    harness.run_steps(2);
    harness.get_by_label("Pattern text").focus();
    harness.run_steps(2);
    assert!(harness.get_by_label("Pattern text").is_focused());
    // Focus puts the caret at the end.
    for _ in 0..text.lines().count() {
        harness.key_press(egui::Key::ArrowUp);
    }
    harness.key_press(egui::Key::Home);
    harness.run_steps(1);
    (harness, file)
}

fn pattern_marks(harness: &Harness<'_, Editor>) -> Vec<(usize, std::ops::Range<usize>)> {
    (harness.state().pattern.model().marks().iter())
        .map(|m| (m.line, m.span.clone()))
        .collect()
}

#[test]
fn typing_then_saving_writes_the_bytes_typed_and_sends_the_line() {
    use reuben_native::test_support::within;
    within(crate::engine::test_support::HANG_SECS, || {
        let scratch = Scratch::new("ui_pattern_save");
        let config = TempConfig::new();
        let (mut harness, file) = pattern_panel(&scratch, &config, "");

        harness
            .get_by_label("Pattern text")
            .type_text("/pattern/in  0 [1 2]*2 ");
        harness.run_steps(2);
        assert!(
            harness.query_by_label("unsaved").is_some(),
            "the dirty mark"
        );
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::S);
        harness.run_steps(2);

        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "/pattern/in  0 [1 2]*2 "
        );
        assert!(harness.query_by_label("unsaved").is_none());
        assert!(
            harness
                .query_by_label("queued /pattern/in (line 1)")
                .is_some(),
            "the engine queued the line"
        );
        assert_eq!(pattern_marks(&harness), []);
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn ctrl_enter_sends_only_the_caret_line() {
    use reuben_native::test_support::within;
    within(crate::engine::test_support::HANG_SECS, || {
        let scratch = Scratch::new("ui_pattern_line");
        let config = TempConfig::new();
        // The second line's address reaches no input, so the engine refuses it if it is sent.
        let (mut harness, _) = pattern_panel(&scratch, &config, "/pattern/in 0 1\n/nowhere/in 3\n");

        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
        harness.run_steps(2);
        assert!(harness
            .query_by_label("queued /pattern/in (line 1)")
            .is_some());
        assert_eq!(pattern_marks(&harness), [], "the line below was not sent");
        assert_eq!(
            harness.state().pattern.model().buffer(),
            "/pattern/in 0 1\n/nowhere/in 3\n",
            "no newline was typed"
        );

        harness.key_press(egui::Key::ArrowDown);
        harness.run_steps(1);
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
        harness.run_steps(2);
        assert_eq!(
            pattern_marks(&harness),
            [(1, 0..11)],
            "the address was refused"
        );
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn a_refused_line_is_marked_and_the_mark_clears_when_the_line_is_edited() {
    use reuben_native::test_support::within;
    within(crate::engine::test_support::HANG_SECS, || {
        let scratch = Scratch::new("ui_pattern_refused");
        let config = TempConfig::new();
        let (mut harness, _) =
            pattern_panel(&scratch, &config, "# a tune\n/pattern/in 0 [1\n# the end\n");

        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::S);
        harness.run_steps(2);
        assert_eq!(
            harness.state().pattern.model().buffer(),
            "# a tune\n/pattern/in 0 [1\n# the end\n"
        );
        assert!(harness.get_by_label("Pattern text").is_focused());
        // `unclosed '['`, at the bracket.
        assert_eq!(pattern_marks(&harness), [(1, 14..15)]);
        // Beneath its own line, the second: in the row of room under it, after two rows of text.
        // The message is set in the text's font, so its height is a row's.
        let text_box = harness.get_by_label("Pattern text").rect();
        let message = harness.get_by_label_contains("unclosed").rect();
        let row = message.height();
        let below = message.top() - text_box.top();
        assert!(
            (2.0 * row..2.0 * row + 8.0).contains(&below),
            "the message is {below} below the box's top; a row is {row}"
        );
        assert!(
            message.left() < text_box.left() + 8.0,
            "under the line's start"
        );

        harness.key_press(egui::Key::Escape);
        harness.run_steps(1);
        assert!(
            harness.get_by_label("Pattern text").is_focused(),
            "Escape does nothing"
        );
        harness.key_press(egui::Key::ArrowDown);
        harness.key_press(egui::Key::End);
        harness.run_steps(1);
        harness.get_by_label("Pattern text").type_text("]");
        harness.run_steps(2);
        assert_eq!(
            pattern_marks(&harness),
            [],
            "editing the line clears its mark"
        );
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn the_pattern_panel_is_not_offered_with_nothing_open() {
    let scratch = Scratch::new("ui_pattern_empty_window");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    harness.get_by_label("Pattern").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("PATTERN FILE").is_some());

    file_close(&mut harness);
    assert!(harness.query_by_label("PATTERN FILE").is_none());
    assert!(harness.query_by_label("Pattern").is_none());
    assert!(harness.query_by_label("Open…").is_none());
}

#[test]
fn the_session_feedback_is_in_the_message_strip() {
    let scratch = Scratch::new("ui_message_strip_feedback");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    let session = editor.session.as_mut().expect("a session");
    *session.feedback_mut() = Some(Feedback::Conflict {
        source: top.display().to_string(),
    });
    let harness = harness(editor);

    let canvas = harness.get_by_label("Add node").rect().top();
    let banner = harness.get_by_label_contains("did not land").rect();
    assert!(
        banner.bottom() <= canvas,
        "the banner at {banner:?} is below y = {canvas}"
    );
}

#[test]
fn many_rejection_details_do_not_grow_the_message_strip_without_bound() {
    let scratch = Scratch::new("ui_feedback_bounded");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    let errors = (0..200)
        .map(|n| reuben_api::authoring::Diag {
            node: None,
            port: None,
            message: format!("fault {n}"),
        })
        .collect();
    let session = editor.session.as_mut().expect("a session");
    *session.feedback_mut() = Some(Feedback::Rejected {
        source: top.display().to_string(),
        hash: String::new(),
        errors,
        pre_existing: 0,
        notes: Vec::new(),
    });
    let harness = harness(editor);
    harness.get_by_label("Dismiss");
    let canvas = harness.get_by_label("Add node").rect().top();
    assert!(
        canvas < 500.0,
        "200 errors pushed the canvas to y = {canvas}"
    );
}

/// The labels of everything the instrument view draws around the canvas.
const AROUND: [&str; 4] = ["Inspector", "Pattern", "MIDI map", "CONTROLS"];

/// Assert that none of the instrument view's panels, tabs or rows is drawn, and that the window
/// holds its one quiet line.
fn assert_empty_window(harness: &Harness<'_, Editor>) {
    for label in AROUND {
        assert!(
            harness.query_by_label_contains(label).is_none(),
            "{label:?} is drawn in the empty window"
        );
    }
    assert!(harness.query_by_label_contains("Meters:").is_none());
    assert!(harness.query_by_label("PATTERN FILE").is_none());
    harness.get_by_label(EMPTY_WINDOW);
}

#[test]
fn with_nothing_open_close_undo_and_redo_are_greyed() {
    let config = TempConfig::new();
    let mut harness = harness(attached("127.0.0.1:1".to_string(), &config, None));
    open_menu(&mut harness, "File");
    assert!(harness.get_by_label("Close").accesskit_node().is_disabled());
    open_menu(&mut harness, "Edit");
    for item in ["Undo", "Redo"] {
        assert!(
            harness
                .get_by_label_contains(item)
                .accesskit_node()
                .is_disabled(),
            "{item} is live with nothing open"
        );
    }
}

#[test]
fn with_no_instrument_the_window_is_empty_but_for_its_one_line() {
    let config = TempConfig::new();
    // Nothing listens there: no engine, no session, and the controls panel never loaded.
    let mut harness = harness(attached("127.0.0.1:1".to_string(), &config, None));
    assert_empty_window(&harness);
    // Nothing but the line is drawn in the central area: where the engine is lives on its indicator.
    assert!(harness.query_by_label_contains("engine on").is_none());
    hover_indicator(&mut harness, "Engine");
    harness.get_by_label_contains("127.0.0.1:1");
}

#[test]
fn closing_an_open_instrument_empties_the_whole_window() {
    let scratch = Scratch::new("ui_takeover_from_open");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    harness.get_by_label("Pattern").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("PATTERN FILE").is_some());
    assert!(harness.query_by_label_contains("Meters:").is_some());
    assert!(harness.query_by_label(EMPTY_WINDOW).is_none());

    file_close(&mut harness);
    assert_empty_window(&harness);
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_engine_that_failed_to_start_says_why_on_its_indicator_not_in_the_empty_window() {
    let scratch = Scratch::new("ui_takeover_engine_error");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.engine = Engine::not_started("io-map does-not-exist.json: no such file");
    editor.session = None;
    let mut harness = harness(editor);
    assert!(harness
        .query_by_label_contains("does-not-exist.json")
        .is_none());
    harness.get_by_label(EMPTY_WINDOW);

    hover_indicator(&mut harness, "Engine");
    harness.get_by_label_contains("does-not-exist.json: no such file");
}

/// [`instrument`], with an enum input `mode` and a note input `notes` after `gain`.
fn three_inputs(scratch: &Scratch) -> PathBuf {
    let top = instrument(scratch);
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    for (name, type_name, value) in [
        ("mode", "FilterMode", Some(json!("Lp"))),
        ("notes", "note", None),
    ] {
        let added = add_instrument_interface_input(
            &AddInstrumentInterfaceInput {
                source: source.clone(),
                name: name.to_string(),
                type_name: type_name.to_string(),
                value,
                ..Default::default()
            },
            &store,
        )
        .expect("the input is added");
        assert!(added.output.written, "{:?}", added.output.report);
    }
    top
}

/// One screen control as `(bind, label, widget)`.
type Written = (String, Option<String>, Option<String>);

/// The controls of `lib/surfaces/ui.json`; `None` while it does not exist.
fn screen_doc(scratch: &Scratch) -> Option<Vec<Written>> {
    let text = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).ok()?;
    let doc = reuben_api::surface::SurfaceDoc::parse(&text).expect("the surface doc parses");
    Some(
        (doc.controls.into_iter())
            .map(|c| (c.bind, c.label, c.widget))
            .collect(),
    )
}

/// `(bind, label, widget)` as [`screen_doc`] reads it.
fn control(bind: &str, label: Option<&str>, widget: Option<&str>) -> Written {
    (
        bind.to_string(),
        label.map(str::to_string),
        widget.map(str::to_string),
    )
}

fn undo_steps(harness: &Harness<'_, Editor>) -> bool {
    let session = harness.state().session.as_ref().expect("a session");
    session
        .undo()
        .next(crate::session::Direction::Undo)
        .is_some()
}

/// Turn the controls panel's edit mode on.
fn edit_mode(harness: &mut Harness<'_, Editor>) {
    // The menu bar's Edit is the first; the panel's toggle is the last.
    harness
        .get_all_by_role_and_label(egui::accesskit::Role::Button, "Edit")
        .last()
        .expect("the controls panel's Edit")
        .click();
    harness.run_steps(2);
    assert!(harness.state().controls.editing());
}

fn edit_mode_off(harness: &mut Harness<'_, Editor>) {
    // The menu bar's Edit is the first; the panel's toggle is the last.
    harness
        .get_all_by_role_and_label(egui::accesskit::Role::Button, "Edit")
        .last()
        .expect("the controls panel's Edit")
        .click();
    harness.run_steps(2);
    assert!(!harness.state().controls.editing());
}

/// Where the edit-mode overlay of the control driving `bind` is.
fn overlay(harness: &Harness<'_, Editor>, bind: &str) -> egui::Rect {
    let suffix = format!("({bind})");
    harness
        .get_by(|node| node.label().is_some_and(|l| l.ends_with(&suffix)))
        .rect()
}

/// Open the popup of the control driving `bind`, closing any popup open first.
fn open_popup(harness: &mut Harness<'_, Editor>, bind: &str) {
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    let suffix = format!("({bind})");
    harness
        .get_by(|node| node.label().is_some_and(|l| l.ends_with(&suffix)))
        .click_secondary();
    harness.run_steps(2);
    assert!(harness.state().controls.popup_open(), "the popup opened");
}

/// Remove the control driving `bind` through its popup.
fn remove(harness: &mut Harness<'_, Editor>, bind: &str) {
    open_popup(harness, bind);
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Remove")
        .click();
    harness.run_steps(4);
}

/// Pick `widget` in the popup of the control driving `bind`.
fn pick_widget(harness: &mut Harness<'_, Editor>, bind: &str, widget: &str) {
    open_popup(harness, bind);
    harness.get_by_label(widget).click();
    harness.run_steps(4);
}

/// Press the pointer at `from` and move it to `to` a step a frame, holding it there.
fn hold(harness: &mut Harness<'_, Editor>, from: egui::Pos2, to: egui::Pos2) {
    harness.drag_at(from);
    harness.run_steps(1);
    for step in 1..=4 {
        harness.hover_at(from + (to - from) * (step as f32 / 4.0));
        harness.run_steps(1);
    }
}

/// [`hold`], then let go at `to`.
fn drag(harness: &mut Harness<'_, Editor>, from: egui::Pos2, to: egui::Pos2) {
    hold(harness, from, to);
    harness.drop_at(to);
    harness.run_steps(4);
}

/// A control's `at` and `span`, as a surface doc holds them.
type Layout = (Option<[usize; 2]>, Option<[usize; 2]>);

/// The `at` of every control of `lib/surfaces/ui.json`, and its `span`, in doc order.
fn cells(scratch: &Scratch) -> Vec<Layout> {
    let text = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).expect("the doc");
    let doc = reuben_api::surface::SurfaceDoc::parse(&text).expect("the surface doc parses");
    doc.controls.iter().map(|c| (c.at, c.span)).collect()
}

/// Type `text` over the label field of the control driving `bind`, in its popup, and press Enter.
fn relabel(harness: &mut Harness<'_, Editor>, bind: &str, text: &str) {
    use egui::accesskit::Role;
    open_popup(harness, bind);
    harness.get_by_role_and_label(Role::TextInput, bind).focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness
        .get_by_role_and_label(Role::TextInput, bind)
        .type_text(text);
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);
}

fn click_nth(harness: &mut Harness<'_, Editor>, label: &str, nth: usize) {
    harness
        .get_all_by_role_and_label(egui::accesskit::Role::Button, label)
        .nth(nth)
        .unwrap_or_else(|| panic!("no {label} number {nth}"))
        .click();
    harness.run_steps(4);
}

/// Click the Edit menu's `Undo` or `Redo`.
fn undo(harness: &mut Harness<'_, Editor>, label: &str) {
    open_menu(harness, "Edit");
    // The item's label carries its shortcut too; the edit banner's text also names Undo.
    harness
        .get_by(|node| {
            node.role() != egui::accesskit::Role::Label
                && node.label().is_some_and(|l| l.starts_with(label))
        })
        .click();
    harness.run_steps(4);
}

#[test]
fn the_first_edit_writes_the_generated_panel_and_records_no_undo_step() {
    let scratch = Scratch::new("ui_surface_first_edit");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    assert_eq!(screen_doc(&scratch), None);

    let written = crate::edit::test_support::writes();
    relabel(&mut harness, "gain", "Level");

    assert_eq!(
        screen_doc(&scratch),
        Some(vec![
            control("gain", Some("Level"), Some("fader")),
            control("mode", None, Some("selector")),
            control("notes", None, Some("keyboard")),
        ])
    );
    assert_eq!(crate::edit::test_support::writes(), written + 3);
    assert!(
        !undo_steps(&harness),
        "creating the doc is not an undo step"
    );
    assert_eq!(harness.state().controls.binds(), ["gain", "mode", "notes"]);
    assert!(harness.state().controls.editing(), "edit mode stays on");
}

#[test]
fn relabelling_and_removing_are_each_an_undo_step() {
    let scratch = Scratch::new("ui_surface_steps");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    relabel(&mut harness, "gain", "Level");
    let created = screen_doc(&scratch).expect("created");

    relabel(&mut harness, "gain", "Louder");
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0],
        control("gain", Some("Louder"), Some("fader"))
    );
    undo(&mut harness, "Undo");
    assert_eq!(screen_doc(&scratch).as_ref(), Some(&created));
    undo(&mut harness, "Redo");
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0].1.as_deref(),
        Some("Louder")
    );

    let binds = |scratch: &Scratch| -> Vec<String> {
        (screen_doc(scratch).expect("the doc").into_iter())
            .map(|c| c.0)
            .collect()
    };
    remove(&mut harness, "notes");
    assert_eq!(binds(&scratch), ["gain", "mode"]);
    undo(&mut harness, "Undo");
    assert_eq!(binds(&scratch), ["gain", "mode", "notes"]);
    undo(&mut harness, "Redo");
    assert_eq!(binds(&scratch), ["gain", "mode"]);
    assert_eq!(harness.state().controls.binds(), ["gain", "mode"]);
}

#[test]
fn add_lists_only_the_inputs_no_control_binds_and_appends_the_one_picked() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_surface_add");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    remove(&mut harness, "notes");
    remove(&mut harness, "gain");
    assert_eq!(
        screen_doc(&scratch),
        Some(vec![control("mode", None, Some("selector"))])
    );

    harness.get_by_label("+ add").click();
    harness.run_steps(2);
    let offered = |harness: &Harness<'_, Editor>, bind| {
        (harness.query_by_role_and_label(Role::Button, bind)).is_some()
    };
    assert!(offered(&harness, "gain"));
    assert!(offered(&harness, "notes"));
    assert!(!offered(&harness, "mode"), "a bound input is not offered");
    harness.get_by_role_and_label(Role::Button, "notes").click();
    harness.run_steps(4);

    assert_eq!(
        screen_doc(&scratch),
        Some(vec![
            control("mode", None, Some("selector")),
            control("notes", None, Some("keyboard")),
        ])
    );
}

#[test]
fn a_widget_that_cannot_drive_its_input_is_refused_and_the_doc_left_as_it_is() {
    let scratch = Scratch::new("ui_surface_refused_widget");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    relabel(&mut harness, "gain", "Level");
    let before = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).expect("created");
    let written = crate::edit::test_support::writes();

    pick_widget(&mut harness, "gain", "chord-button");

    let after = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).expect("still there");
    assert_eq!(after, before);
    assert_eq!(crate::edit::test_support::writes(), written);
    let session = harness.state().session.as_ref().expect("a session");
    let feedback = format!("{:?}", session.feedback().expect("the refusal is said"));
    assert!(feedback.contains("chord-button"), "{feedback}");
}

#[test]
fn a_control_the_panel_skips_is_shown_in_edit_mode_and_can_be_removed() {
    let scratch = Scratch::new("ui_surface_skipped");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    std::fs::create_dir_all(scratch.path("lib/surfaces")).expect("the surfaces directory");
    std::fs::write(
        scratch.path("lib/surfaces/ui.json"),
        r#"{"surface_version": 1, "instrument": "ui", "controls": [
            {"bind": "gain", "widget": "xy-pad"}, {"bind": "gain"}]}"#,
    )
    .expect("the doc is written");
    let mut harness = harness(editor(&top, &config));
    assert_eq!(harness.state().controls.binds(), ["gain"]);
    edit_mode(&mut harness);

    assert!(harness.query_by_label_contains("skipped:").is_some());
    click_nth(&mut harness, "×", 0);

    assert_eq!(
        screen_doc(&scratch),
        Some(vec![control("gain", None, None)])
    );
    assert!(harness.query_by_label_contains("skipped:").is_none());
}

#[test]
fn in_edit_mode_nothing_is_sent() {
    use std::sync::atomic::Ordering;

    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_surface_edit_mode_sends_nothing");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let proxy = Stalling::before(played.engine_addr().expect("bound").to_string());
        let mut harness = harness(attached(proxy.addr.clone(), &config, None));
        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor.session.is_some()
        });
        step_until(&mut harness, "built the panel", |editor| {
            editor.controls.value("level").is_some()
        });
        edit_mode(&mut harness);

        let slider = control_slider(&harness).rect().center();
        control_slider(&harness).focus();
        harness.run_steps(1);
        harness.key_press(egui::Key::ArrowRight);
        harness.run_steps(1);
        harness.drag_at(slider);
        harness.run_steps(1);
        harness.hover_at(slider + egui::vec2(40.0, 0.0));
        harness.run_steps(1);
        harness.drop_at(slider + egui::vec2(40.0, 0.0));
        harness.run_steps(4);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(proxy.sends.load(Ordering::Acquire), 0, "edit mode sent");

        // The same gesture with edit mode off does send, so the count above means something.
        edit_mode_off(&mut harness);
        control_slider(&harness).focus();
        harness.run_steps(1);
        harness.key_press(egui::Key::ArrowRight);
        harness.run_steps(1);
        step_until(&mut harness, "sent the move", |_| {
            proxy.sends.load(Ordering::Acquire) > 0
        });
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_creation_holding_a_refused_widget_writes_nothing() {
    let scratch = Scratch::new("ui_surface_refused_creation");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    let written = crate::edit::test_support::writes();

    pick_widget(&mut harness, "notes", "fader");

    assert_eq!(
        screen_doc(&scratch),
        None,
        "no part of the panel is written"
    );
    assert_eq!(crate::edit::test_support::writes(), written);
    assert!(harness.query_by_label_contains("cannot drive").is_some());
}

/// Close the popup, if one is open.
fn close_popup(harness: &mut Harness<'_, Editor>) {
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(!harness.state().controls.popup_open());
}

/// [`three_inputs`] in edit mode, its surface doc created by relabelling `gain` and no popup open.
/// On the grid `gain` covers cells 0,0 and 0,1, `mode` is at 1,0 and `notes` spans row 2.
fn created(scratch: &Scratch, config: &TempConfig) -> Harness<'static, Editor> {
    let top = three_inputs(scratch);
    let mut harness = harness(editor(&top, config));
    edit_mode(&mut harness);
    relabel(&mut harness, "gain", "Level");
    close_popup(&mut harness);
    assert_eq!(
        cells(scratch),
        [
            (Some([0, 0]), None),
            (Some([1, 0]), None),
            (Some([0, 2]), None)
        ]
    );
    harness
}

/// How far apart, in points, two neighbouring grid columns are.
fn column(harness: &Harness<'_, Editor>) -> f32 {
    overlay(harness, "mode").left() - overlay(harness, "gain").left()
}

#[test]
fn a_drop_on_free_cells_is_one_place_and_one_undo_step() {
    let scratch = Scratch::new("ui_surface_drop_free");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    let before = cells(&scratch);
    let written = crate::edit::test_support::writes();

    let gain = overlay(&harness, "gain").center();
    let step = column(&harness);
    drag(&mut harness, gain, gain + egui::vec2(2.0 * step, 0.0));

    assert_eq!(crate::edit::test_support::writes(), written + 1);
    let after = cells(&scratch);
    assert_eq!(after[0], (Some([2, 0]), None));
    assert_eq!(after[1..], before[1..], "nothing else moved");
    undo(&mut harness, "Undo");
    assert_eq!(cells(&scratch), before);
}

#[test]
fn a_held_control_previews_exactly_what_its_drop_writes() {
    let scratch = Scratch::new("ui_surface_preview");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    let written = crate::edit::test_support::writes();

    // `gain` dropped onto `mode`, which is pushed down, and pushes `notes` down in turn.
    let from = overlay(&harness, "gain").center();
    let onto = overlay(&harness, "mode").center();
    hold(&mut harness, from, onto);
    let previewed = (harness.state().controls.previewed())
        .expect("a place is previewed")
        .expect("the place is one the verb makes");
    assert_eq!(
        crate::edit::test_support::writes(),
        written,
        "nothing is written while held"
    );
    assert_eq!(previewed[0], Some([1, 0]));
    assert!(
        previewed[1].is_some_and(|[_, row]| row >= 2),
        "{previewed:?}"
    );
    harness.drop_at(onto);
    harness.run_steps(4);

    assert_eq!(crate::edit::test_support::writes(), written + 1);
    let landed: Vec<Option<[usize; 2]>> = cells(&scratch).iter().map(|c| c.0).collect();
    assert_eq!(landed, previewed);
    assert!(harness.state().controls.previewed().is_none());
}

#[test]
fn dragging_a_corner_resizes_the_control_as_one_place() {
    let scratch = Scratch::new("ui_surface_resize");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    let written = crate::edit::test_support::writes();

    let corner = overlay(&harness, "mode").right_bottom() - egui::vec2(3.0, 3.0);
    let step = column(&harness);
    drag(&mut harness, corner, corner + egui::vec2(step, 0.0));

    assert_eq!(crate::edit::test_support::writes(), written + 1);
    assert_eq!(cells(&scratch)[1], (Some([1, 0]), Some([2, 1])));
}

#[test]
fn a_first_drop_on_the_generated_panel_writes_it_with_the_control_placed() {
    let scratch = Scratch::new("ui_surface_first_drop");
    let config = TempConfig::new();
    let top = three_inputs(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    let written = crate::edit::test_support::writes();

    let gain = overlay(&harness, "gain").center();
    let step = column(&harness);
    drag(&mut harness, gain, gain + egui::vec2(2.0 * step, 0.0));

    assert_eq!(
        screen_doc(&scratch),
        Some(vec![
            control("gain", None, Some("fader")),
            control("mode", None, Some("selector")),
            control("notes", None, Some("keyboard")),
        ])
    );
    assert_eq!(
        crate::edit::test_support::writes(),
        written + 4,
        "the generated panel's three controls, then the place"
    );
    let ats: Vec<Option<[usize; 2]>> = cells(&scratch).iter().map(|c| c.0).collect();
    assert_eq!(ats, [Some([2, 0]), Some([1, 0]), Some([0, 2])]);
    assert!(
        !undo_steps(&harness),
        "creating the doc is not an undo step"
    );
}

#[test]
fn each_popup_field_commits_as_one_set() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_surface_popup_fields");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    let written = crate::edit::test_support::writes();

    relabel(&mut harness, "gain", "Louder");
    assert_eq!(crate::edit::test_support::writes(), written + 1);
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0],
        control("gain", Some("Louder"), Some("fader"))
    );

    assert!(
        harness.state().controls.popup_open(),
        "it stays open past a commit"
    );
    harness
        .get_by_role_and_label(Role::TextInput, "min")
        .focus();
    harness.run_steps(2);
    harness
        .get_by_role_and_label(Role::TextInput, "min")
        .type_text("0.25");
    harness.run_steps(2);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);
    assert_eq!(crate::edit::test_support::writes(), written + 2);
    let text = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).expect("the doc");
    let doc = reuben_api::surface::SurfaceDoc::parse(&text).expect("it parses");
    assert_eq!(doc.controls[0].min, Some(0.25));
    assert_eq!(
        doc.controls[0].at,
        Some([0, 0]),
        "a set leaves the layout alone"
    );

    pick_widget(&mut harness, "gain", "radial");
    assert_eq!(crate::edit::test_support::writes(), written + 3);
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0],
        control("gain", Some("Louder"), Some("radial"))
    );
}

#[test]
fn a_widget_whose_footprint_does_not_fit_is_refused_beside_the_picker() {
    let scratch = Scratch::new("ui_surface_popup_refusal");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    // `gain` as a knob covers one cell, and `mode` is put in the one below it.
    pick_widget(&mut harness, "gain", "radial");
    close_popup(&mut harness);
    let mode = overlay(&harness, "mode").center();
    // `notes` is two rows below `mode`.
    let row = (overlay(&harness, "notes").top() - overlay(&harness, "mode").top()) / 2.0;
    let step = column(&harness);
    drag(&mut harness, mode, mode + egui::vec2(-step, row));
    let before = cells(&scratch);
    assert_eq!(before[1].0, Some([0, 1]));
    let written = crate::edit::test_support::writes();

    // A fader is two cells tall, and the one below `gain` is taken.
    pick_widget(&mut harness, "gain", "fader");

    assert_eq!(crate::edit::test_support::writes(), written);
    assert_eq!(cells(&scratch), before);
    assert!(harness.state().controls.popup_open());
    let picker = harness.get_by_label("fader").rect();
    let remove = harness.get_by_label("Remove").rect();
    // The session's feedback in the message strip says it too.
    let said: Vec<egui::Rect> = (harness.get_all_by_label_contains("no place on the grid"))
        .map(|node| node.rect())
        .collect();
    assert!(
        (said.iter()).any(|said| picker.bottom() <= said.top() && said.bottom() <= remove.top()),
        "the refusal is said in the popup, under the picker: {said:?}, {picker:?}, {remove:?}"
    );
}

#[test]
fn the_popup_stays_open_while_typed_in_and_closes_on_escape_or_a_click_away() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_surface_popup_focus");
    let config = TempConfig::new();
    let mut harness = created(&scratch, &config);
    let away = harness.get_by_label("CONTROLS").rect().center();
    let click_away = |harness: &mut Harness<'_, Editor>| {
        harness.drag_at(away);
        harness.run_steps(1);
        harness.drop_at(away);
        harness.run_steps(4);
    };

    open_popup(&mut harness, "gain");
    harness
        .get_by_role_and_label(Role::TextInput, "gain")
        .focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness
        .get_by_role_and_label(Role::TextInput, "gain")
        .type_text("Typed");
    harness.run_steps(2);
    click_away(&mut harness);
    assert!(
        harness.state().controls.popup_open(),
        "a click away while typing leaves it open"
    );
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0].1.as_deref(),
        Some("Typed"),
        "and commits what was typed"
    );
    click_away(&mut harness);
    assert!(
        !harness.state().controls.popup_open(),
        "with nothing typed in, it closes"
    );

    open_popup(&mut harness, "gain");
    harness
        .get_by_role_and_label(Role::TextInput, "gain")
        .focus();
    harness.run_steps(2);
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert!(
        !harness.state().controls.popup_open(),
        "Escape closes it, even from a field"
    );
}

/// [`three_inputs`] in edit mode over a surface doc whose first control the panel skips, before
/// a `gain` fader and `mode`; the popup of the fader is open, its label field typed `Typed` into
/// and still focused. Returns where the skipped control's `×` is.
fn typing_after_a_skipped_control(
    scratch: &Scratch,
    config: &TempConfig,
) -> (Harness<'static, Editor>, egui::Pos2) {
    use egui::accesskit::Role;

    let top = three_inputs(scratch);
    std::fs::create_dir_all(scratch.path("lib/surfaces")).expect("the surfaces directory");
    std::fs::write(
        scratch.path("lib/surfaces/ui.json"),
        r#"{"surface_version": 1, "instrument": "ui", "controls": [
            {"bind": "gain", "widget": "xy-pad"}, {"bind": "gain"}, {"bind": "mode"}]}"#,
    )
    .expect("the doc is written");
    let mut harness = harness(editor(&top, config));
    edit_mode(&mut harness);
    assert!(harness.query_by_label_contains("skipped:").is_some());
    open_popup(&mut harness, "gain");
    harness
        .get_by_role_and_label(Role::TextInput, "gain")
        .focus();
    harness.run_steps(2);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness
        .get_by_role_and_label(Role::TextInput, "gain")
        .type_text("Typed");
    harness.run_steps(2);
    let remove = (harness.get_all_by_role_and_label(Role::Button, "×").next())
        .expect("the skipped control's remove")
        .rect()
        .center();
    (harness, remove)
}

#[test]
fn another_client_removing_a_control_before_the_popups_closes_it() {
    let scratch = Scratch::new("ui_surface_popup_shift");
    let config = TempConfig::new();
    let (mut harness, _) = typing_after_a_skipped_control(&scratch, &config);
    let channel = harness.state().engine.channel().expect("the engine runs");
    let top = scratch.path("lib/ui.json").display().to_string();
    let args = json!({"source": top, "surface": "screen", "index": 0});
    reuben_api::engine::call_tool("remove_instrument_surface_control", &args, &channel)
        .expect("the remove ran");

    step_until(&mut harness, "closed the popup", |editor| {
        !editor.controls.popup_open()
    });
    assert_eq!(
        screen_doc(&scratch),
        Some(vec![
            control("gain", None, None),
            control("mode", None, None)
        ]),
        "`mode` shifted up into the popup's place"
    );
}

#[test]
fn a_popup_commit_and_a_click_in_the_same_frame_keep_the_commit() {
    let scratch = Scratch::new("ui_surface_popup_same_frame");
    let config = TempConfig::new();
    let (mut harness, remove) = typing_after_a_skipped_control(&scratch, &config);

    // The click's release takes focus from the field, which commits, and clicks the `×`.
    harness.drag_at(remove);
    harness.run_steps(1);
    harness.drop_at(remove);
    harness.run_steps(4);

    assert_eq!(
        screen_doc(&scratch),
        Some(vec![
            control("gain", None, Some("xy-pad")),
            control("gain", Some("Typed"), None),
            control("mode", None, None)
        ]),
        "what was typed is written, and the click that took the field's focus is not made"
    );
}

#[test]
fn a_popup_commit_and_a_width_step_in_the_same_frame_keep_the_commit() {
    let scratch = Scratch::new("ui_surface_popup_stepper");
    let config = TempConfig::new();
    let (mut harness, _) = typing_after_a_skipped_control(&scratch, &config);
    let wider = harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "+")
        .rect()
        .center();

    harness.drag_at(wider);
    harness.run_steps(1);
    harness.drop_at(wider);
    harness.run_steps(4);

    let text = std::fs::read_to_string(scratch.path("lib/surfaces/ui.json")).expect("the doc");
    let doc = reuben_api::surface::SurfaceDoc::parse(&text).expect("the surface doc parses");
    assert_eq!(doc.controls[1].label.as_deref(), Some("Typed"), "{doc:?}");
    assert_eq!(
        doc.cols, None,
        "the step that took the field's focus is not made"
    );
}

#[test]
fn an_edit_while_the_instrument_does_not_load_keeps_the_panel_still_playing() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_surface_held");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let source = top.display().to_string();
        let channel = harness.state().engine.channel().expect("the engine runs");
        edit_mode(&mut harness);
        relabel(&mut harness, "gain", "Level");

        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&top).expect("read")).expect("json");
        doc["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(json!({"type": "no_such_operator", "address": "/x"}));
        std::fs::write(&top, doc.to_string()).expect("write the broken instrument");
        channel.open(source, None).expect("the open ran");
        step_until(&mut harness, "held the broken instrument", |editor| {
            matches!(
                editor.session.as_ref().map(|s| s.status()),
                Some(Status::Held(_))
            )
        });
        harness.run_steps(2);

        relabel(&mut harness, "gain", "Louder");
        assert_eq!(
            screen_doc(&scratch).expect("the doc")[0].1.as_deref(),
            Some("Level"),
            "nothing is written while the instrument does not load"
        );
        assert_eq!(harness.state().controls.binds(), ["gain"]);
        assert!(harness.state().controls.editing());
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn an_edit_refused_against_a_doc_changed_by_hand_reads_it_again() {
    let scratch = Scratch::new("ui_surface_changed_by_hand");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    edit_mode(&mut harness);
    relabel(&mut harness, "gain", "Level");

    // Changed outside the verbs, so no `SurfaceChanged` reports it.
    std::fs::write(
        scratch.path("lib/surfaces/ui.json"),
        r#"{"surface_version": 1, "instrument": "ui", "controls": [{"bind": "gain", "label": "Hand"}]}"#,
    )
    .expect("the doc is written by hand");
    relabel(&mut harness, "gain", "Louder");
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0].1.as_deref(),
        Some("Hand"),
        "the edit against the old doc is refused"
    );

    relabel(&mut harness, "gain", "Louder");
    assert_eq!(
        screen_doc(&scratch).expect("the doc")[0].1.as_deref(),
        Some("Louder"),
        "the next edit lands on the doc read again"
    );
}

/// What `channel`'s server has open, by source and content hash.
fn plays(channel: &reuben_api::engine::Channel) -> (Option<String>, String) {
    let document = channel.get_document().expect("the server answers");
    (document.source, document.content_hash)
}

#[test]
fn file_close_closes_the_instrument_on_the_embedded_engine() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_file_close_embedded");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let channel = harness.state().engine.channel().expect("the engine runs");
        assert_eq!(plays(&channel).0, Some(top.display().to_string()));

        file_close(&mut harness);

        assert_eq!(plays(&channel), (None, String::new()));
        let editor = harness.state();
        assert!(editor.session.is_none());
        harness.get_by_label(EMPTY_WINDOW);
        assert_eq!(editor.canvas.instrument(), None);
        assert!(!harness.state_mut().metered());
        assert!(harness
            .query_by_label("Back to the open instrument")
            .is_none());
        // The engine's own `Closed`, heard after the close, changes nothing.
        harness.run_steps(4);
        assert!(harness.state().session.is_none());
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn file_close_closes_the_instrument_on_the_attached_engine_and_leaves_it_running() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_file_close_attached");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(attached(addr, &config, None));
        step_until(&mut harness, "opened what the engine plays", |editor| {
            editor.session.is_some()
        });

        file_close(&mut harness);

        assert_eq!(plays(&played.channel()), (None, String::new()));
        assert!(
            reuben_api::engine::get_engine_status(&played.channel(), "test")
                .output
                .reachable
        );
        // Long enough for the link to report the engine plays nothing, which opens nothing.
        let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < until {
            harness.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let editor = harness.state();
        assert!(editor.session.is_none());
        harness.get_by_label(EMPTY_WINDOW);
        assert!(
            !(editor.engine.report().iter()).any(|line| line.text.contains("built-in default rig")),
            "{:?}",
            editor.engine.report()
        );
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_close_by_another_client_empties_the_window() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_closed_by_another");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let channel = harness.state().engine.channel().expect("the engine runs");
        let closed = channel.close(None).expect("the close ran");
        assert!(
            matches!(closed, reuben_api::engine::SwapOutcome::Installed(ref r) if r.report.ok),
            "{closed:?}"
        );
        step_until(&mut harness, "followed the close", |editor| {
            editor.session.is_none()
        });
        let editor = harness.state();
        harness.get_by_label(EMPTY_WINDOW);
        assert_eq!(editor.canvas.instrument(), None);
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn refused_close_keeps_the_instrument_view() {
    let scratch = Scratch::new("ui_close_refused");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    let name = harness.state().canvas.instrument().map(str::to_owned);
    harness.state_mut().engine.shutdown();
    harness.state_mut().engine = Engine::not_started("io-map does-not-exist.json: no such file");
    harness.run_steps(2);

    file_close(&mut harness);

    let editor = harness.state();
    assert!(editor.session.is_some());
    assert_eq!(editor.canvas.instrument(), name.as_deref());
    harness.get_by_label_contains("was not closed");

    // Dismissing removes the warning and keeps the instrument view.
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert!(harness.query_by_label_contains("was not closed").is_none());
    assert!(harness.state().session.is_some());
}

#[test]
fn a_successful_close_clears_a_refused_one_and_empties_the_window() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_close_refused_then_ok");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        harness.state_mut().close_refused = Some("x was not closed: stale".into());
        harness.run_steps(2);
        file_close(&mut harness);
        let editor = harness.state();
        assert!(editor.session.is_none());
        harness.get_by_label(EMPTY_WINDOW);
        assert!(editor.close_refused.is_none());
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn panning_moves_nothing_relative_to_its_card() {
    let scratch = Scratch::new("ui_pan_ink");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    let ctx = harness.ctx.clone();
    let before = crate::canvas::last_card_path(&ctx).expect("a card is painted");

    let by = egui::vec2(37.0, 11.0);
    harness.state_mut().canvas.pan_by(by);
    harness.run_steps(2);
    let after = crate::canvas::last_card_path(&ctx).expect("a card is painted");

    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(&after) {
        assert!((*a + by - *b).length() < 1e-3, "{a:?} moved to {b:?}");
    }
}

/// [`instrument`] with two more `f32` interface inputs, `cutoff` and `drive`, at 0.5 in 0..1.
fn filter(scratch: &Scratch) -> PathBuf {
    let top = instrument(scratch);
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    for name in ["cutoff", "drive"] {
        let added = add_instrument_interface_input(
            &AddInstrumentInterfaceInput {
                source: source.clone(),
                name: name.to_string(),
                type_name: "f32".to_string(),
                value: Some(json!(0.5)),
                min: Some(0.0),
                max: Some(1.0),
                ..Default::default()
            },
            &store,
        )
        .expect("the input is added");
        assert!(added.output.written, "{:?}", added.output.report);
    }
    top
}

/// Each row of the MIDI map as `(bind, route)`, as the table last read it.
fn bound_routes(harness: &Harness<'_, Editor>) -> Vec<(String, String)> {
    (harness.state().midi_map.model().rows.iter())
        .map(|row| {
            let route = row.midi.as_ref().map(ToString::to_string);
            (row.bind.clone(), route.unwrap_or_default())
        })
        .collect()
}

fn bound(bind: &str, route: &str) -> (String, String) {
    (bind.to_string(), route.to_string())
}

/// Append a route to the MIDI map through the server, behind the editor's back, and frame until
/// the editor has read it.
fn map_cc(harness: &mut Harness<'_, Editor>, top: &Path, bind: &str, channel: u8, cc: u8) {
    use reuben_api::engine::call_tool;
    let rows = harness.state().midi_map.model().rows.len();
    let engine = harness.state().engine.channel().expect("the engine runs");
    let args = json!({
        "source": top.display().to_string(), "surface": "midi",
        "control": {"bind": bind, "midi": {"kind": "cc", "channel": channel, "cc": cc}}
    });
    let set = call_tool("set_instrument_surface_control", &args, &engine).expect("the edit ran");
    assert_eq!(set.output["written"], true, "{}", set.output);
    step_until(harness, "read the appended route", |editor| {
        editor.midi_map.model().rows.len() == rows + 1
    });
}

/// Right-click the Controls panel's control labelled `label`.
fn right_click(harness: &mut Harness<'_, Editor>, label: &str) {
    harness
        .get_by_role_and_label(egui::accesskit::Role::Slider, label)
        .click_secondary();
    harness.run_steps(2);
}

/// Arm `bind` from the menu of its control, labelled `label`, and frame until learn's first answer
/// is in, so a message sent now is new. Holds only while nothing polled before the arm: the inputs
/// are then unknown until the first answer since it.
fn learn_from_control(harness: &mut Harness<'_, Editor>, label: &str, bind: &str) {
    assert!(
        harness.state().learn.inputs().is_none(),
        "nothing polled yet"
    );
    right_click(harness, label);
    harness.get_by_label("Learn MIDI…").click();
    harness.run_steps(2);
    assert!(matches!(
        harness.state().learn.armed(),
        Some((armed, Origin::Control)) if armed == bind
    ));
    step_until(harness, "hear the engine's inputs", |editor| {
        editor.learn.inputs().is_some()
    });
}

#[test]
fn learn_from_a_control_appends_a_route_and_tags_it() {
    let scratch = Scratch::new("ui_control_learn");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });

    learn_from_control(&mut harness, "Cutoff", "cutoff");
    // The tag area reads what learn says while armed.
    let prompt = harness.state().learn.prompt().expect("armed");
    harness.get_by_label(&prompt);
    send_midi_on(&harness, 1, 74);
    step_until(&mut harness, "write the learned route", |editor| {
        editor.learn.armed().is_none() && !editor.midi_map.model().rows.is_empty()
    });
    step_for(&mut harness, WINDOW);
    assert_eq!(
        bound_routes(&harness),
        [bound("cutoff", "cc 74 on channel 1")]
    );
    harness.run_steps(2);
    harness.get_by_label("CC74 ch1");
    harness.state_mut().engine.shutdown();
}

#[test]
fn learning_onto_a_second_input_stacks() {
    let scratch = Scratch::new("ui_control_learn_stacks");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });
    map_cc(&mut harness, &top, "cutoff", 1, 74);

    learn_from_control(&mut harness, "Drive", "drive");
    send_midi_on(&harness, 1, 74);
    step_until(&mut harness, "write the learned route", |editor| {
        editor.midi_map.model().rows.len() == 2
    });
    assert_eq!(
        bound_routes(&harness),
        [
            bound("cutoff", "cc 74 on channel 1"),
            bound("drive", "cc 74 on channel 1")
        ]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn unlearn_all_removes_every_route_in_one_undo() {
    let scratch = Scratch::new("ui_control_unlearn_all");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    map_cc(&mut harness, &top, "cutoff", 1, 74);
    map_cc(&mut harness, &top, "drive", 1, 1);
    map_cc(&mut harness, &top, "cutoff", 2, 20);
    let original = bound_routes(&harness);
    harness.run_steps(2);

    right_click(&mut harness, "Cutoff");
    harness.get_by_label("Unlearn all").click();
    step_until(&mut harness, "remove cutoff's routes", |editor| {
        editor.midi_map.model().rows.len() == 1
    });
    assert_eq!(
        bound_routes(&harness),
        [bound("drive", "cc 1 on channel 1")]
    );

    undo(&mut harness, "Undo");
    step_until(&mut harness, "restore both routes", |editor| {
        editor.midi_map.model().rows.len() == 3
    });
    assert_eq!(bound_routes(&harness), original);
    harness.state_mut().engine.shutdown();
}

#[test]
fn unlearn_one_removes_only_that_route() {
    let scratch = Scratch::new("ui_control_unlearn_one");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    map_cc(&mut harness, &top, "cutoff", 1, 74);
    map_cc(&mut harness, &top, "cutoff", 2, 20);
    harness.run_steps(2);

    right_click(&mut harness, "Cutoff");
    harness.get_by_label("Unlearn CC20 ch2").click();
    step_until(&mut harness, "remove the route", |editor| {
        editor.midi_map.model().rows.len() == 1
    });
    assert_eq!(
        bound_routes(&harness),
        [bound("cutoff", "cc 74 on channel 1")]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn stop_learning_on_the_armed_control_disarms() {
    let scratch = Scratch::new("ui_control_stop_learning");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    learn_from_control(&mut harness, "Cutoff", "cutoff");

    right_click(&mut harness, "Cutoff");
    assert!(harness.query_by_label("Learn MIDI…").is_none());
    harness.get_by_label("Stop learning").click();
    harness.run_steps(2);
    assert!(harness.state().learn.armed().is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn edit_mode_offers_no_midi_menu() {
    let scratch = Scratch::new("ui_control_edit_no_midi_menu");
    let config = TempConfig::new();
    let top = filter(&scratch);
    let mut harness = harness(editor(&top, &config));
    map_cc(&mut harness, &top, "cutoff", 1, 74);
    harness.run_steps(2);
    edit_mode(&mut harness);

    open_popup(&mut harness, "cutoff");
    for label in ["Learn MIDI…", "Unlearn CC74 ch1", "Unlearn all"] {
        assert!(harness.query_by_label(label).is_none(), "{label} offered");
    }
    harness.state_mut().engine.shutdown();
}

/// A processor patch named `name`: audio in to a saturator out, and an `amount` from 0 to 1 at
/// 0.5.
fn processor(name: &str) -> String {
    json!({
        "format_version": 4,
        "instrument": name,
        "interface": {
            "inputs": {
                "in": {"type": "f32_buffer"},
                "amount": {"type": "f32", "default": 0.5, "min": 0.0, "max": 1.0}
            },
            "outputs": {"out": {"from": "/sat.audio"}}
        },
        "nodes": [{"type": "saturator", "address": "/sat", "inputs": {"audio": {"from": "/in"}}}]
    })
    .to_string()
}

/// `lib/strip.json`: a `channel` node `/ch` whose slots play `patches/alpha.json` then
/// `patches/beta.json`, the second with its `amount` at 0.25, into `main`.
fn channelled(scratch: &Scratch) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(lib.join("patches")).expect("create the patch directory");
    for name in ["alpha", "beta"] {
        std::fs::write(lib.join(format!("patches/{name}.json")), processor(name))
            .expect("write the patch");
    }
    let top = lib.join("strip.json");
    let text = json!({
        "format_version": 4,
        "instrument": "strip",
        "resources": {"alpha": "patches/alpha.json", "beta": "patches/beta.json"},
        "interface": {"outputs": {"main": {"from": "/ch.post_l"}}},
        "nodes": [{
            "type": "channel", "address": "/ch",
            "slots": [{"patch": "alpha"}, {"patch": "beta", "inputs": {"amount": 0.25}}]
        }]
    })
    .to_string();
    std::fs::write(&top, text).expect("write the instrument");
    top
}

/// The patch ids of the slots of the channel `address` in the viewed document, in chain order.
fn slots_of(harness: &Harness<'_, Editor>, address: &str) -> Vec<String> {
    let session = harness.state().session.as_ref().expect("a session");
    let top = session.viewed().read.as_ref().expect("the document reads");
    let node = (top.nodes.iter())
        .find(|n| n.address == address)
        .expect("the channel is a node");
    node.slots.iter().map(|s| s.patch.clone()).collect()
}

#[test]
fn palette_adds_a_channel_node() {
    let scratch = Scratch::new("ui_palette_channel");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("Add node").click();
    harness.run_steps(2);
    harness.get_by_label("channel").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let read = session.viewed().read.as_ref().expect("the document reads");
    assert!(
        (read.nodes.iter()).any(|n| n.address == "/channel" && n.type_name == "channel"),
        "{:?}",
        read.nodes
    );
    harness.state_mut().engine.shutdown();
}

/// The document the editor views, as the server last read it.
fn viewed_read(harness: &Harness<'_, Editor>) -> reuben_api::authoring::InstrumentStructure {
    let session = harness.state().session.as_ref().expect("a session");
    (session.viewed().read.clone()).expect("the viewed document reads")
}

#[test]
fn the_add_node_menu_adds_a_voicer_a_sample_and_a_subpatch_with_no_resource() {
    let scratch = Scratch::new("ui_palette_resource_nodes");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    for type_name in ["voicer", "sample", "subpatch"] {
        filter_add_node(&mut harness, type_name);
        harness
            .get_by_role_and_label(Role::Button, type_name)
            .click();
        harness.run_steps(4);

        let session = harness.state().session.as_ref().expect("a session");
        assert_eq!(session.feedback(), None, "{type_name}");
        assert_eq!(session.status(), &Status::Current, "{type_name}");
        let read = viewed_read(&harness);
        let address = format!("/{type_name}");
        let node = (read.nodes.iter())
            .find(|n| n.address == address)
            .unwrap_or_else(|| panic!("{address} is added: {:?}", read.nodes));
        assert_eq!(node.type_name, type_name);
        assert!(node.resources.is_empty(), "{:?}", node.resources);
        // It loads, a no-op until its resource is set: nothing to warn about.
        assert!(read.report.ok, "{:?}", read.report);
        assert!(read.report.warnings.is_empty(), "{:?}", read.report);
    }
    // The node just added is picked, and its slot is offered unset, to be set in the inspector.
    harness.get_by_label("patch");
    shows(&harness, &["none"]);
    harness.state_mut().engine.shutdown();
}

/// An editor on `name`, a scratch copy of the whole instrument library.
fn on_library(scratch: &Scratch, config: &TempConfig, name: &str) -> Harness<'static, Editor> {
    let top = scratch.library().join(name);
    harness(editor(&top, config))
}

/// Open the add-node menu and type `typed` into its filter, once the server has listed the
/// instruments it offers.
fn filter_add_node(harness: &mut Harness<'_, Editor>, typed: &str) {
    harness.get_by_label("Add node").click();
    harness.run_steps(2);
    wait_for(harness, "listed the instruments", |h| {
        h.query_by_label("Listing what the server offers…")
            .is_none()
    });
    // What was typed when the menu was last closed unpicked is still there.
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_steps(1);
    harness
        .get_by(|node| node.placeholder() == Some("Filter operators and instruments"))
        .type_text(typed);
    harness.run_steps(2);
}

/// Pick the instrument shown as `stem` from the add-node menu, found by typing `stem`.
fn add_instrument(harness: &mut Harness<'_, Editor>, stem: &str) {
    filter_add_node(harness, stem);
    harness.get_by_role_and_label(Role::Button, stem).click();
    harness.run_steps(4);
}

#[test]
fn a_library_instrument_picked_in_the_add_node_menu_is_one_undoable_subpatch() {
    let scratch = Scratch::new("ui_palette_library_subpatch");
    let config = TempConfig::new();
    let mut harness = on_library(&scratch, &config, "default.json");
    let before = viewed_read(&harness);

    add_instrument(&mut harness, "space");
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let read = viewed_read(&harness);
    let node = (read.nodes.iter())
        .find(|n| n.address == "/space")
        .unwrap_or_else(|| panic!("/space is added: {:?}", read.nodes));
    assert_eq!(node.type_name, "subpatch");
    let [slot] = node.resources.as_slice() else {
        panic!("{:?}", node.resources)
    };
    assert_eq!((slot.slot.as_str(), slot.id.as_str()), ("patch", "space"));
    let entry = (read.resources.iter())
        .find(|r| r.id == "space")
        .expect("the entry is declared");
    assert_eq!(entry.source, "patches/space.json");
    // The patch's interface is the node's ports, drawn on its box.
    assert!(!node.ports.inputs.is_empty() && !node.ports.outputs.is_empty());
    assert!(read.report.ok, "{:?}", read.report);
    assert!(harness.state().canvas.draws(&Item::Node("/space".into())));

    open_menu(&mut harness, "Edit");
    harness.get_by_label_contains("Undo").click();
    harness.run_steps(4);
    let undone = viewed_read(&harness);
    assert_eq!(undone.hash, before.hash);
    assert!(undone.nodes.iter().all(|n| n.address != "/space"));
    assert!(undone.resources.iter().all(|r| r.id != "space"));
    harness.state_mut().engine.shutdown();
}

/// Assert that every box in `was` is drawn where it was.
fn assert_unmoved(harness: &Harness<'_, Editor>, was: &[(Item, egui::Rect)]) {
    let now = harness.state().canvas.drawn();
    for (item, rect) in was {
        let at = now.iter().find(|(i, _)| i == item).map(|(_, r)| r.min);
        assert_eq!(at, Some(rect.min), "{item:?}");
    }
}

#[test]
fn instruments_added_from_the_button_cover_no_box_and_one_undo_takes_each_back() {
    let scratch = Scratch::new("ui_palette_subpatch_placed");
    let config = TempConfig::new();
    let mut harness = on_library(&scratch, &config, "default.json");

    // The first declares the resource its node reads; the second reads the same one.
    for address in ["/space", "/space2"] {
        let (before, was) = (viewed_read(&harness).hash, harness.state().canvas.drawn());
        add_instrument(&mut harness, "space");
        assert_unmoved(&harness, &was);
        let now = harness.state().canvas.drawn();
        let new = (now.iter())
            .find(|(item, _)| item == &Item::Node(address.into()))
            .unwrap_or_else(|| panic!("{address} is drawn: {now:?}"))
            .1;
        for (item, rect) in &was {
            assert!(
                !new.intersects(*rect),
                "{address} at {new:?} covers {item:?}"
            );
        }
        undo(&mut harness, "Undo");
        assert_eq!(viewed_read(&harness).hash, before, "{address}");
        assert_unmoved(&harness, &was);
        add_instrument(&mut harness, "space");
    }
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_node_added_by_right_click_has_its_corner_at_the_click_however_the_view_is_set() {
    let scratch = Scratch::new("ui_add_at_click");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    let canvas = harness.get_by_label("Add node").rect();
    let at = canvas.left_top() + egui::vec2(260.0, 320.0);

    // Zoomed out about the click, then panned, with every box pushed off to the left of it.
    harness.hover_at(at);
    harness.event(egui::Event::Zoom(0.6));
    harness.run_steps(2);
    let state = harness.state_mut();
    state.canvas.pan_by(egui::vec2(-2000.0, 35.0));
    harness.run_steps(1);
    let was = harness.state().canvas.drawn();

    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(1);
    }
    harness.run_steps(2);
    harness
        .get_by(|node| node.placeholder() == Some("Filter operators and instruments"))
        .type_text("oscillator");
    harness.run_steps(2);
    harness
        .get_by_role_and_label(Role::Button, "oscillator")
        .click();
    harness.run_steps(4);

    let new = Item::Node("/oscillator".into());
    assert!(harness.state().canvas.draws(&new));
    assert_unmoved(&harness, &was);
    let mut picks = |offset: f32| {
        let p = at + egui::Vec2::splat(offset);
        harness.drag_at(p);
        harness.run_steps(1);
        harness.drop_at(p);
        harness.run_steps(2);
        harness.state().canvas.selection().cloned()
    };
    assert_eq!(picks(-2.0), None, "just outside the corner");
    assert_eq!(picks(2.0), Some(new), "just inside the corner");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_node_added_from_the_button_is_centred_on_screen_however_the_view_is_set() {
    let scratch = Scratch::new("ui_add_in_view");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    let button = harness.get_by_label("Add node").rect();

    // Zoomed out, then panned until every box is off to the left, so nothing holds the centre.
    harness.hover_at(button.left_top() + egui::vec2(260.0, 320.0));
    harness.event(egui::Event::Zoom(0.6));
    harness.run_steps(2);
    let state = harness.state_mut();
    state.canvas.pan_by(egui::vec2(-2000.0, 350.0));
    harness.run_steps(1);

    filter_add_node(&mut harness, "oscillator");
    harness
        .get_by_role_and_label(Role::Button, "oscillator")
        .click();
    harness.run_steps(4);

    let drawn = harness.state().canvas.drawn();
    let new = (drawn.iter())
        .find(|(item, _)| item == &Item::Node("/oscillator".into()))
        .unwrap_or_else(|| panic!("/oscillator is added: {drawn:?}"))
        .1;
    // The first card painted: the new one, when it is the only one on screen.
    let path = crate::canvas::last_card_path(&harness.ctx).expect("a card is painted");
    let card = egui::Rect::from_points(&path);
    // The canvas clips what it paints to its own area, so the card's title carries that area.
    let area = (harness.output().shapes.iter())
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text)
                if text.galley.text().contains("/oscillator") && card.contains(text.pos) =>
            {
                Some(clipped.clip_rect)
            }
            _ => None,
        })
        .expect("the new box is on screen");
    assert!(card.width() < 0.7 * new.width(), "zoomed out: {card:?}");
    assert!(area.contains_rect(card), "{card:?} in {area:?}");
    // Its edge is inked by hand, a point or two off the box's.
    let off = card.center() - area.center();
    assert!(off.length() < 4.0, "{card:?} in {area:?}");
    harness.state_mut().engine.shutdown();
}

#[test]
fn picking_an_instrument_twice_reads_it_through_one_resource_entry() {
    let scratch = Scratch::new("ui_palette_library_twice");
    let config = TempConfig::new();
    let mut harness = on_library(&scratch, &config, "default.json");

    add_instrument(&mut harness, "space");
    add_instrument(&mut harness, "space");
    let read = viewed_read(&harness);
    let reads = |address: &str| {
        let node = (read.nodes.iter()).find(|n| n.address == address);
        node.unwrap_or_else(|| panic!("{address} is added: {:?}", read.nodes))
            .resources
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(reads("/space"), ["space"]);
    assert_eq!(reads("/space2"), ["space"]);
    let naming: Vec<_> = (read.resources.iter())
        .filter(|r| r.source == "patches/space.json")
        .collect();
    assert_eq!(naming.len(), 1, "{:?}", read.resources);
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_instrument_already_in_the_table_is_read_through_its_entry() {
    let scratch = Scratch::new("ui_palette_library_reuse");
    let config = TempConfig::new();
    let mut harness = on_library(&scratch, &config, "granular-cloud.json");
    let before = viewed_read(&harness).resources;
    let held = (before.iter())
        .find(|r| r.source == "patches/space.json")
        .expect("granular-cloud reads space")
        .id
        .clone();

    add_instrument(&mut harness, "space");
    let read = viewed_read(&harness);
    assert_eq!(read.resources, before, "no entry is declared");
    // `/space` is the address of the instrument's `space` input pipe.
    let node = (read.nodes.iter())
        .find(|n| n.address == "/space2")
        .unwrap_or_else(|| panic!("/space2 is added: {:?}", read.nodes));
    assert_eq!(node.resources[0].id, held);
    harness.state_mut().engine.shutdown();
}

#[test]
fn the_add_node_menu_offers_no_document_the_viewed_one_is_nested_in() {
    let scratch = Scratch::new("ui_palette_library_self");
    let config = TempConfig::new();
    let mut harness = on_library(&scratch, &config, "default.json");

    filter_add_node(&mut harness, "default");
    harness.get_by_role_and_label(Role::Button, "default-voice");
    assert!(harness
        .query_by_role_and_label(Role::Button, "default")
        .is_none());
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);

    // Inside the voice, neither the voice nor the instrument playing it.
    let editor = harness.state_mut();
    let session = editor.session.as_mut().expect("a session");
    session
        .enter("/voicer")
        .expect("/voicer voices default-voice");
    view(&mut editor.canvas, &mut editor.inspector, session);
    // The row saying who plays the voice moves the menu's button when the listing lands.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let Editor {
            engine, session, ..
        } = harness.state_mut();
        let session = session.as_mut().expect("a session");
        if matches!(
            session.users(&|| engine.channel()),
            Some(Listing::Listed(_))
        ) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never listed");
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    harness.run_steps(2);
    filter_add_node(&mut harness, "default");
    harness.get_by_label("No instrument matches");
    assert!(harness
        .query_by_role_and_label(Role::Button, "default")
        .is_none());
    assert!(harness
        .query_by_role_and_label(Role::Button, "default-voice")
        .is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_instrument_that_would_nest_the_document_in_itself_is_refused_in_the_strip() {
    let scratch = Scratch::new("ui_palette_library_cycle");
    let config = TempConfig::new();
    let lib = scratch.library();
    std::fs::write(
        lib.join("wrapper.json"),
        json!({
            "format_version": 3,
            "instrument": "wrapper",
            "resources": {"inner": "default.json"},
            "nodes": [{"type": "subpatch", "address": "/inner", "patch": "inner"}]
        })
        .to_string(),
    )
    .expect("write the wrapper");
    let mut harness = harness(editor(&lib.join("default.json"), &config));
    let before = viewed_read(&harness);

    add_instrument(&mut harness, "wrapper");
    let session = harness.state().session.as_ref().expect("a session");
    assert!(
        matches!(session.feedback(), Some(Feedback::Rejected { .. })),
        "{:?}",
        session.feedback()
    );
    assert_eq!(
        viewed_read(&harness).hash,
        before.hash,
        "nothing is written"
    );
    harness.get_by_label("Dismiss");
    harness.state_mut().engine.shutdown();
}

#[test]
fn inspector_lists_and_reorders_slots() {
    let scratch = Scratch::new("ui_inspector_slots");
    let config = TempConfig::new();
    let top = channelled(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Node("/ch".to_string())));
    let mut harness = harness(editor);

    // Below the fold of the side area until scrolled to.
    harness.get_by_label("s1 amount").scroll_to_me();
    harness.run_steps(20);
    let alpha = harness.get_by_label("slot 0: alpha").rect().center();
    let beta = harness.get_by_label("slot 1: beta").rect().center();
    // The second slot's own literal is its knob's value.
    assert!(harness.query_by_label("s1 amount").is_some());
    drag(&mut harness, beta, alpha);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(slots_of(&harness, "/ch"), ["beta", "alpha"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn entering_a_slot_opens_its_patch() {
    let scratch = Scratch::new("ui_enter_slot");
    let config = TempConfig::new();
    let top = channelled(&scratch);
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Node("/ch".to_string())));
    let mut harness = harness(editor);

    harness.get_by_label("Open slot 1").scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("Open slot 1").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    let viewed = session.viewed().read.as_ref().expect("the patch reads");
    assert_eq!(viewed.instrument, "beta");
    assert_eq!(
        session.trail().last().map(|c| c.address.as_str()),
        Some("/ch/s1")
    );
    assert_eq!(session.probe_path("/sat"), ["/ch/s1/sat"]);
    harness.state_mut().engine.shutdown();
}

/// `lib/desk.json`: a new mixer with `channels` channels, `/c0` onward, each routed to main.
fn mixer(scratch: &Scratch, channels: usize) -> PathBuf {
    use reuben_api::authoring::{add_mixer_channel, new_mixer, AddMixerChannel, NewMixer};

    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join("desk.json");
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    let made = new_mixer(
        &NewMixer {
            source: source.clone(),
            name: Some("desk".to_string()),
        },
        &store,
    )
    .expect("the mixer is made");
    assert!(made.output.written, "{:?}", made.output.report);
    for i in 0..channels {
        let args = AddMixerChannel {
            source: source.clone(),
            address: format!("/c{i}"),
            ..Default::default()
        };
        let added = add_mixer_channel(&args, &store).expect("the channel is added");
        assert!(added.output.written, "{:?}", added.output.report);
    }
    top
}

/// `top` read as a mixer by the window, as the server would answer it.
fn described(top: &Path) -> reuben_api::authoring::MixerView {
    use reuben_api::authoring::{describe_mixer, DescribeMixer};

    let source = top.display().to_string();
    let args = DescribeMixer {
        source: source.clone(),
    };
    describe_mixer(&args, &FsResolver::for_document(&source))
        .expect("the mixer is described")
        .output
}

/// The literal the viewed document sets on `input` of the node at `address`.
fn literal_at(
    harness: &Harness<'_, Editor>,
    address: &str,
    input: &str,
) -> Option<serde_json::Value> {
    use reuben_api::authoring::InputValue;

    let session = harness.state().session.as_ref().expect("a session");
    let top = session.viewed().read.as_ref().expect("the document reads");
    let node = top.nodes.iter().find(|n| n.address == address)?;
    node.inputs
        .iter()
        .find(|i| i.name == input)
        .and_then(|i| match &i.value {
            InputValue::Literal { value } => Some(value.clone()),
            InputValue::Wire { .. } => None,
        })
}

/// The content hash the session holds for the top-level document.
fn top_hash(harness: &Harness<'_, Editor>) -> Option<String> {
    let session = harness.state().session.as_ref().expect("a session");
    session.tree().top().hash().map(str::to_string)
}

#[test]
fn mixer_instrument_opens_in_mixer_view() {
    let scratch = Scratch::new("ui_mixer_view");
    let config = TempConfig::new();
    let top = mixer(&scratch, 2);
    let mut harness = harness(editor(&top, &config));

    assert!(harness.state().mixer.shown());
    assert!(
        harness.query_by_label("Add node").is_none(),
        "not the canvas"
    );
    for label in [
        "gain /c0",
        "gain /c1",
        "pan /c0",
        "master fader",
        "main width",
    ] {
        assert!(harness.query_by_label(label).is_some(), "{label}");
    }
    assert!(harness.query_by_label("Advanced routing").is_some());
    harness.state_mut().engine.shutdown();
}

#[test]
fn fader_drag_sends_then_commits_on_release() {
    let scratch = Scratch::new("ui_mixer_fader");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor(&top, &config));
    let before = top_hash(&harness);

    let fader = harness.get_by_label("gain /c0").rect();
    let (from, to) = (
        fader.center(),
        fader.center() - egui::vec2(0.0, fader.height() / 4.0),
    );
    hold(&mut harness, from, to);
    let inspector = &harness.state().inspector;
    assert!(
        inspector
            .sent
            .iter()
            .any(|address| address == "/c0/strip/gain"),
        "{:?}",
        inspector.sent
    );
    assert_eq!(top_hash(&harness), before, "nothing is written while held");
    harness.run_steps(4);
    let inspector = &harness.state().inspector;
    assert_eq!(
        inspector.live_error(),
        None,
        "the engine took the live send"
    );

    harness.drop_at(to);
    harness.run_steps(4);
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_ne!(top_hash(&harness), before, "letting go writes");
    let gain = literal_at(&harness, "/c0", "gain").and_then(|v| v.as_f64());
    assert!(gain.is_some_and(|g| g > 1.0), "{gain:?}");
    assert_eq!(harness.state().inspector.writes, 1, "once");
    harness.state_mut().engine.shutdown();
}

#[test]
fn route_selector_calls_set_mixer_route() {
    use reuben_api::authoring::MixerRouteTarget;

    let scratch = Scratch::new("ui_mixer_route");
    let config = TempConfig::new();
    let top = mixer(&scratch, 2);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("route /c0 main").scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("route /c0 main").click();
    harness.run_steps(2);
    harness.get_by_label("→ /c1").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let read = described(&top);
    let c0 = read.channels.iter().find(|c| c.address == "/c0").unwrap();
    assert_eq!(
        c0.routes[0].to,
        MixerRouteTarget::Channel {
            address: "/c1".to_string()
        }
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn nonconforming_mixer_shows_reasons_and_copy_button() {
    let scratch = Scratch::new("ui_mixer_nonconforming");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    // By hand, past the lock: a node no mixer holds.
    let text = std::fs::read_to_string(&top).expect("read the mixer");
    let mut doc: serde_json::Value = serde_json::from_str(&text).expect("the mixer parses");
    let nodes = doc["nodes"].as_array_mut().expect("nodes");
    nodes.push(json!({"type": "oscillator", "address": "/stray"}));
    std::fs::write(&top, doc.to_string()).expect("write the mixer");
    let mut harness = harness(editor(&top, &config));

    assert!(harness.state().mixer.shown());
    let reason = harness.query_by_label_contains("/stray: a mixer holds only channels");
    assert!(reason.is_some(), "the reason is shown");
    assert!(harness.query_by_label("Copy to editable graph").is_some());
    assert!(
        harness.query_by_label("gain /c0").is_none(),
        "no half-drawn mixer"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn thirty_two_channels_scroll_without_overflow() {
    let scratch = Scratch::new("ui_mixer_wide");
    let config = TempConfig::new();
    let top = mixer(&scratch, 32);
    let mut harness = harness(editor(&top, &config));
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));

    let first = harness.get_by_label("gain /c0").rect();
    assert!(window.contains_rect(first), "{first:?}");
    let side = harness.get_by_label("Inspector").rect();
    assert!(
        window.contains_rect(side),
        "the side area keeps its place: {side:?}"
    );
    assert!(
        harness.get_by_label("gain /c31").rect().min.x > side.min.x,
        "the last strip is past the visible row"
    );

    harness.get_by_label("gain /c31").scroll_to_me();
    harness.run_steps(20);
    let last = harness.get_by_label("gain /c31").rect();
    assert!(last.max.x <= side.min.x, "scrolled into view: {last:?}");
    assert!(window.contains_rect(harness.get_by_label("Inspector").rect()));
    harness.state_mut().engine.shutdown();
}

#[test]
fn relabel_writes_surface_only() {
    let scratch = Scratch::new("ui_mixer_relabel");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor(&top, &config));
    let before = top_hash(&harness);

    harness.get_by_label("label /c0").focus();
    harness.run_steps(2);
    replace_text(&mut harness, "label /c0", "Vox");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(top_hash(&harness), before, "the instrument is not written");
    let read = described(&top);
    assert_eq!(read.channels[0].label.as_deref(), Some("Vox"));
    harness.state_mut().engine.shutdown();
}

/// Give `/c0` of the mixer `top` a slot playing `patches/alpha.json`, written beside it. Returns the
/// patch's path.
fn slotted(top: &Path) -> PathBuf {
    use reuben_api::authoring::{
        add_instrument_resource, set_instrument_channel_slot, AddInstrumentResource,
        SetInstrumentChannelSlot,
    };

    let lib = top.parent().expect("in the library");
    std::fs::create_dir_all(lib.join("patches")).expect("create the patch directory");
    let patch = lib.join("patches/alpha.json");
    std::fs::write(&patch, processor("alpha")).expect("write the patch");
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    let added = add_instrument_resource(
        &AddInstrumentResource {
            source: source.clone(),
            id: "alpha".to_string(),
            resource_source: "patches/alpha.json".to_string(),
            expect: None,
        },
        &store,
    )
    .expect("the resource is added");
    assert!(added.output.written, "{:?}", added.output.report);
    let set = set_instrument_channel_slot(
        &SetInstrumentChannelSlot {
            source,
            channel: "/c0".to_string(),
            index: 0,
            patch: "alpha".to_string(),
            ..Default::default()
        },
        &store,
    )
    .expect("the slot is set");
    assert!(set.output.written, "{:?}", set.output.report);
    patch
}

#[test]
fn graph_toggle_on_mixer_is_read_only() {
    let scratch = Scratch::new("ui_mixer_graph");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    let before = top_hash(&harness);

    harness.get_by_label("Graph").click();
    harness.run_steps(4);
    assert!(
        harness.query_by_label("gain /c0").is_none(),
        "the strips gave way"
    );
    assert!(harness.state().canvas.draws(&Item::Node("/c0".to_string())));
    assert!(
        harness.query_by_label("Add node").is_none(),
        "nothing is added"
    );

    // A click on the channel's box picks it, as on any canvas.
    let meter = harness.get_by_label("/c0.post_l level").rect();
    harness.drag_at(meter.center());
    harness.run_steps(1);
    harness.drop_at(meter.center());
    harness.run_steps(2);
    assert_eq!(
        harness.state().canvas.selection(),
        Some(&Item::Node("/c0".to_string()))
    );
    // The inspector beside it shows the channel and offers no edit of it, only to open a slot.
    assert!(harness.query_by_label("Open slot 0").is_some());
    for label in ["Remove slot 0", "Add slot", "s0 amount"] {
        assert!(harness.query_by_label(label).is_none(), "{label} offered");
    }
    harness.get_by_label("Description").focus();
    harness.run_steps(2);
    harness.get_by_label("Description").type_text("mine");
    harness.key_press(egui::Key::Enter);
    harness.run_steps(4);
    // Neither a delete nor a drag of it is made.
    harness.drag_at(meter.center());
    harness.run_steps(1);
    harness.drop_at(meter.center());
    harness.run_steps(2);
    harness.key_press(egui::Key::Delete);
    harness.run_steps(4);
    assert!(harness.state().canvas.selection().is_some());
    // Escape still lets go of the selection.
    harness.key_press(egui::Key::Escape);
    harness.run_steps(2);
    assert_eq!(harness.state().canvas.selection(), None);
    drag(
        &mut harness,
        meter.center(),
        meter.center() + egui::vec2(80.0, 40.0),
    );
    assert_eq!(top_hash(&harness), before, "nothing was written");
    assert_eq!(harness.state().inspector.writes, 0);

    harness.get_by_label("Mixer").click();
    harness.run_steps(4);
    assert!(harness.query_by_label("gain /c0").is_some());
    harness.state_mut().engine.shutdown();
}

#[test]
fn file_new_mixer_opens_mixer_view() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_file_new_mixer");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = emptied(&top, &config);
    open_menu(&mut harness, "File");
    harness.get_by_label("New Mixer…").click();
    harness.run_steps(2);

    harness.get_by_role(Role::TextInput).focus();
    harness.run_steps(2);
    harness.get_by_role(Role::TextInput).type_text("desk");
    harness.run_steps(2);
    wait_for(&mut harness, "read the library", |h| !greyed(h, "Create"));
    harness.run_steps(3);
    harness.get_by_label("Create").click();
    harness.run_steps(4);

    let editor = harness.state();
    let session = editor.session.as_ref().expect("a session");
    assert!(session.top().ends_with("desk.json"), "{}", session.top());
    assert!(editor.mixer.shown());
    assert!(harness.query_by_label("master fader").is_some());
    harness.state_mut().engine.shutdown();
}

#[test]
fn copy_to_editable_opens_unlocked_graph() {
    let scratch = Scratch::new("ui_mixer_copy");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("Copy to editable graph").click();
    harness.run_steps(4);

    let editor = harness.state();
    let session = editor.session.as_ref().expect("a session");
    assert!(
        session.top().ends_with("desk-graph.json"),
        "{}",
        session.top()
    );
    assert!(!editor.mixer.shown(), "the copy has no mixer surface");
    assert!(
        harness.query_by_label("Add node").is_some(),
        "an editable graph"
    );
    assert!(top.exists(), "the mixer is left as it was");
    assert!(described(&top).nonconformance.is_empty());
    harness.state_mut().engine.shutdown();
}

#[test]
fn opening_builtin_slot_follows_copy() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::SetInstrumentDescription;
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_mixer_builtin_slot");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let lib = top.parent().expect("in the library").to_path_buf();
    let patch = slotted(&top);
    let built_in = std::fs::read(&patch).expect("read the patch");
    let user = scratch.path("user");
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor_with(&top, &config, |config| EngineConfig {
            instrument_root: Some(user.clone()),
            builtin_root: Some(lib.clone()),
            ..config
        }));
        slot_menu(&mut harness, 0, "Edit graph of /c0 slot 0");
        harness.run_steps(4);
        let editor = harness.state_mut();
        let session = editor.session.as_mut().expect("a session");
        assert_eq!(
            session
                .viewed()
                .read
                .as_ref()
                .map(|r| r.instrument.as_str()),
            Ok("alpha")
        );
        let engine = &editor.engine;
        let viewed = session.viewed().source.clone();
        let edited = crate::edit::write(session, &|| engine.channel(), &viewed, |expect| {
            crate::edit::Verb::of(
                names::SET_INSTRUMENT_DESCRIPTION,
                &SetInstrumentDescription {
                    source: viewed.clone(),
                    description: Some("mine".to_string()),
                    expect,
                },
            )
        })
        .expect("the verb ran");
        assert!(edited.written, "{:?}", edited.report);
        let followed = session.viewed();
        assert!(
            followed.source.starts_with(&user.display().to_string()),
            "the edit landed on the copy: {}",
            followed.source
        );
        assert_eq!(
            followed
                .read
                .as_ref()
                .ok()
                .and_then(|r| r.description.as_deref()),
            Some("mine")
        );
        assert_eq!(std::fs::read(&patch).expect("read"), built_in, "untouched");
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn a_fresh_mixer_takes_a_library_processor_into_a_slot_in_one_step() {
    let scratch = Scratch::new("ui_mixer_library_slot");
    let config = TempConfig::new();
    let top = mixer(&scratch, 0);
    let lib = top.parent().expect("in the library").to_path_buf();
    std::fs::create_dir_all(lib.join("patches")).expect("create the patch directory");
    std::fs::write(lib.join("patches/alpha.json"), processor("alpha")).expect("write the patch");
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("new channel address").focus();
    harness.run_steps(2);
    harness
        .get_by_label("new channel address")
        .type_text("/vox");
    harness.run_steps(2);
    harness.get_by_label("Add channel").click();
    harness.run_steps(4);
    harness.get_by_label("Add slot to /vox").scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("Add slot to /vox").click();
    harness.run_steps(2);
    harness.get_by_label("patches/alpha.json").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let read = described(&top);
    let vox = read
        .channels
        .iter()
        .find(|c| c.address == "/vox")
        .expect("/vox");
    assert_eq!(vox.slots, ["alpha"]);

    // The resource and the slot are one step: one undo takes both away.
    let editor = harness.state_mut();
    let session = editor.session.as_mut().expect("a session");
    let engine = &editor.engine;
    let undone = crate::edit::restore(
        session,
        &|| engine.channel(),
        crate::session::Direction::Undo,
    );
    assert!(
        matches!(undone, crate::edit::Restored::Landed),
        "{undone:?}"
    );
    let read = described(&top);
    let vox = read
        .channels
        .iter()
        .find(|c| c.address == "/vox")
        .expect("/vox");
    assert!(vox.slots.is_empty());
    let top_read = session.tree().top().read.as_ref().expect("reads");
    assert!(top_read.resources.is_empty(), "{:?}", top_read.resources);
    harness.state_mut().engine.shutdown();
}

/// The mixer `top` validated by the window, as the server would answer it.
fn validated(top: &Path) -> reuben_api::authoring::Report {
    use reuben_api::authoring::{validate_instrument, ValidateInstrument};

    let source = top.display().to_string();
    let args = ValidateInstrument {
        source: source.clone(),
    };
    validate_instrument(&args, &FsResolver::for_document(&source))
        .expect("the mixer is validated")
        .output
}

#[test]
fn a_strip_feeds_its_first_slot_from_a_hardware_input() {
    use reuben_api::authoring::MixerSource;

    let scratch = Scratch::new("ui_mixer_feed_from_input");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let lib = top.parent().expect("in the library").to_path_buf();
    std::fs::create_dir_all(lib.join("patches")).expect("create the patch directory");
    std::fs::write(lib.join("patches/alpha.json"), processor("alpha")).expect("write the patch");
    let mut harness = harness(editor_with_device_inputs(&top, &config, Some(2)));

    harness.get_by_label("Add slot to /c0").scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("Add slot to /c0").click();
    harness.run_steps(2);
    harness.get_by_label("patches/alpha.json").click();
    harness.run_steps(4);
    harness.get_by_label("Feed /c0 from input").scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("Feed /c0 from input").click();
    harness.run_steps(2);
    harness.get_by_label("Feed /c0 from input 0").click();
    harness.run_steps(20);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(harness.state().mixer.notice(), None);
    assert_eq!(
        session.undo().note(),
        None,
        "binding an input channel keeps the undo history"
    );
    assert!(session
        .undo()
        .next(crate::session::Direction::Undo)
        .is_some());
    let read = described(&top);
    assert_eq!(
        read.sources,
        [MixerSource {
            pipe: "c0_in".to_string(),
            to: vec!["/c0.in".to_string()],
            gain: Some("c0_in_gain".to_string()),
        }],
        "slot 0's audio input is fed from the new source"
    );
    let structure = session.tree().top().read.as_ref().expect("reads");
    let pipe = (structure.inputs.iter())
        .find(|p| p.port.name == "c0_in")
        .expect("the source's interface input");
    assert_eq!(
        (pipe.port.kind.as_str(), pipe.port.channel),
        ("signal", Some(0))
    );
    let report = validated(&top);
    assert!(report.ok && report.errors.is_empty(), "{report:?}");
    assert!(
        harness.query_by_label("Feed /c0 from input").is_none(),
        "a fed input offers no feed"
    );
    harness.state_mut().engine.shutdown();
}

/// The inputs a strip's feed menu offers when the engine's status reports `channels` input
/// channels, or `None` when it offers no menu.
fn feed_inputs(channels: Option<u32>) -> Option<Vec<String>> {
    let name = format!("ui_mixer_feed_inputs_{channels:?}").replace(['(', ')'], "_");
    let scratch = Scratch::new(&name);
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor_with_device_inputs(&top, &config, channels));
    harness.run_steps(4);
    let menu = harness.query_by_label("Feed /c0 from input").is_some();
    let offered = menu.then(|| {
        harness.get_by_label("Feed /c0 from input").scroll_to_me();
        harness.run_steps(20);
        harness.get_by_label("Feed /c0 from input").click();
        harness.run_steps(2);
        (0..20)
            .map(|n| format!("Feed /c0 from input {n}"))
            .filter(|label| harness.query_by_label(label).is_some())
            .collect()
    });
    harness.state_mut().engine.shutdown();
    offered
}

#[test]
fn a_strip_offers_exactly_the_inputs_the_engine_reports() {
    assert_eq!(
        feed_inputs(Some(2)),
        Some(vec![
            "Feed /c0 from input 0".to_string(),
            "Feed /c0 from input 1".to_string(),
        ])
    );
    let sixteen = feed_inputs(Some(16)).expect("a menu");
    assert_eq!(sixteen.len(), 16);
    assert_eq!(
        sixteen.last().map(String::as_str),
        Some("Feed /c0 from input 15")
    );
}

#[test]
fn a_strip_offers_no_feed_without_an_input_device() {
    assert_eq!(feed_inputs(None), None, "no input device");
    assert_eq!(feed_inputs(Some(0)), None, "a device with no inputs");
}

#[test]
fn a_restart_on_another_input_device_offers_its_inputs() {
    let scratch = Scratch::new("ui_mixer_restart_inputs");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor_with_device_inputs(&top, &config, Some(2)));
    harness.run_steps(4);
    assert!(harness.query_by_label("Feed /c0 from input").is_some());

    harness
        .state_mut()
        .engine
        .restart_with(reuben_native::profile::DeviceProfile::default(), |config| {
            reuben_native::test_support::start_headless_with_device_inputs(config, None)
        });
    harness.run_steps(4);
    assert!(
        harness.query_by_label("Feed /c0 from input").is_none(),
        "the restarted engine reports no input device"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn the_new_source_input_is_bounded_by_the_inputs_the_engine_reports() {
    let input = |channels: Option<u32>| {
        let name = format!("ui_mixer_source_input_{channels:?}").replace(['(', ')'], "_");
        let scratch = Scratch::new(&name);
        let config = TempConfig::new();
        let top = mixer(&scratch, 1);
        let mut harness = harness(editor_with_device_inputs(&top, &config, channels));
        harness.state_mut().mixer.set_draft_input(9);
        harness.run_steps(4);
        assert!(harness.query_by_label("new source input channel").is_some());
        let input = harness.state().mixer.draft_input();
        harness.state_mut().engine.shutdown();
        input
    };
    assert_eq!(
        input(Some(2)),
        1,
        "clamped to the last input the device has"
    );
    assert_eq!(input(None), 9, "an unknown count leaves it unbounded");
}

#[test]
fn a_source_is_added_into_a_channel_and_removed_from_the_mixer() {
    use reuben_api::authoring::MixerSource;

    let scratch = Scratch::new("ui_mixer_sources");
    let config = TempConfig::new();
    let top = mixer(&scratch, 2);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("new source name").focus();
    harness.run_steps(2);
    harness.get_by_label("new source name").type_text("mic");
    harness.run_steps(2);
    harness.get_by_label("new source channel").click();
    harness.run_steps(2);
    harness.get_by_label("into /c1").click();
    harness.run_steps(2);
    harness.get_by_label("Add source").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(harness.state().mixer.notice(), None);
    let read = described(&top);
    assert_eq!(
        read.sources,
        [MixerSource {
            pipe: "mic".to_string(),
            to: vec!["/c1.in_l".to_string(), "/c1.in_r".to_string()],
            gain: Some("mic_gain".to_string()),
        }]
    );
    let structure = session.tree().top().read.as_ref().expect("reads");
    let pipe = (structure.inputs.iter())
        .find(|p| p.port.name == "mic")
        .expect("the source's interface input");
    assert_eq!(pipe.port.channel, Some(0), "audio reads input 0 by default");
    let report = validated(&top);
    assert!(report.ok && report.errors.is_empty(), "{report:?}");

    harness.get_by_label("Remove source mic").click();
    harness.run_steps(4);
    assert_eq!(harness.state().mixer.notice(), None);
    assert!(described(&top).sources.is_empty());
    let session = harness.state().session.as_ref().expect("a session");
    let structure = session.tree().top().read.as_ref().expect("reads");
    assert!(!structure.inputs.iter().any(|p| p.port.name == "mic"));
    harness.state_mut().engine.shutdown();
}

#[test]
fn copy_to_editable_of_a_builtin_mixer_lands_in_the_user_library() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_mixer_copy_builtin");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let lib = top.parent().expect("in the library").to_path_buf();
    let user = scratch.path("user");
    std::fs::create_dir_all(&user).expect("create the user library");
    // Taken already, so the copy picks the next free name.
    std::fs::write(user.join("desk-graph.json"), processor("taken")).expect("write");
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor_with(&top, &config, |config| EngineConfig {
            instrument_root: Some(user.clone()),
            builtin_root: Some(lib.clone()),
            ..config
        }));

        harness.get_by_label("Copy to editable graph").click();
        harness.run_steps(4);

        let editor = harness.state();
        let session = editor.session.as_ref().expect("a session");
        let expected = user.join("desk-graph-2.json").display().to_string();
        assert_eq!(session.top(), expected);
        assert!(!editor.mixer.shown());
        assert!(
            !lib.join("desk-graph.json").exists(),
            "nothing in the built-ins"
        );
        assert!(harness.query_by_label("Add node").is_some());
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn recolour_writes_surface_only() {
    let scratch = Scratch::new("ui_mixer_recolour");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor(&top, &config));
    let before = top_hash(&harness);

    harness.get_by_label("colour /c0").click();
    harness.run_steps(2);
    harness.get_by_label("red").click();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(top_hash(&harness), before, "the instrument is not written");
    let read = described(&top);
    assert_eq!(read.channels[0].colour.as_deref(), Some("#d04a3c"));
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_edit_that_copies_a_builtin_mixer_shows_the_copy_at_once() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_mixer_builtin_edit");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let lib = top.parent().expect("in the library").to_path_buf();
    let user = scratch.path("user");
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor_with(&top, &config, |config| EngineConfig {
            instrument_root: Some(user.clone()),
            builtin_root: Some(lib.clone()),
            ..config
        }));

        harness.get_by_label("new channel address").focus();
        harness.run_steps(2);
        harness
            .get_by_label("new channel address")
            .type_text("/vox");
        harness.run_steps(1);
        harness.get_by_label("Add channel").click();
        // The frame the click lands on, before any event from the server is followed.
        harness.run_steps(1);

        let editor = harness.state();
        let session = editor.session.as_ref().expect("a session");
        assert!(
            session.top().starts_with(&user.display().to_string()),
            "{}",
            session.top()
        );
        assert_eq!(
            editor.mixer.channels(),
            ["/c0", "/vox"],
            "the copy, not the built-in"
        );
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn the_mixer_follows_an_outside_surface_write_and_an_undo_of_its_order() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::SetInstrumentMixerSurface;
    use reuben_api::engine::call_tool;
    use reuben_api::surface::ChannelLook;

    let scratch = Scratch::new("ui_mixer_reload");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor(&top, &config));

    // Another client relabels a channel: the server says so, and the strip follows.
    let channel = harness.state().engine.channel().expect("the engine runs");
    let looks = [(
        "/c0".to_string(),
        ChannelLook {
            label: Some("Outside".to_string()),
            colour: None,
        },
    )];
    let args = SetInstrumentMixerSurface {
        source: top.display().to_string(),
        order: None,
        channels: Some(looks.into_iter().collect()),
        advanced: None,
        expect: None,
    };
    let answer = call_tool(names::SET_INSTRUMENT_MIXER_SURFACE, &args, &channel).expect("ran");
    assert_eq!(answer.output["written"], true, "{}", answer.output);
    let labelled = |editor: &Editor| editor.mixer.labels() == ["Outside"];
    step_until(&mut harness, "showed the outside label", labelled);
    assert_eq!(
        harness.get_by_label("label /c0").value().as_deref(),
        Some("Outside")
    );

    // Adding a channel writes the instrument and the surface's order; undoing it restores both.
    harness.get_by_label("new channel address").focus();
    harness.run_steps(2);
    harness.get_by_label("new channel address").type_text("/c9");
    harness.run_steps(1);
    harness.get_by_label("Add channel").click();
    harness.run_steps(4);
    assert!(harness.query_by_label("gain /c9").is_some());
    undo(&mut harness, "Undo");
    step_until(&mut harness, "dropped the undone channel", |editor| {
        editor.mixer.channels() == ["/c0"]
    });
    harness.run_steps(2);
    assert!(harness.query_by_label("gain /c9").is_none());
    assert!(
        (harness.query_by_label_contains("orders `/c9`, which is no channel")).is_none(),
        "the order is restored with the instrument"
    );
    assert_eq!(
        harness.get_by_label("label /c0").value().as_deref(),
        Some("Outside")
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn the_inspector_adds_a_library_processor_to_a_slot_in_one_step() {
    let scratch = Scratch::new("ui_inspector_library_slot");
    let config = TempConfig::new();
    let top = channelled(&scratch);
    let lib = top.parent().expect("in the library").to_path_buf();
    std::fs::write(lib.join("patches/gamma.json"), processor("gamma")).expect("write the patch");
    let mut editor = editor(&top, &config);
    editor.canvas.select(Some(Item::Node("/ch".to_string())));
    let mut harness = harness(editor);

    harness
        .get_by_label("Add slot from the library…")
        .scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label("Add slot from the library…").click();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while harness.query_by_label("patches/gamma.json").is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "never listed the patch"
        );
        harness.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The chooser's list ends below the side area's fold, where a pointer cannot reach.
    harness.get_by_label("patches/gamma.json").click_accesskit();
    harness.run_steps(4);

    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(slots_of(&harness, "/ch"), ["alpha", "beta", "gamma"]);
    let editor = harness.state_mut();
    let session = editor.session.as_mut().expect("a session");
    let engine = &editor.engine;
    let undone = crate::edit::restore(
        session,
        &|| engine.channel(),
        crate::session::Direction::Undo,
    );
    assert!(
        matches!(undone, crate::edit::Restored::Landed),
        "{undone:?}"
    );
    assert_eq!(slots_of(&harness, "/ch"), ["alpha", "beta"], "one step");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_mixer_the_engine_does_not_have_open_is_read_only_with_why() {
    let scratch = Scratch::new("ui_mixer_not_open");
    let config = TempConfig::new();
    let shown = mixer(&scratch, 1);
    // The engine plays another file than the one shown.
    let played = instrument(&scratch);
    reuben_native::test_support::within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = playing(&shown, played, &config);

        assert!(harness.state().mixer.shown());
        let why = "not the instrument the engine has open";
        assert!(harness.query_by_label_contains(why).is_some(), "said why");
        assert!(harness.query_by_label("Retry").is_some());
        assert!(
            harness.query_by_label("Add node").is_none(),
            "not an editable graph"
        );
        harness.get_by_label("Graph").click();
        harness.run_steps(4);
        assert!(harness.state().canvas.draws(&Item::Node("/c0".to_string())));
        assert!(
            harness.query_by_label("Add node").is_none(),
            "the graph is read-only"
        );
        harness.state_mut().engine.shutdown();
    });
}

/// Hover the indicator `name` until its details are up. The Engine menu shares the Engine
/// indicator's label; the indicators are drawn after the menus.
fn hover_indicator(harness: &mut Harness<'_, Editor>, name: &str) {
    (harness.get_all_by_label(name).last())
        .expect("an indicator of that name")
        .hover();
    harness.run_steps(3);
}

/// Move the pointer off every indicator and let their details go.
fn unhover(harness: &mut Harness<'_, Editor>) {
    harness.hover_at(egui::pos2(10.0, 600.0));
    harness.run_steps(3);
}

#[test]
fn a_local_engine_reads_running_on_every_indicator() {
    let scratch = Scratch::new("ui_indicators_local");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor_with(&top, &config, |config| EngineConfig {
        osc_out: Some("127.0.0.1:9".to_string()),
        ..config
    }));

    hover_indicator(&mut harness, "Engine");
    harness.get_by_label_contains("Engine: Local, running");
    unhover(&mut harness);
    hover_indicator(&mut harness, "Audio");
    harness.get_by_label_contains("Audio: Running");
    harness.get_by_label_contains("Device: default device");
    harness.get_by_label_contains("Sample rate:");
    harness.get_by_label_contains("Buffer size:");
    unhover(&mut harness);
    hover_indicator(&mut harness, "OSC");
    harness.get_by_label_contains("OSC: in off, out sending");
    harness.get_by_label_contains("OSC-in is off.");
    harness.get_by_label_contains("OSC-out sending to 127.0.0.1:9");
    harness.state_mut().engine.shutdown();
}

#[test]
fn the_indicators_share_the_menu_bars_row_and_its_right_end() {
    let scratch = Scratch::new("ui_indicators_row");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let harness = harness(editor(&top, &config));

    let file = harness.get_by_label("File").rect();
    // The Engine menu comes first; the indicator after it.
    let engine = (harness.get_all_by_label("Engine").last())
        .expect("the Engine indicator")
        .rect();
    let audio = harness.get_by_label("Audio").rect();
    let osc = harness.get_by_label("OSC").rect();
    for indicator in [engine, audio, osc] {
        assert!(
            (indicator.center().y - file.center().y).abs() < 2.0,
            "{indicator:?} is not on the menu bar's row {file:?}"
        );
    }
    assert!(engine.right() < audio.left() && audio.right() < osc.left());
    let screen = harness.ctx.content_rect();
    assert!(
        osc.right() > screen.right() - 40.0,
        "OSC ends at {}, the window at {}",
        osc.right(),
        screen.right()
    );
}

/// How far below the bottom of the menu row the canvas's first control starts.
fn gap_under_menu(harness: &Harness<'_, Editor>) -> f32 {
    harness.get_by_label("Add node").rect().top() - harness.get_by_label("File").rect().bottom()
}

/// How far under the bottom of the menu row the canvas starts, in points.
const MENU_TO_CANVAS: f32 = 11.0;

#[test]
fn the_menu_row_is_one_row_tall_and_is_the_only_top_panel() {
    let scratch = Scratch::new("ui_menu_row_height");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    let file = harness.get_by_label("File").rect();
    let osc = harness.get_by_label("OSC").rect();
    // No indicator is taller than the menu button beside it, so they do not stretch the row.
    assert!(
        osc.height() <= file.height() + 2.0,
        "an indicator is {} tall beside a {} menu",
        osc.height(),
        file.height()
    );
    // The empty window's line and the canvas both sit directly under the menu row's panel and the
    // central panel's margin, so they start at the same height; a panel between the menu and the
    // canvas that shows only with an instrument open would push the canvas below the line.
    let in_session = gap_under_menu(&harness);
    // The 11 points are the menu panel's bottom margin and the central panel's top margin, which
    // is where the canvas starts. Any further top panel adds a row, over 10 points more, in
    // whichever state it is drawn in; a theme change to either margin means updating this.
    assert!(
        in_session <= MENU_TO_CANVAS + 4.0,
        "the canvas starts {in_session} under the menu row, not about {MENU_TO_CANVAS}"
    );
    file_close(&mut harness);
    let empty = harness.get_by_label(EMPTY_WINDOW).rect().top() - file.bottom();
    assert!(
        (in_session - empty).abs() < 2.0,
        "the canvas starts {in_session} under the menu row, the empty window's line {empty}"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_strip_row_pushes_the_canvas_down_and_no_row_does_not() {
    let scratch = Scratch::new("ui_strip_layout");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    let canvas = |harness: &Harness<'_, Editor>| harness.get_by_label("Add node").rect().top();
    let empty = canvas(&harness);

    harness.state_mut().close_refused = Some("ui was not closed: stale".into());
    harness.run_steps(2);
    let refused = canvas(&harness);
    assert!(
        refused > empty + 10.0,
        "a refused close moved it {empty} to {refused}"
    );
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert_eq!(canvas(&harness), empty);

    let session = harness.state_mut().session.as_mut().expect("a session");
    session.undo_mut().set_note(Some("stepped".to_string()));
    harness.run_steps(2);
    let noted = canvas(&harness);
    assert!(
        noted > empty + 10.0,
        "an undo note moved it {empty} to {noted}"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_click_pins_the_details_until_a_click_elsewhere() {
    let scratch = Scratch::new("ui_indicators_pin");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label("Audio").click();
    harness.run_steps(3);
    harness.get_by_label_contains("Audio: Running");
    // Moved away, the pinned details stay.
    harness.hover_at(egui::pos2(10.0, 600.0));
    harness.run_steps(3);
    harness.get_by_label_contains("Audio: Running");
    harness.get_by_label("Add node").click();
    harness.run_steps(3);
    assert!(harness.query_by_label_contains("Audio: Running").is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_engine_that_did_not_start_reads_as_none_and_says_why() {
    let scratch = Scratch::new("ui_indicators_none");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut editor = editor(&top, &config);
    editor.engine = Engine::not_started("io-map does-not-exist.json: no such file");
    let mut harness = harness(editor);

    hover_indicator(&mut harness, "Engine");
    harness.get_by_label_contains("Engine: No engine");
    harness.get_by_label_contains("io-map does-not-exist.json: no such file");
    unhover(&mut harness);
    hover_indicator(&mut harness, "Audio");
    harness.get_by_label_contains("Audio: Off");
    unhover(&mut harness);
    hover_indicator(&mut harness, "OSC");
    harness.get_by_label_contains("OSC: Off");
}

#[test]
fn an_audio_device_that_did_not_open_and_a_taken_osc_port_read_as_such() {
    let scratch = Scratch::new("ui_indicators_fallback");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let engine = Engine::start_or_headless(
        EngineConfig {
            engine_addr: None,
            ..EngineConfig::new(Instrument::Path(top.clone()))
        },
        |config| match config.osc_in {
            Some(addr) => Err(reuben_native::engine::StartError::OscIn {
                addr,
                error: std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
            }),
            None => Err(reuben_native::engine::StartError::Audio(
                reuben_native::audio::AudioError::NoDevice,
            )),
        },
        reuben_native::engine::start_headless,
    );
    let mut editor = editor(&top, &config);
    editor.engine.shutdown();
    editor.engine = engine;
    let mut harness = harness(editor);

    hover_indicator(&mut harness, "Audio");
    harness.get_by_label_contains("Audio: Failed to start");
    harness.get_by_label_contains("Device: default device");
    unhover(&mut harness);
    hover_indicator(&mut harness, "OSC");
    harness.get_by_label_contains("OSC: in off, out not set");
    harness.get_by_label_contains("OSC-in is off:");
    harness.get_by_label_contains("OSC-out is not set.");
    harness.state_mut().engine.shutdown();
}

#[test]
fn an_attached_engine_that_answers_and_one_that_does_not() {
    use reuben_native::test_support::{start_headless, within};

    let scratch = Scratch::new("ui_indicators_attached");
    let config = TempConfig::new();
    let top = echoing(&scratch, 0.2);
    within(crate::engine::test_support::HANG_SECS, move || {
        let played = start_headless(crate::engine::test_support::config(top.clone()))
            .expect("the engine starts");
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(attached(addr.clone(), &config, None));
        step_until(&mut harness, "answered", |editor| {
            editor.engine.link().and_then(crate::link::Link::up) == Some(true)
        });
        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains("Engine: Attached, answering");
        harness.get_by_label_contains(&format!("Attached to the engine on {addr}"));
        unhover(&mut harness);
        hover_indicator(&mut harness, "Audio");
        harness.get_by_label_contains("Audio: Attached");
        harness.get_by_label_contains("The engine owns the audio device.");
        unhover(&mut harness);
        hover_indicator(&mut harness, "OSC");
        harness.get_by_label_contains("OSC: Attached");
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });

    // Nothing listens at the port the engine just freed.
    let addr = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        socket.local_addr().expect("its address").to_string()
    };
    let mut harness = harness(attached(addr, &TempConfig::new(), None));
    step_until(&mut harness, "found it silent", |editor| {
        editor.engine.link().and_then(crate::link::Link::up) == Some(false)
    });
    hover_indicator(&mut harness, "Engine");
    harness.get_by_label_contains("Engine: Not answering");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_held_instrument_lists_its_faults_on_the_engine_indicator() {
    use reuben_native::test_support::within;

    let scratch = Scratch::new("ui_indicators_held");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    within(crate::engine::test_support::HANG_SECS, move || {
        let mut harness = harness(editor(&top, &config));
        let channel = harness.state().engine.channel().expect("the engine runs");
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&top).expect("read")).expect("json");
        doc["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(json!({"type": "no_such_operator", "address": "/x"}));
        std::fs::write(&top, doc.to_string()).expect("write the broken instrument");
        channel
            .open(top.display().to_string(), None)
            .expect("the open ran");
        step_until(&mut harness, "held the broken instrument", |editor| {
            matches!(
                editor.session.as_ref().map(|s| s.status()),
                Some(Status::Held(_))
            )
        });
        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains("Engine: Instrument does not play");
        harness.get_by_label_contains("no_such_operator");
        // The old status line is not drawn beside the indicator.
        assert!(harness
            .query_by_label_contains("does not play as it is")
            .is_none());
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn the_strip_is_absent_with_nothing_to_show_and_present_for_a_rejected_edit_or_a_refused_close() {
    let scratch = Scratch::new("ui_strip");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let mut harness = harness(editor(&top, &config));
    assert!(harness.query_by_label("Dismiss").is_none());
    harness.state_mut().close_refused = Some("ui was not closed: stale".into());
    harness.run_steps(2);
    harness.get_by_label_contains("ui was not closed");
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert!(harness.query_by_label("Dismiss").is_none());
    *harness
        .state_mut()
        .session
        .as_mut()
        .expect("a session")
        .feedback_mut() = Some(Feedback::Conflict {
        source: top.display().to_string(),
    });
    harness.run_steps(2);
    harness.get_by_label_contains("did not land");
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert!(harness.query_by_label_contains("did not land").is_none());
    harness.state_mut().engine.shutdown();
}

/// Engine › Connect to Engine…, with `addr` typed as the address and `token`, when given, as the
/// token, and Connect clicked.
fn connect_to(harness: &mut Harness<'_, Editor>, addr: &str, token: Option<&str>) {
    open_menu(harness, "Engine");
    harness.get_by_label("Connect to Engine…").click();
    harness.run_steps(3);
    harness.get_by_label("Address").focus();
    harness.run_steps(1);
    replace_text(harness, "Address", addr);
    if let Some(token) = token {
        harness.get_by_label("Token").focus();
        harness.run_steps(1);
        replace_text(harness, "Token", token);
    }
    harness.get_by_label("Connect").click();
    harness.run_steps(1);
}

/// Whether the Connect dialog shows.
fn connect_dialog_shown(harness: &Harness<'_, Editor>) -> bool {
    // The dialog's section title, which `theme::section` draws in capitals.
    harness.query_by_label("CONNECT TO ENGINE").is_some()
}

/// `reuben play`, started by someone else on a loopback port, playing `top`.
fn played(top: &Path) -> reuben_native::engine::RunningEngine {
    reuben_native::test_support::start_headless(crate::engine::test_support::config(
        top.to_path_buf(),
    ))
    .expect("the engine starts")
}

/// Wait until the editor shows what the engine on `addr` plays, `top`.
fn wait_attached(harness: &mut Harness<'_, Editor>, addr: &str, top: &Path) {
    let top = top.display().to_string();
    step_until(harness, "attached and opened what it plays", |editor| {
        editor.engine.link().is_some_and(|link| link.addr() == addr)
            && editor.session.as_ref().is_some_and(|s| s.top() == top)
    });
}

#[test]
fn connect_to_engine_leaves_the_local_engine_for_the_one_reached() {
    let scratch = Scratch::new("ui_connect");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = played(&played_top);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(editor(&local_top, &config));
        let local = harness
            .state()
            .engine
            .channel()
            .expect("the local engine runs");
        open_menu(&mut harness, "Engine");
        assert!(greyed(&harness, "Disconnect"), "nothing to disconnect from");
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);

        connect_to(&mut harness, &addr, None);
        wait_attached(&mut harness, &addr, &played_top);
        harness.run_steps(2);
        assert!(
            !connect_dialog_shown(&harness),
            "the dialog closes on success"
        );
        assert!(local.ping().is_err(), "the editor's own engine stopped");
        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains("Engine: Attached, answering");
        harness.get_by_label_contains(&format!("Attached to the engine on {addr}"));
        assert!(harness.state().window_title().contains(&addr));

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_refused_token_keeps_the_dialog_open_with_the_reason() {
    use reuben_api::engine::Token;

    let scratch = Scratch::new("ui_connect_refused");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = reuben_native::test_support::start_headless(EngineConfig {
            engine_addr: Some("0.0.0.0:0".to_string()),
            token: Some(Token::new("s3cret").expect("a token")),
            ..crate::engine::test_support::config(played_top.clone())
        })
        .expect("the engine starts with a token");
        let addr = format!("127.0.0.1:{}", played.engine_addr().expect("bound").port());
        let mut harness = harness(editor(&local_top, &config));

        connect_to(&mut harness, &addr, Some("guess"));
        wait_for(&mut harness, "said the engine refused", |harness| {
            harness
                .query_by_label_contains("refused this editor")
                .is_some()
        });
        assert!(connect_dialog_shown(&harness));
        let local = harness
            .state()
            .engine
            .channel()
            .expect("the local engine runs");
        assert!(local.ping().is_ok(), "a refused connect stops nothing");
        assert_eq!(
            harness.state().session.as_ref().map(Session::top),
            Some(local_top.display().to_string().as_str())
        );
        assert!(harness.state().engine.link().is_none());
        assert!(
            crate::connect::History::load(config.dir())
                .addresses()
                .is_empty(),
            "an address no engine took is not remembered"
        );

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_refused_open_does_not_outlast_the_engine_it_was_refused_by() {
    let scratch = Scratch::new("ui_refused_open_switch");
    let other = Scratch::new("ui_refused_open_switch_b");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let played_top = echoing(&other, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = played(&played_top);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = emptied(&top, &config);
        std::fs::remove_file(&top).expect("remove the instrument");
        open_menu(&mut harness, "File");
        wait_for(&mut harness, "offered the recent list", |h| {
            !greyed(h, "Open Recent")
        });
        harness.get_by_label_contains("Open Recent").click();
        harness.run_steps(3);
        harness.get_by_label("ui").click();
        harness.run_steps(4);
        harness.get_by_label_contains("was not opened");

        connect_to(&mut harness, &addr, None);
        wait_attached(&mut harness, &addr, &played_top);
        assert!(harness.query_by_label_contains("was not opened").is_none());

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn enter_in_the_connect_dialog_connects() {
    let scratch = Scratch::new("ui_connect_enter");
    let other = Scratch::new("ui_connect_enter_b");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&other, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = played(&played_top);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(editor(&local_top, &config));
        open_menu(&mut harness, "Engine");
        harness.get_by_label("Connect to Engine…").click();
        harness.run_steps(3);
        harness.get_by_label("Address").focus();
        harness.run_steps(1);
        replace_text(&mut harness, "Address", &addr);
        harness.key_press(egui::Key::Enter);
        wait_attached(&mut harness, &addr, &played_top);
        assert!(!connect_dialog_shown(&harness));

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn disconnect_returns_to_a_local_engine_with_nothing_open() {
    let scratch = Scratch::new("ui_disconnect");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = played(&played_top);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut harness = harness(editor(&local_top, &config));
        connect_to(&mut harness, &addr, None);
        wait_attached(&mut harness, &addr, &played_top);

        open_menu(&mut harness, "Engine");
        harness.get_by_label("Disconnect").click();
        let mut titles = Vec::new();
        for _ in 0..4 {
            step_noting_titles(&mut harness, &mut titles);
        }
        harness.get_by_label(EMPTY_WINDOW);
        assert_eq!(titles.last().map(String::as_str), Some("reuben"));
        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains("Engine: Local, running");
        assert!(harness.query_by_label_contains("Attached").is_none());
        played
            .channel()
            .ping()
            .expect("disconnecting stopped nothing of the engine it left");
        // Nothing the left engine plays is followed into the window.
        for _ in 0..3 {
            harness.run_steps(1);
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        harness.get_by_label(EMPTY_WINDOW);

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_reached_address_is_offered_next_time_and_no_token_is_kept() {
    use reuben_api::engine::Token;

    let scratch = Scratch::new("ui_connect_remembered");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let played = reuben_native::test_support::start_headless(EngineConfig {
            engine_addr: Some("0.0.0.0:0".to_string()),
            token: Some(Token::new("s3cret-kept-nowhere").expect("a token")),
            ..crate::engine::test_support::config(played_top.clone())
        })
        .expect("the engine starts with a token");
        let addr = format!("127.0.0.1:{}", played.engine_addr().expect("bound").port());
        let mut first = harness(editor(&local_top, &config));
        connect_to(&mut first, &addr, Some("s3cret-kept-nowhere"));
        wait_attached(&mut first, &addr, &played_top);
        open_menu(&mut first, "Engine");
        first.get_by_label("Disconnect").click();
        first.run_steps(3);
        first.state_mut().engine.shutdown();

        // A later editor on the same config offers it.
        let mut later = harness(editor(&local_top, &config));
        open_menu(&mut later, "Engine");
        later.get_by_label("Connect to Engine…").click();
        later.run_steps(3);
        assert_eq!(
            later.get_by_label("Address").value().as_deref(),
            Some(addr.as_str())
        );
        later.get_by_label("Past addresses").click();
        later.run_steps(2);
        later.get_by_label(&addr);
        later.state_mut().engine.shutdown();

        let mut files = vec![config.path.clone()];
        let mut read = 0;
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            read += 1;
            let text = std::fs::read(&path).expect("a config file reads");
            assert!(
                !String::from_utf8_lossy(&text).contains("s3cret-kept-nowhere"),
                "{} holds the token",
                path.display()
            );
        }
        assert!(read > 0, "the address list was written");
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

#[test]
fn a_cancelled_connect_leaves_the_local_engine_playing() {
    let scratch = Scratch::new("ui_connect_cancelled");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);

    within(crate::engine::test_support::HANG_SECS, move || {
        // Takes every connection and never answers, as a wedged engine would.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = silent.local_addr().expect("bound").to_string();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for client in silent.incoming() {
                held.push(client);
            }
        });
        let mut harness = harness(editor(&local_top, &config));
        connect_to(&mut harness, &addr, None);
        harness.run_steps(1);
        harness.get_by_label("Reaching…");
        harness.get_by_label("Cancel").click();
        harness.run_steps(2);
        assert!(!connect_dialog_shown(&harness));
        // Past the attempt's ping budget, whose answer now has nowhere to land.
        std::thread::sleep(std::time::Duration::from_millis(1600));
        harness.run_steps(3);
        assert!(harness.state().engine.link().is_none());
        let local = harness
            .state()
            .engine
            .channel()
            .expect("the local engine runs");
        assert!(local.ping().is_ok());
        assert_eq!(
            harness.state().session.as_ref().map(Session::top),
            Some(local_top.display().to_string().as_str())
        );
        harness.state_mut().engine.shutdown();
    });
}

#[test]
fn disconnect_onto_a_taken_osc_in_port_says_so_on_the_osc_indicator() {
    let scratch = Scratch::new("ui_disconnect_osc_taken");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let played_top = echoing(&scratch, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").expect("a port to hold");
        let osc_in = taken.local_addr().expect("bound").to_string();
        let played = played(&played_top);
        let addr = played.engine_addr().expect("bound").to_string();
        let mut editor = editor(&local_top, &config);
        editor.launch = headless_launch(EngineFlags {
            osc_in: Some(osc_in),
            ..EngineFlags::default()
        });
        let mut harness = harness(editor);
        connect_to(&mut harness, &addr, None);
        wait_attached(&mut harness, &addr, &played_top);
        open_menu(&mut harness, "Engine");
        harness.get_by_label("Disconnect").click();
        harness.run_steps(4);

        hover_indicator(&mut harness, "Engine");
        harness.get_by_label_contains("Engine: Local, running");
        unhover(&mut harness);
        hover_indicator(&mut harness, "OSC");
        harness.get_by_label_contains("OSC-in is off:");
        drop(taken);
        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&played.shutdown());
    });
}

/// A forwarding proxy in front of the engine channel at `engine`, which holds each connection's
/// first line for `delay` before passing it on, and counts the subscriptions open through it.
struct Proxy {
    addr: String,
    subscribed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Proxy {
    fn before(engine: String, delay: std::time::Duration) -> Self {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{Shutdown, TcpStream};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a proxy port");
        let addr = listener.local_addr().expect("bound").to_string();
        let subscribed = Arc::new(AtomicUsize::new(0));
        std::thread::spawn({
            let subscribed = Arc::clone(&subscribed);
            move || {
                for client in listener.incoming() {
                    let Ok(client) = client else { return };
                    let (subscribed, engine) = (Arc::clone(&subscribed), engine.clone());
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(&client);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() {
                            return;
                        }
                        std::thread::sleep(delay);
                        let subscribe = matches!(
                            serde_json::from_str(&line),
                            Ok(reuben_api::engine::Request::Subscribe)
                        );
                        let Ok(upstream) = TcpStream::connect(&engine) else {
                            return;
                        };
                        if (&upstream).write_all(line.as_bytes()).is_err() {
                            return;
                        }
                        if subscribe {
                            subscribed.fetch_add(1, Ordering::AcqRel);
                        }
                        let (Ok(mut from), Ok(mut to)) = (upstream.try_clone(), client.try_clone())
                        else {
                            return;
                        };
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            let _ = to.shutdown(Shutdown::Write);
                        });
                        // Until the client closes its end.
                        let _ = std::io::copy(&mut reader, &mut &upstream);
                        if subscribe {
                            subscribed.fetch_sub(1, Ordering::AcqRel);
                        }
                        let _ = upstream.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self { addr, subscribed }
    }

    fn subscribed(&self) -> usize {
        self.subscribed.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[test]
fn switching_away_from_an_attached_engine_closes_its_subscription() {
    let scratch = Scratch::new("ui_switch_unsubscribes");
    let other = Scratch::new("ui_switch_unsubscribes_b");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let a_top = echoing(&scratch, 0.2);
    let b_top = echoing(&other, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let a = played(&a_top);
        let b = played(&b_top);
        let proxy = Proxy::before(
            a.engine_addr().expect("bound").to_string(),
            std::time::Duration::ZERO,
        );
        let b_addr = b.engine_addr().expect("bound").to_string();
        let mut harness = harness(editor(&local_top, &config));

        connect_to(&mut harness, &proxy.addr, None);
        wait_attached(&mut harness, &proxy.addr, &a_top);
        wait_for(&mut harness, "subscribed to the first engine", |_| {
            proxy.subscribed() == 1
        });

        connect_to(&mut harness, &b_addr, None);
        wait_attached(&mut harness, &b_addr, &b_top);
        wait_for(
            &mut harness,
            "closed the first engine's subscription",
            |_| proxy.subscribed() == 0,
        );

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&a.shutdown());
        reuben_native::diagnostics::log_snapshot(&b.shutdown());
    });
}

#[test]
fn an_engine_that_answers_after_cancel_is_never_attached_to() {
    let scratch = Scratch::new("ui_late_answer");
    let other = Scratch::new("ui_late_answer_b");
    let config = TempConfig::new();
    let local_top = instrument(&scratch);
    let a_top = echoing(&scratch, 0.2);
    let b_top = echoing(&other, 0.2);

    within(crate::engine::test_support::HANG_SECS, move || {
        let a = played(&a_top);
        let b = played(&b_top);
        // Answers well inside the attempt's ping budget, but only after the user has cancelled.
        let slow = Proxy::before(
            a.engine_addr().expect("bound").to_string(),
            std::time::Duration::from_millis(800),
        );
        let b_addr = b.engine_addr().expect("bound").to_string();
        let mut harness = harness(editor(&local_top, &config));

        connect_to(&mut harness, &slow.addr, None);
        harness.run_steps(1);
        harness.get_by_label("Reaching…");
        harness.get_by_label("Cancel").click();
        harness.run_steps(2);
        connect_to(&mut harness, &b_addr, None);
        wait_attached(&mut harness, &b_addr, &b_top);

        let a_name = a_top.display().to_string();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1600);
        while std::time::Instant::now() < deadline {
            harness.run_steps(1);
            let editor = harness.state();
            assert_eq!(editor.engine.link().map(Link::addr), Some(b_addr.as_str()));
            assert!(
                editor.session.as_ref().is_none_or(|s| s.top() != a_name),
                "the cancelled engine was followed"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            slow.subscribed(),
            0,
            "nothing subscribed to the cancelled engine"
        );

        harness.state_mut().engine.shutdown();
        reuben_native::diagnostics::log_snapshot(&a.shutdown());
        reuben_native::diagnostics::log_snapshot(&b.shutdown());
    });
}

#[test]
fn an_unreadable_address_list_is_said_until_dismissed() {
    let scratch = Scratch::new("ui_engines_unreadable");
    let config = TempConfig::new();
    let top = instrument(&scratch);
    let path = config.dir().path("engines.json").expect("a config path");
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("the config dir");
    std::fs::write(&path, "not json").expect("an unreadable list");
    let mut harness = harness(editor(&top, &config));

    harness.get_by_label_contains("the engine addresses");
    harness.get_by_label("Dismiss").click();
    harness.run_steps(2);
    assert!(harness
        .query_by_label_contains("the engine addresses")
        .is_none());
    harness.state_mut().engine.shutdown();
}

/// Give `/c0` of the mixer `top` a slot for each of `patches`, in order, each playing
/// `patches/<name>.json` written beside it.
fn slotted_with(top: &Path, patches: &[&str]) {
    use reuben_api::authoring::{
        add_instrument_resource, set_instrument_channel_slot, AddInstrumentResource,
        SetInstrumentChannelSlot,
    };

    let lib = top.parent().expect("in the library");
    std::fs::create_dir_all(lib.join("patches")).expect("create the patch directory");
    let source = top.display().to_string();
    let store = FsResolver::for_document(&source);
    for (index, name) in patches.iter().enumerate() {
        let patch = lib.join(format!("patches/{name}.json"));
        std::fs::write(&patch, processor(name)).expect("write the patch");
        let added = add_instrument_resource(
            &AddInstrumentResource {
                source: source.clone(),
                id: name.to_string(),
                resource_source: format!("patches/{name}.json"),
                expect: None,
            },
            &store,
        )
        .expect("the resource is added");
        assert!(added.output.written, "{:?}", added.output.report);
        let set = set_instrument_channel_slot(
            &SetInstrumentChannelSlot {
                source: source.clone(),
                channel: "/c0".to_string(),
                index,
                patch: name.to_string(),
                ..Default::default()
            },
            &store,
        )
        .expect("the slot is set");
        assert!(set.output.written, "{:?}", set.output.report);
    }
}

/// The name of slot `index` of `/c0`, which holds `patch`.
fn slot_name(index: usize, patch: &str) -> String {
    format!("/c0 slot {index}: {patch}")
}

/// Open slot `index` of `/c0`'s window by clicking its name.
fn open_slot_window(harness: &mut Harness<'_, Editor>, index: usize) {
    let patch = slots_of(harness, "/c0")[index].clone();
    let name = slot_name(index, &patch);
    harness.get_by_label(&name).scroll_to_me();
    harness.run_steps(20);
    harness.get_by_label(&name).click();
    harness.run_steps(4);
}

/// Right-click slot `index` of `/c0`'s name and pick the context-menu entry labelled `entry`.
fn slot_menu(harness: &mut Harness<'_, Editor>, index: usize, entry: &str) {
    let patch = slots_of(harness, "/c0")[index].clone();
    harness
        .get_by_label(&slot_name(index, &patch))
        .click_secondary();
    harness.run_steps(2);
    harness.get_by_label(entry).click();
    harness.run_steps(2);
}

/// The literal slot `index` of `/c0` holds for `input`, in the viewed document.
fn slot_literal(harness: &Harness<'_, Editor>, index: usize, input: &str) -> Option<f64> {
    use reuben_api::authoring::InputValue;

    let session = harness.state().session.as_ref().expect("a session");
    let top = session.viewed().read.as_ref().expect("the document reads");
    let node = top.nodes.iter().find(|n| n.address == "/c0")?;
    let held = node
        .slots
        .get(index)?
        .inputs
        .iter()
        .find(|i| i.name == input)?;
    match &held.value {
        InputValue::Literal { value } => value.as_f64(),
        InputValue::Wire { .. } => None,
    }
}

#[test]
fn a_slot_shows_no_faders_on_its_strip_and_opens_its_controls_in_a_window() {
    let scratch = Scratch::new("ui_mixer_slot_window");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));

    assert!(harness.query_by_label("/c0 s0 amount").is_none());
    assert!(harness.query_by_label("Amount").is_none(), "no control yet");
    assert!(harness.query_by_label("/c0 slot 0: alpha").is_some());
    open_slot_window(&mut harness, 0);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · alpha"]);
    assert!(harness.query_by_label("/c0 · s0 · alpha").is_some());
    assert!(
        harness.query_by_label("Amount").is_some(),
        "the generated panel"
    );
    assert!(harness
        .query_by_label_contains("open alpha itself to change the layout")
        .is_some());

    // Asked again, the window it has is raised rather than another opened.
    open_slot_window(&mut harness, 0);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · alpha"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn learn_from_a_slot_windows_control_appends_a_slot_bind() {
    let scratch = Scratch::new("ui_mixer_slot_window_learn");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });
    open_slot_window(&mut harness, 0);

    learn_from_control(&mut harness, "Amount", "/c0/s0/amount");
    let prompt = harness.state().learn.prompt().expect("armed");
    harness.get_by_label(&prompt);
    send_midi_on(&harness, 1, 74);
    step_until(&mut harness, "write the learned route", |editor| {
        editor.learn.armed().is_none() && !editor.midi_map.model().rows.is_empty()
    });
    assert_eq!(
        bound_routes(&harness),
        [bound("/c0/s0/amount", "cc 74 on channel 1")]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_windows_control_shows_its_routes_and_unlearns_one() {
    let scratch = Scratch::new("ui_mixer_slot_window_unlearn");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });
    map_cc(&mut harness, &top, "/c0/s0/amount", 1, 74);
    map_cc(&mut harness, &top, "/c0/s0/amount", 2, 20);
    open_slot_window(&mut harness, 0);
    assert!(
        harness.query_by_label_contains("CC74 ch1").is_some(),
        "the window's control shows its routes"
    );

    right_click(&mut harness, "Amount");
    harness.get_by_label("Unlearn CC20 ch2").click();
    step_until(&mut harness, "remove the route", |editor| {
        editor.midi_map.model().rows.len() == 1
    });
    assert_eq!(
        bound_routes(&harness),
        [bound("/c0/s0/amount", "cc 74 on channel 1")]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn learn_from_a_controls_panel_control_on_a_slot_input_appends_a_slot_bind() {
    use reuben_api::authoring::{set_instrument_surface_control, SetInstrumentSurfaceControl};

    let scratch = Scratch::new("ui_mixer_slot_control_learn");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let source = top.display().to_string();
    let set = set_instrument_surface_control(
        &SetInstrumentSurfaceControl {
            source: source.clone(),
            surface: SurfaceKind::Screen,
            index: None,
            control: serde_json::from_value(json!({"bind": "/c0/s0/amount"})).expect("a control"),
            expect: None,
        },
        &FsResolver::for_document(&source),
    )
    .expect("the control is set");
    assert!(set.output.written, "{:?}", set.output.report);
    let mut harness = harness(editor(&top, &config));
    step_until(&mut harness, "read the map's interface", |editor| {
        editor.midi_map.model().boundary.is_some()
    });

    learn_from_control(&mut harness, "C0 S0 Amount", "/c0/s0/amount");
    send_midi_on(&harness, 1, 74);
    step_until(&mut harness, "write the learned route", |editor| {
        editor.learn.armed().is_none() && !editor.midi_map.model().rows.is_empty()
    });
    assert_eq!(
        bound_routes(&harness),
        [bound("/c0/s0/amount", "cc 74 on channel 1")]
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn slot_windows_open_side_by_side_and_one_asked_for_again_comes_to_the_front() {
    let scratch = Scratch::new("ui_mixer_slot_window_front");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));

    open_slot_window(&mut harness, 0);
    open_slot_window(&mut harness, 1);
    let mixer = &harness.state().mixer;
    assert_eq!(
        mixer.slot_windows(),
        ["/c0 · s0 · alpha", "/c0 · s1 · beta"]
    );
    assert_eq!(
        mixer.raised(&harness.ctx).as_deref(),
        Some("/c0 · s1 · beta")
    );

    open_slot_window(&mut harness, 0);
    let mixer = &harness.state().mixer;
    assert_eq!(mixer.slot_windows().len(), 2);
    assert_eq!(
        mixer.raised(&harness.ctx).as_deref(),
        Some("/c0 · s0 · alpha")
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn clicking_a_slots_name_opens_its_window_and_a_drag_does_not() {
    let scratch = Scratch::new("ui_mixer_slot_window_click");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));

    let alpha = harness.get_by_label("/c0 slot 0: alpha").rect().center();
    let beta = harness.get_by_label("/c0 slot 1: beta").rect().center();
    for (pos, pressed) in [(alpha, true), (beta, false)] {
        harness.event(egui::Event::PointerMoved(pos));
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(2);
    }
    assert!(harness.state().mixer.slot_windows().is_empty());
    assert_eq!(slots_of(&harness, "/c0"), ["beta", "alpha"]);

    harness.get_by_label("/c0 slot 0: beta").click();
    harness.run_steps(4);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · beta"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slots_context_menu_replaces_and_opens_its_graph() {
    let scratch = Scratch::new("ui_mixer_slot_context_menu");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));
    assert!(harness.query_by_label("Remove /c0 slot 0").is_none());

    harness.get_by_label("/c0 slot 0: alpha").click_secondary();
    harness.run_steps(2);
    harness.get_by_label("Replace /c0 slot 0").click();
    harness.run_steps(2);
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "beta")
        .click();
    harness.run_steps(4);
    assert_eq!(slots_of(&harness, "/c0"), ["beta", "beta"]);

    slot_menu(&mut harness, 1, "Edit graph of /c0 slot 1");
    harness.run_steps(4);
    let session = harness.state().session.as_ref().expect("a session");
    assert_ne!(session.viewed().source, session.top());

    harness.state_mut().engine.shutdown();
}

/// Where the strip after `/c0` starts: how wide `/c0`'s strip is.
fn next_strip_x(harness: &Harness<'_, Editor>) -> f32 {
    harness.get_by_label("Add slot to /c1").rect().min.x
}

#[test]
fn a_long_patch_name_widens_its_strip_by_no_more_than_the_name_width() {
    let long = "a_patch_with_a_very_long_name_indeed_yes_really";
    let config = TempConfig::new();

    let empty_scratch = Scratch::new("ui_mixer_strip_width_empty");
    let empty_top = mixer(&empty_scratch, 2);
    let mut empty = harness(editor(&empty_top, &config));
    empty.run_steps(4);
    let bare = next_strip_x(&empty);
    empty.state_mut().engine.shutdown();

    let scratch = Scratch::new("ui_mixer_strip_width_slotted");
    let top = mixer(&scratch, 2);
    slotted_with(&top, &[long]);
    let mut slotted = harness(editor(&top, &config));
    slotted.run_steps(4);
    let held = next_strip_x(&slotted);
    slotted.state_mut().engine.shutdown();

    assert!(
        held - bare <= crate::mixer::SLOT_NAME_WIDTH,
        "a slot widened its strip from {bare} to {held}"
    );
}

#[test]
fn a_slots_context_menu_removes_it() {
    let scratch = Scratch::new("ui_mixer_slot_context_remove");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));

    slot_menu(&mut harness, 0, "Remove /c0 slot 0");
    harness.run_steps(4);
    assert_eq!(slots_of(&harness, "/c0"), ["beta"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_window_closes_when_its_slot_plays_another_patch() {
    let scratch = Scratch::new("ui_mixer_slot_window_replace");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    open_slot_window(&mut harness, 1);

    slot_menu(&mut harness, 0, "Replace /c0 slot 0");
    harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "beta")
        .click();
    harness.run_steps(4);
    assert_eq!(slots_of(&harness, "/c0"), ["beta", "beta"]);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s1 · beta"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_windows_close_button_closes_it() {
    let scratch = Scratch::new("ui_mixer_slot_window_close");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);

    harness.get_by_label("Close window").click();
    harness.run_steps(2);
    assert!(harness.state().mixer.slot_windows().is_empty());
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_window_control_sends_live_then_writes_the_slot_on_release() {
    let scratch = Scratch::new("ui_mixer_slot_knob");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    let before = top_hash(&harness);

    let fader = (harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Amount")).rect();
    // The generated panel stands a fader upright: up raises it.
    let (from, to) = (fader.center(), fader.center_top());
    hold(&mut harness, from, to);
    let inspector = &harness.state().inspector;
    assert!(
        (inspector.sent.iter()).any(|address| address == "/c0/s0/amount/in"),
        "{:?}",
        inspector.sent
    );
    assert_eq!(top_hash(&harness), before, "nothing is written while held");

    harness.drop_at(to);
    harness.run_steps(4);
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(harness.state().inspector.writes, 1, "once");
    let amount = slot_literal(&harness, 0, "amount");
    assert!(amount.is_some_and(|a| a > 0.5), "{amount:?}");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_control_dragged_in_the_top_one_of_two_overlapping_slot_windows_writes_once() {
    use egui::accesskit::Role;

    let scratch = Scratch::new("ui_mixer_slot_window_overlap");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    open_slot_window(&mut harness, 1);
    let mixer = &harness.state().mixer;
    assert_eq!(
        mixer.raised(&harness.ctx).as_deref(),
        Some("/c0 · s1 · beta")
    );

    // Dragged by its title bar onto the other, so its fader lies over the other's.
    // The window's node spans the whole window; its title bar is its top strip.
    let bar = harness.get_by_label("/c0 · s1 · beta").rect().left_top() + egui::vec2(60.0, 12.0);
    drag(&mut harness, bar, bar + egui::vec2(24.0, -24.0));
    let mixer = &harness.state().mixer;
    assert_eq!(
        mixer.raised(&harness.ctx).as_deref(),
        Some("/c0 · s1 · beta")
    );
    let faders: Vec<egui::Rect> = (harness.query_all_by_role_and_label(Role::Slider, "Amount"))
        .map(|node| node.rect())
        .collect();
    assert_eq!(faders.len(), 2);
    assert_eq!(faders[0], faders[1], "one over the other");
    let (from, to) = (faders[0].center(), faders[0].center_top());
    hold(&mut harness, from, to);
    harness.drop_at(to);
    harness.run_steps(4);

    assert_eq!(harness.state().inspector.writes, 1, "once, on release");
    let beta = slot_literal(&harness, 1, "amount");
    assert!(beta.is_some_and(|a| a > 0.5), "{beta:?}");
    assert_eq!(
        slot_literal(&harness, 0, "amount"),
        None,
        "the window under it"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_with_a_surface_doc_shows_its_layout() {
    let scratch = Scratch::new("ui_mixer_slot_surface");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let patch = slotted(&top);
    let surfaces = patch.parent().expect("a directory").join("surfaces");
    std::fs::create_dir_all(&surfaces).expect("create the surfaces directory");
    let doc = json!({"surface_version": 1, "instrument": "alpha",
                     "controls": [{"bind": "amount", "label": "Drive", "widget": "radial"}]});
    std::fs::write(surfaces.join("alpha.json"), doc.to_string()).expect("write the doc");
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);

    assert!(harness.query_by_label("Drive").is_some(), "the doc's label");
    assert!(harness.query_by_label("Amount").is_none());
    assert!(harness
        .query_by_label_contains("Laid out from its surface doc")
        .is_some());
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_double_click_on_a_slot_window_knob_writes_its_default_once() {
    let scratch = Scratch::new("ui_mixer_slot_knob_reset");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let patch = slotted(&top);
    let surfaces = patch.parent().expect("a directory").join("surfaces");
    std::fs::create_dir_all(&surfaces).expect("create the surfaces directory");
    let doc = json!({"surface_version": 1, "instrument": "alpha",
                     "controls": [{"bind": "amount", "label": "Drive", "widget": "radial"}]});
    std::fs::write(surfaces.join("alpha.json"), doc.to_string()).expect("write the doc");
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);

    // The knob sits under its label.
    let label = harness.get_by_label("Drive").rect();
    let knob = egui::pos2(label.min.x + 20.0, label.max.y + 24.0);
    hold(&mut harness, knob, knob + egui::vec2(0.0, -40.0));
    harness.drop_at(knob + egui::vec2(0.0, -40.0));
    harness.run_steps(4);
    let turned = slot_literal(&harness, 0, "amount");
    assert!(turned.is_some_and(|a| a > 0.5), "{turned:?}");
    assert_eq!(harness.state().inspector.writes, 1);

    // The harness steps its clock a quarter second a frame, past a double-click's usual delay.
    harness
        .ctx
        .options_mut(|o| o.input_options.max_double_click_delay = 2.0);
    harness.hover_at(knob);
    harness.run_steps(1);
    for pressed in [true, false, true, false] {
        harness.event(egui::Event::PointerButton {
            pos: knob,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(1);
    }
    harness.run_steps(4);
    assert_eq!(
        slot_literal(&harness, 0, "amount"),
        Some(0.5),
        "the default"
    );
    assert_eq!(harness.state().inspector.writes, 2, "the reset, once");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_window_with_more_controls_than_fit_scrolls_to_the_last() {
    let scratch = Scratch::new("ui_mixer_slot_window_scroll");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let patch = slotted(&top);
    let mut alpha: serde_json::Value =
        serde_json::from_str(&processor("alpha")).expect("the patch parses");
    let inputs = alpha["interface"]["inputs"]
        .as_object_mut()
        .expect("inputs");
    for i in 0..16 {
        let input = json!({"type": "f32", "default": 0.5, "min": 0.0, "max": 1.0});
        inputs.insert(format!("knob{i:02}"), input);
    }
    std::fs::write(&patch, alpha.to_string()).expect("write the patch");
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);

    let window = harness.get_by_label("/c0 · s0 · alpha").rect();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    assert!(screen.contains_rect(window), "{window:?}");
    let last = || harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Knob15");
    assert!(last().rect().min.y > window.max.y, "below the fold");
    last().scroll_to_me();
    harness.run_steps(20);
    let last = harness
        .get_by_role_and_label(egui::accesskit::Role::Slider, "Knob15")
        .rect();
    assert!(
        window.contains_rect(last),
        "scrolled into the window: {last:?}"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_window_follows_its_slot_when_it_moves() {
    let scratch = Scratch::new("ui_mixer_slot_window_move");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 1);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s1 · beta"]);

    let alpha = harness.get_by_label("/c0 slot 0: alpha").rect().center();
    let beta = harness.get_by_label("/c0 slot 1: beta").rect().center();
    drag(&mut harness, beta, alpha);

    assert_eq!(slots_of(&harness, "/c0"), ["beta", "alpha"]);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · beta"]);
    harness.state_mut().engine.shutdown();
}

/// The `bind` of each control of the surface doc `lib/surfaces/<file>`, in doc order.
fn binds_in(scratch: &Scratch, file: &str) -> Vec<String> {
    let text = std::fs::read_to_string(scratch.path(&format!("lib/surfaces/{file}")))
        .expect("the surface doc");
    let doc = reuben_api::surface::SurfaceDoc::parse(&text).expect("the surface doc parses");
    doc.controls.iter().map(|c| c.bind.clone()).collect()
}

#[test]
fn undoing_a_slot_move_puts_the_slot_binds_back_with_it() {
    let scratch = Scratch::new("ui_mixer_slot_move_undo");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let surfaces = scratch.path("lib/surfaces");
    std::fs::write(
        surfaces.join("desk.json"),
        r#"{"surface_version":1,"instrument":"desk","controls":[
            {"bind":"/c0/s0/amount","label":"A"},{"bind":"/c0/s1/amount","label":"B"}]}"#,
    )
    .expect("write the screen doc");
    std::fs::write(
        surfaces.join("desk.midi.json"),
        r#"{"surface_version":1,"instrument":"desk","controls":[
            {"bind":"/c0/s0/amount","midi":{"kind":"cc","channel":1,"cc":1}}]}"#,
    )
    .expect("write the MIDI map");
    let mut harness = harness(editor(&top, &config));

    let alpha = harness.get_by_label("/c0 slot 0: alpha").rect().center();
    let beta = harness.get_by_label("/c0 slot 1: beta").rect().center();
    drag(&mut harness, beta, alpha);
    assert_eq!(slots_of(&harness, "/c0"), ["beta", "alpha"]);
    assert_eq!(
        binds_in(&scratch, "desk.json"),
        ["/c0/s1/amount", "/c0/s0/amount"]
    );
    assert_eq!(binds_in(&scratch, "desk.midi.json"), ["/c0/s1/amount"]);

    undo(&mut harness, "Undo");
    assert_eq!(slots_of(&harness, "/c0"), ["alpha", "beta"]);
    assert_eq!(
        binds_in(&scratch, "desk.json"),
        ["/c0/s0/amount", "/c0/s1/amount"]
    );
    assert_eq!(binds_in(&scratch, "desk.midi.json"), ["/c0/s0/amount"]);

    undo(&mut harness, "Redo");
    assert_eq!(slots_of(&harness, "/c0"), ["beta", "alpha"]);
    assert_eq!(binds_in(&scratch, "desk.midi.json"), ["/c0/s1/amount"]);
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_move_whose_screen_doc_changed_since_is_not_undone() {
    let scratch = Scratch::new("ui_mixer_slot_move_undo_conflict");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let screen = scratch.path("lib/surfaces/desk.json");
    std::fs::write(
        &screen,
        r#"{"surface_version":1,"instrument":"desk","controls":[{"bind":"/c0/s0/amount"}]}"#,
    )
    .expect("write the screen doc");
    let mut harness = harness(editor(&top, &config));
    let alpha = harness.get_by_label("/c0 slot 0: alpha").rect().center();
    let beta = harness.get_by_label("/c0 slot 1: beta").rect().center();
    drag(&mut harness, beta, alpha);
    let theirs = r#"{"surface_version":1,"instrument":"desk","controls":[{"bind":"master"}]}"#;
    std::fs::write(&screen, theirs).expect("write over the screen doc");

    undo(&mut harness, "Undo");
    assert_eq!(
        slots_of(&harness, "/c0"),
        ["beta", "alpha"],
        "nothing undone"
    );
    assert_eq!(binds_in(&scratch, "desk.json"), ["master"]);
    let session = harness.state().session.as_ref().expect("a session");
    let note = session.undo().note().expect("the undo says why");
    assert!(
        note.contains("desk.json was changed outside the editor"),
        "{note}"
    );
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_move_whose_screen_doc_is_gone_or_broken_keeps_its_undo_step() {
    for (case, broken) in [("gone", None), ("broken", Some("{ not a doc"))] {
        let scratch = Scratch::new(&format!("ui_mixer_slot_move_undo_{case}"));
        let config = TempConfig::new();
        let top = mixer(&scratch, 1);
        slotted_with(&top, &["alpha", "beta"]);
        let screen = scratch.path("lib/surfaces/desk.json");
        std::fs::write(
            &screen,
            r#"{"surface_version":1,"instrument":"desk","controls":[{"bind":"/c0/s0/amount"}]}"#,
        )
        .expect("write the screen doc");
        let mut harness = harness(editor(&top, &config));
        let alpha = harness.get_by_label("/c0 slot 0: alpha").rect().center();
        let beta = harness.get_by_label("/c0 slot 1: beta").rect().center();
        drag(&mut harness, beta, alpha);
        let moved = std::fs::read_to_string(&screen).expect("the moved screen doc");
        match broken {
            None => std::fs::remove_file(&screen).expect("remove the screen doc"),
            Some(text) => std::fs::write(&screen, text).expect("break the screen doc"),
        }

        undo(&mut harness, "Undo");
        assert_eq!(slots_of(&harness, "/c0"), ["beta", "alpha"], "{case}");
        let session = harness.state().session.as_ref().expect("a session");
        let note = session.undo().note().expect("the undo says why");
        assert!(
            note.contains("desk.json was changed outside the editor"),
            "{case}: {note}"
        );
        assert!(
            session
                .undo()
                .next(crate::session::Direction::Undo)
                .is_some(),
            "{case}: the step stays"
        );

        std::fs::write(&screen, moved).expect("put the screen doc back");
        undo(&mut harness, "Undo");
        assert_eq!(slots_of(&harness, "/c0"), ["alpha", "beta"], "{case}");
        assert_eq!(binds_in(&scratch, "desk.json"), ["/c0/s0/amount"], "{case}");
        harness.state_mut().engine.shutdown();
    }
}

#[test]
fn a_slot_window_closes_when_its_slot_is_removed() {
    let scratch = Scratch::new("ui_mixer_slot_window_remove");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted_with(&top, &["alpha", "beta"]);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    open_slot_window(&mut harness, 1);

    slot_menu(&mut harness, 0, "Remove /c0 slot 0");
    harness.run_steps(4);
    assert_eq!(slots_of(&harness, "/c0"), ["beta"]);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · beta"]);
    assert!(harness.query_by_label("/c0 · s0 · alpha").is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_window_reads_the_instrument_its_slots_resource_row_names_now() {
    use reuben_agent_tools::names;
    use reuben_api::authoring::SetInstrumentResource;
    use reuben_api::engine::call_tool;

    let scratch = Scratch::new("ui_mixer_slot_window_repoint");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let patches = slotted(&top).parent().expect("a directory").to_path_buf();
    std::fs::write(patches.join("gamma.json"), processor("gamma")).expect("write the patch");
    let surfaces = patches.join("surfaces");
    std::fs::create_dir_all(&surfaces).expect("create the surfaces directory");
    let doc = json!({"surface_version": 1, "instrument": "gamma",
                     "controls": [{"bind": "amount", "label": "Tone", "widget": "radial"}]});
    std::fs::write(surfaces.join("gamma.json"), doc.to_string()).expect("write the doc");
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    assert!(harness.query_by_label("Amount").is_some());

    // Another client points the slot's resource row at another file; the patch id is the same.
    let channel = harness.state().engine.channel().expect("the engine runs");
    let args = SetInstrumentResource {
        source: top.display().to_string(),
        id: "alpha".to_string(),
        resource_source: "patches/gamma.json".to_string(),
        expect: None,
    };
    let answer = call_tool(names::SET_INSTRUMENT_RESOURCE, &args, &channel).expect("ran");
    assert_eq!(answer.output["written"], true, "{}", answer.output);
    step_until(&mut harness, "read the new file's panel", |editor| {
        (editor.mixer.slot_sources().iter())
            .any(|source| Path::new(source).file_name() == Some("gamma.json".as_ref()))
    });
    harness.run_steps(2);
    assert_eq!(harness.state().mixer.slot_windows(), ["/c0 · s0 · alpha"]);
    assert!(harness.query_by_label("Tone").is_some(), "gamma's layout");
    assert!(harness.query_by_label("Amount").is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_slot_windows_control_is_added_to_the_mixers_controls_once() {
    let scratch = Scratch::new("ui_mixer_slot_window_add_control");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    slotted(&top);
    let mut harness = harness(editor(&top, &config));
    open_slot_window(&mut harness, 0);
    let added = |editor: &Editor| {
        (editor.controls.binds().iter())
            .filter(|bind| **bind == "/c0/s0/amount")
            .count()
    };
    assert_eq!(added(harness.state()), 0);

    right_click(&mut harness, "Amount");
    harness.get_by_label("Add to mixer controls").click();
    step_until(&mut harness, "write the control", |editor| {
        added(editor) == 1
    });

    right_click(&mut harness, "Amount");
    harness.get_by_label("Add to mixer controls").click();
    harness.run_steps(4);
    assert_eq!(added(harness.state()), 1, "not added twice");
    assert!(harness
        .query_by_label_contains("already has a control on the controls panel")
        .is_some());
    harness.state_mut().engine.shutdown();
}

/// The one slider of the controls panel: every other is a master fader.
fn control_slider<'h>(harness: &'h Harness<'_, Editor>) -> egui_kittest::Node<'h> {
    harness.get_by(|node| {
        node.role() == egui::accesskit::Role::Slider
            && !node.label().is_some_and(|l| l.starts_with("Master"))
    })
}

/// The repo's built-in library, which carries `patches/master-gain.json`.
fn builtin_library() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instruments")
}

/// [`editor`], its engine finding what is not beside an instrument in the built-in library.
fn editor_with_library(top: &Path, config: &TempConfig) -> Editor {
    editor_with(top, config, |config| EngineConfig {
        builtin_root: Some(builtin_library()),
        ..config
    })
}

/// `lib/<name>.json`: an oscillator played on each of `outputs`, and an `f32` level on the control
/// output `ctl`, with `nodes` added. Its resources name `patches/master-gain.json` when `nodes`
/// does.
fn amplified(
    scratch: &Scratch,
    name: &str,
    outputs: &[(&str, &str)],
    nodes: &[serde_json::Value],
) -> PathBuf {
    let lib = scratch.path("lib");
    std::fs::create_dir_all(&lib).expect("create the library directory");
    let top = lib.join(format!("{name}.json"));
    let mut interface = serde_json::Map::new();
    for (output, from) in outputs {
        interface.insert(output.to_string(), json!({ "from": from }));
    }
    interface.insert("ctl".to_string(), json!({ "from": "/half.out" }));
    let mut all = vec![
        json!({"type": "oscillator", "address": "/osc"}),
        json!({"type": "mul_f32_value", "address": "/half", "inputs": {"a": 0.5}}),
    ];
    all.extend(nodes.iter().cloned());
    let mut text = json!({
        "format_version": 4,
        "instrument": name,
        "interface": {"outputs": interface},
        "nodes": all
    });
    if !nodes.is_empty() {
        text["resources"] = json!({"master-gain": "patches/master-gain.json"});
    }
    let text = serde_json::to_string_pretty(&text).expect("the instrument encodes");
    std::fs::write(&top, text).expect("write the instrument");
    top
}

/// The open instrument's top-level document as the session last read it.
fn read_top(harness: &Harness<'_, Editor>) -> reuben_api::authoring::InstrumentStructure {
    let session = harness.state().session.as_ref().expect("a session");
    (session.tree().top().read.clone()).expect("the document reads")
}

/// The wire-ref feeding the output pipe `name` of the open instrument.
fn feeding_output(harness: &Harness<'_, Editor>, name: &str) -> String {
    let top = read_top(harness);
    let output = top
        .outputs
        .iter()
        .find(|o| o.name == name)
        .expect("the output");
    crate::inspector::wire_source(&output.from)
}

/// The `level` the `master-gain` at `address` is set to, as a number.
fn gain_level(harness: &Harness<'_, Editor>, address: &str) -> Option<f64> {
    literal_at(harness, address, "level").and_then(|v| v.as_f64())
}

/// Drag the fader `label` from its middle up a quarter of its height, and let go.
fn raise(harness: &mut Harness<'_, Editor>, label: &str) {
    let fader = harness.get_by_label(label).rect();
    let to = fader.center() - egui::vec2(0.0, fader.height() / 4.0);
    drag(harness, fader.center(), to);
}

#[test]
fn every_audio_output_shows_a_master_fader_and_a_control_output_none() {
    let scratch = Scratch::new("ui_master_shown");
    let config = TempConfig::new();
    let outputs = [("out", "/osc.audio"), ("out2", "/osc.audio")];
    let top = amplified(&scratch, "amp", &outputs, &[]);
    let bytes = std::fs::read_to_string(&top).expect("the instrument");
    let mut shown = harness(editor_with_library(&top, &config));
    shown.run_steps(4);
    for label in ["Master out", "Master out2", "Link master faders"] {
        assert!(shown.query_by_label(label).is_some(), "{label}");
    }
    assert!(shown.query_by_label("Master ctl").is_none());
    let session = shown.state().session.as_ref().expect("a session");
    assert!(session.undo().next(session::Direction::Undo).is_none());
    assert_eq!(
        std::fs::read_to_string(&top).expect("the instrument"),
        bytes,
        "opening writes nothing"
    );
    shown.state_mut().engine.shutdown();

    let quiet = amplified(&scratch, "quiet", &[], &[]);
    let mut none = harness(editor_with_library(&quiet, &config));
    none.run_steps(4);
    assert!(none.query_by_label("Master ctl").is_none());
    assert!(none.query_by_label("Link master faders").is_none());
    none.state_mut().engine.shutdown();
}

#[test]
fn the_first_master_fader_move_splices_a_master_gain_and_one_undo_takes_it_out() {
    let scratch = Scratch::new("ui_master_splice");
    let config = TempConfig::new();
    let top = amplified(&scratch, "amp", &[("out", "/osc.audio")], &[]);
    let mut harness = harness(editor_with_library(&top, &config));
    harness.run_steps(4);
    let before = top_hash(&harness);

    raise(&mut harness, "Master out");
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_eq!(feeding_output(&harness, "out"), "/master_out.audio");
    let master = read_top(&harness);
    let node = (master.nodes.iter()).find(|n| n.address == "/master_out");
    assert_eq!(node.map(|n| n.type_name.as_str()), Some("subpatch"));
    let level = gain_level(&harness, "/master_out");
    assert!(level.is_some_and(|l| l > 1.0), "{level:?}");
    assert!(
        (harness.state().master.sent.iter()).any(|a| a == "/master_out/level/in"),
        "moves after the splice go live: {:?}",
        harness.state().master.sent
    );

    assert_eq!(
        read_top(&harness).resources.len(),
        1,
        "the patch is named once"
    );

    undo(&mut harness, "Undo");
    assert_eq!(
        top_hash(&harness),
        before,
        "one undo takes the whole hold back"
    );
    assert_eq!(feeding_output(&harness, "out"), "/osc.audio");
    let session = harness.state().session.as_ref().expect("a session");
    assert!(session.undo().next(session::Direction::Undo).is_none());
    harness.state_mut().engine.shutdown();
}

#[test]
fn linked_master_faders_snap_to_the_one_moved() {
    let scratch = Scratch::new("ui_master_link");
    let config = TempConfig::new();
    let outputs = [("out", "/osc.audio"), ("out2", "/osc.audio")];
    let top = amplified(&scratch, "amp", &outputs, &[]);
    let mut harness = harness(editor_with_library(&top, &config));
    harness.run_steps(4);
    raise(&mut harness, "Master out2");
    let apart = gain_level(&harness, "/master_out2");
    assert!(apart.is_some_and(|l| l > 1.0), "{apart:?}");
    assert_eq!(feeding_output(&harness, "out"), "/osc.audio", "unlinked");

    harness.get_by_label("Link master faders").click();
    harness.run_steps(2);
    let before = top_hash(&harness);
    let fader = harness.get_by_label("Master out").rect();
    let to = fader.center() + egui::vec2(0.0, fader.height() / 4.0);
    drag(&mut harness, fader.center(), to);
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let (out, out2) = (
        gain_level(&harness, "/master_out"),
        gain_level(&harness, "/master_out2"),
    );
    assert!(out.is_some_and(|l| l < 1.0), "{out:?}");
    assert_eq!(out, out2, "both snap to the value moved to");
    assert_eq!(feeding_output(&harness, "out"), "/master_out.audio");

    undo(&mut harness, "Undo");
    assert_eq!(
        top_hash(&harness),
        before,
        "one undo takes the linked hold back"
    );
    assert_eq!(feeding_output(&harness, "out"), "/osc.audio");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_reopened_master_gain_binds_its_fader_without_a_second_splice() {
    let scratch = Scratch::new("ui_master_rebind");
    let config = TempConfig::new();
    let gain = json!({
        "type": "subpatch",
        "address": "/master_out",
        "patch": "master-gain",
        "inputs": {"audio": {"from": "/osc.audio"}, "level": 0.5}
    });
    let top = amplified(&scratch, "amp", &[("out", "/master_out.audio")], &[gain]);
    let mut harness = harness(editor_with_library(&top, &config));
    harness.run_steps(4);
    assert!(
        harness.query_by_label("-6.0 dB").is_some(),
        "the fader shows the level the document holds"
    );

    raise(&mut harness, "Master out");
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    let read = read_top(&harness);
    let subpatches = (read.nodes.iter()).filter(|n| n.type_name == "subpatch");
    assert_eq!(subpatches.count(), 1, "{:?}", read.nodes);
    assert_eq!(feeding_output(&harness, "out"), "/master_out.audio");
    let level = gain_level(&harness, "/master_out");
    assert!(level.is_some_and(|l| l > 0.5), "{level:?}");
    harness.state_mut().engine.shutdown();
}

#[test]
fn a_mixers_master_fader_is_its_master_input_and_splices_nothing() {
    let scratch = Scratch::new("ui_master_mixer");
    let config = TempConfig::new();
    let top = mixer(&scratch, 1);
    let mut harness = harness(editor_with_library(&top, &config));
    harness.run_steps(4);
    let nodes = read_top(&harness).nodes.len();
    assert!(harness.query_by_label("Link master faders").is_none());

    let fader = harness.get_by_label("Master gain").rect();
    let to = fader.center() - egui::vec2(0.0, fader.height() / 4.0);
    hold(&mut harness, fader.center(), to);
    let before = top_hash(&harness);
    assert!(
        (harness.state().master.sent.iter()).any(|a| a == "/master/in"),
        "{:?}",
        harness.state().master.sent
    );
    harness.drop_at(to);
    harness.run_steps(4);
    let session = harness.state().session.as_ref().expect("a session");
    assert_eq!(session.feedback(), None);
    assert_ne!(top_hash(&harness), before, "letting go writes");
    let read = read_top(&harness);
    assert_eq!(read.nodes.len(), nodes, "nothing is spliced into a mixer");
    let master = (read.inputs.iter()).find(|pipe| pipe.port.name == "master");
    let value = master.and_then(|pipe| pipe.port.default.as_ref()?.as_f64());
    assert!(value.is_some_and(|v| v > 1.0), "{value:?}");
    assert!(harness.state().mixer.shown(), "still a mixer");
    harness.state_mut().engine.shutdown();
}
