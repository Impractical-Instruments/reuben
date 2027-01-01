## Every test, then exits: non-zero if one failed.
## `godot --headless --path integrations/godot/demo -s tests/run.gd [-- <test>]`
extends SceneTree

const DIR := "user://instruments"

const Log := preload("log.gd")

var logged := Log.new()
var capture := AudioEffectCapture.new()
var failures: PackedStringArray = []


func _init() -> void:
	# After the tree has started, or no player can play.
	run.call_deferred()


func run() -> void:
	OS.add_logger(logged)
	ProjectSettings.set_setting("reuben/instruments_dir", DIR)
	ProjectSettings.set_setting("reuben/hot_reload", false)
	copy(ProjectSettings.globalize_path("res://").path_join("../../../instruments"), DIR)
	capture.buffer_length = 2.0
	AudioServer.add_bus_effect(0, capture)
	var only := OS.get_cmdline_user_args()
	for method in get_method_list():
		var name: String = method.name
		if not name.begins_with("test_") or (only and name.trim_prefix("test_") not in only):
			continue
		var before := failures.size()
		logged.take()
		await call(name)
		for line in logged.take():
			failures.append("%s: unexpected log: %s" % [name, line])
		ReubenStream._build_first(false)
		ProjectSettings.set_setting("reuben/hot_reload", false)
		await quiet()
		print("%s %s" % ["ok    " if failures.size() == before else "FAILED", name.trim_prefix("test_")])
	for failure in failures:
		printerr(failure)
	OS.remove_logger(logged)
	AudioServer.remove_bus_effect(0, 0)
	quit(1 if failures else 0)


# Helpers

func check(ok: bool, what: String) -> void:
	if not ok:
		failures.append("%s: %s" % [get_stack()[1].function, what])


func copy(from: String, to: String) -> void:
	DirAccess.make_dir_recursive_absolute(to)
	for name in DirAccess.get_files_at(from):
		DirAccess.copy_absolute(from.path_join(name), to.path_join(name))
	for name in DirAccess.get_directories_at(from):
		copy(from.path_join(name), to.path_join(name))


## An instrument that plays the sum of its inputs, each `{name: default}`, held.
func write(path: String, inputs: Dictionary) -> void:
	var declared := {}
	var nodes := []
	var sum: Variant = 0
	for name: String in inputs:
		declared[name] = {"type": "f32_buffer", "default": inputs[name], "min": 0, "max": 1}
		nodes.append({"type": "add_f32_signal", "address": "/sum_" + name,
			"inputs": {"a": sum, "b": {"from": "/" + name}}})
		sum = {"from": "/sum_%s.out" % name}
	save(path, JSON.stringify({"format_version": 3, "instrument": "held", "nodes": nodes,
		"interface": {"inputs": declared, "outputs": {"out": sum}}}))


func save(path: String, text: String) -> void:
	FileAccess.open(DIR.path_join(path), FileAccess.WRITE).store_string(text)


func stream(instrument: String) -> ReubenStream:
	var made := ReubenStream.new()
	made.instrument = instrument
	return made


func player(of: ReubenStream) -> AudioStreamPlayer:
	var made := AudioStreamPlayer.new()
	made.stream = of
	root.add_child(made)
	return made


func wait(seconds: float) -> void:
	await create_timer(seconds).timeout


## Whether `done` came true within ten seconds.
func until(done: Callable) -> bool:
	for i in 1000:
		if done.call():
			return true
		await wait(0.01)
	return false


func ready(playing: Node) -> ReubenStreamPlayback:
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	check(await until(playback.is_ready), "was not ready in time")
	return playback


## The loudest sample the next `seconds` of the master bus hold.
func peak(seconds := 0.2) -> float:
	capture.clear_buffer()
	await wait(seconds)
	var most := 0.0
	for frame in capture.get_buffer(capture.get_frames_available()):
		most = maxf(most, maxf(absf(frame.x), absf(frame.y)))
	return most


func plays(level: float) -> bool:
	for i in 100:
		if is_equal_approx(await peak(0.05), level):
			return true
	return false


func stop(playing: Node) -> void:
	playing.stop()
	playing.queue_free()
	await wait(0.1)


## Waits for everything a test played to be gone.
func quiet() -> void:
	check(await until(func() -> bool: return ReubenStream._instances() == 0), "instances were left")


# Tests

func test_plays_non_silence() -> void:
	for name in ["groovebox.json", "granular-cloud.json"]:
		var playback: ReubenStreamPlayback = stream(name).instantiate_playback()
		playback.start()
		check(await until(playback.is_ready), "was not ready in time")
		var most := 0.0
		for i in 100:
			var frames := playback.mix_audio(1.0, 512)
			check(frames.size() == 512, "mixed %d frames" % frames.size())
			for frame in frames:
				most = maxf(most, absf(frame.x))
		check(most > 0.01, "%s is silent" % name)
		check(playback.get_playback_position() > 1.0, "the position does not advance")
		var stats := playback.get_stats()
		check(stats.load_avg > 0.0 and stats.load_peak >= stats.load_avg, str(stats))
		check(stats.dropped_messages == 0, str(stats))


func test_a_parameter_changes_the_output() -> void:
	write("held.json", {"level": 0.25})
	var playing := player(stream("held.json"))
	playing.play()
	check(await plays(0.25), "does not play its default")
	playing.set("parameters/level", 0.5)
	check(await plays(0.5), "does not play the value set")
	playing.set("parameters/level", 0.25)
	check(await plays(0.25), "does not go back to its default")
	await stop(playing)


func test_parameters_are_listed_with_range_and_default() -> void:
	var playing := player(stream("granular-cloud.json"))
	var listed := {}
	for property in playing.get_property_list():
		if property.name.begins_with("parameters/"):
			listed[property.name.trim_prefix("parameters/")] = property
	check(listed.size() == 9, "lists %s" % [listed.keys()])
	var size: Dictionary = listed.grain_size
	check(size.type == TYPE_FLOAT and size.hint == PROPERTY_HINT_RANGE, str(size))
	check(size.hint_string.begins_with("5.0,500.0,") and "suffix:ms" in size.hint_string, str(size))
	check(playing.get("parameters/grain_size") == 120.0, "the default is not 120")
	check("exp" in listed.tone.hint_string.split(","), str(listed.tone))
	var window: Dictionary = listed.window
	check(window.type == TYPE_INT and window.hint == PROPERTY_HINT_ENUM, str(window))
	check(window.hint_string == "Hann,Triangle,Tukey,Rect", str(window))
	check(playing.get("parameters/window") == 0, "the default is not Hann")
	playing.free()

	# Text, notes and audio inputs are no parameters.
	playing = player(stream("pattern-melody.json"))
	check(playing.get("parameters/key") == 60, "a whole number is not listed")
	check(playing.get("parameters/pattern") == null, "text is listed")
	playing.stream = stream("mic-space.json")
	for property in playing.get_property_list():
		check(not property.name.begins_with("parameters/"), "lists " + property.name)
	playing.free()


func test_a_value_of_the_wrong_type_warns_once() -> void:
	write("held.json", {"level": 0.25})
	var playing := player(stream("held.json"))
	playing.play()
	await ready(playing)
	for value in [Vector2.ONE, "loud", 1 << 40]:
		for i in 5:
			playing.set("parameters/level", value)
	await wait(0.1)
	var lines := logged.take()
	check(lines.size() == 1 and "level" in lines[0], str(lines))
	await stop(playing)


func test_a_choice_can_be_set() -> void:
	var playing := player(stream("granular-cloud.json"))
	playing.set("parameters/window", 2)
	playing.play()
	await ready(playing)
	playing.set("parameters/window", 1)
	await peak()
	check(logged.take().is_empty(), "a choice is refused")
	playing.set("parameters/window", 9)
	await wait(0.15)
	check("window" in "".join(logged.take()), "one that is not there is not refused")
	await stop(playing)


func test_a_value_set_before_ready_applies() -> void:
	write("held.json", {"level": 1.0, "other": 0.0})
	for early in [true, false]:
		var playing := player(stream("held.json"))
		capture.clear_buffer()
		if early:
			playing.set("parameters/level", 0.5)
		playing.play()
		if not early:
			playing.set("parameters/level", 0.5)
		var playback := playing.get_stream_playback() as ReubenStreamPlayback
		check(playback.send("/other/in", 0.125), "an early send is refused")
		await ready(playing)
		await wait(0.2)
		var most := 0.0
		for frame in capture.get_buffer(capture.get_frames_available()):
			most = maxf(most, frame.x)
		check(is_equal_approx(most, 0.625), "played %f" % most)
		await stop(playing)


func test_the_later_of_a_parameter_and_a_send_wins() -> void:
	write("held.json", {"level": 1.0})
	for send_last in [true, false]:
		var playing := player(stream("held.json"))
		playing.play()
		var playback := playing.get_stream_playback() as ReubenStreamPlayback
		if not send_last:
			playback.send("/level/in", 0.75)
		playing.set("parameters/level", 0.5)
		if send_last:
			playback.send("/level/in", 0.75)
		check(await plays(0.75 if send_last else 0.5), "the earlier one plays")
		await stop(playing)


func test_a_default_set_after_a_send_wins() -> void:
	write("held.json", {"level": 1.0})
	var playing := player(stream("held.json"))
	playing.play()
	(playing.get_stream_playback() as ReubenStreamPlayback).send("/level/in", 0.5)
	playing.set("parameters/level", 1.0)
	check(await plays(1.0), "the earlier send plays")
	await stop(playing)


func test_another_instrument_starts_at_its_own_defaults() -> void:
	write("first.json", {"level": 0.25, "only_here": 0.0, "set": 0.0})
	write("second.json", {"level": 0.75})
	var playing := player(stream("first.json"))
	playing.set("parameters/set", 0.125)
	playing.play()
	check(await plays(0.375), "does not play")
	playing.stop()
	(playing.stream as ReubenStream).instrument = "second.json"
	playing.play()
	check(await plays(0.75), "plays the default of the instrument before")
	playing.stop()
	# Nor does a stream of its own blame the game for what another one listed.
	playing.stream = stream("groovebox.json")
	playing.play()
	await ready(playing)
	await wait(0.15)
	await stop(playing)


## Each of these must hold however soon the worker is done.
func test_a_quick_build_changes_nothing() -> void:
	ReubenStream._build_first(true)
	await test_a_parameter_changes_the_output()
	await test_another_instrument_starts_at_its_own_defaults()
	await test_a_removed_parameter_warns_once()
	await test_a_default_set_after_a_send_wins()
	await test_a_default_set_after_play_replaces_a_kept_value()


func test_a_default_set_after_play_replaces_a_kept_value() -> void:
	write("first.json", {"level": 0.0})
	write("second.json", {"level": 0.5})
	for kept in [0.25, 0.75]:
		for now in [0.0, 0.5]:
			var playing := player(stream("first.json"))
			playing.set("parameters/level", kept)
			(playing.stream as ReubenStream).instrument = "second.json"
			playing.play()
			playing.set("parameters/level", now)
			if now == 0.0:
				await ready(playing)
				await wait(0.1)
				check(await peak() == 0.0, "a default of the instrument before is not taken as set")
			else:
				check(await plays(now), "the value kept plays")
			await stop(playing)


## These start to play a while after `play()`.
func test_a_default_set_on_a_positional_player_is_heard() -> void:
	write("first.json", {"level": 0.0})
	write("second.json", {"level": 0.5})
	var camera := Camera3D.new()
	root.add_child(camera)
	camera.make_current()
	for quick in [false, true]:
		ReubenStream._build_first(quick)
		for made: Node in [AudioStreamPlayer2D.new(), AudioStreamPlayer3D.new()]:
			for kept in [null, 0.25]:
				var playing := made.duplicate()
				playing.stream = stream("first.json")
				root.add_child(playing)
				if kept != null:
					playing.set("parameters/level", kept)
				playing.stream.instrument = "second.json"
				playing.play()
				playing.set("parameters/level", 0.0)
				var playback := await ready(playing)
				await wait(0.1)
				check(await peak() == 0.0, "%s, kept %s, quick %s: does not play the value set" % [made.get_class(), kept, quick])
				check(playback.send("/level/in", 0.5), "a send is refused")
				check(await until(func() -> bool: return capture.get_frames_available() > 0), "no audio")
				check(await peak() > 0.01, "%s is silent" % made.get_class())
				await stop(playing)
			made.free()
	camera.free()


func test_a_rebuild_warns_of_a_removed_parameter_once() -> void:
	write("edited.json", {"level": 0.25, "gone": 0.0})
	var playing := player(stream("edited.json"))
	playing.play()
	check(await plays(0.25), "does not play")
	playing.set("parameters/gone", 0.5)
	check(await plays(0.75), "does not play the value set")
	write("edited.json", {"level": 0.25})
	var playback := await ready(playing)
	for rate in [48000.0, 22050.0]:
		playback._rebuild_at(rate)
		check(await until(func() -> bool: return playback._built_at() == rate), "was not rebuilt")
	await wait(0.15)
	playing.play()
	await ready(playing)
	await wait(0.15)
	var gone := Array(logged.take()).filter(func(line: String) -> bool: return "gone" in line)
	check(gone.size() == 1 and "any more" in gone[0], str(gone))
	await stop(playing)


func test_a_rebuild_replays_no_note() -> void:
	var playing := player(stream("default.json"))
	playing.play()
	var playback := await ready(playing)
	var notes: String = JSON.parse_string(FileAccess.get_file_as_string(DIR.path_join("default.json"))).interface.inputs.keys()[0]
	check(playback.send("/%s/in" % notes, 69.0), "a note is refused")
	check(await peak() > 0.0, "the note is silent")
	check(playback.send("/%s/in" % notes, [69.0, 0.0]), "a note-off is refused")
	check(await until(func() -> bool: return capture.get_frames_available() > 0), "no audio")
	await wait(1.5)
	playback._rebuild_at(48000.0)
	check(await until(func() -> bool: return playback._built_at() == 48000.0), "was not rebuilt")
	await wait(0.1)
	check(await peak(0.4) < 0.001, "the note sounds again")
	logged.take()
	await stop(playing)


func test_a_playing_instrument_keeps_what_an_edit_removed() -> void:
	write("edited.json", {"level": 0.25, "gone": 0.0})
	var shared := stream("edited.json")
	var before := player(shared)
	before.play()
	check(await plays(0.25), "does not play")
	write("edited.json", {"level": 0.25})
	var after := player(shared)
	after.play()
	await ready(after)
	before.set("parameters/gone", 0.25)
	check(await plays(0.75), "an input it still has is refused")
	await stop(before)
	await stop(after)


func test_a_pattern_can_be_sent() -> void:
	var playing := player(stream("pattern-melody.json"))
	playing.play()
	var playback := await ready(playing)
	check(playback.send("/pattern/in", "0 2 4 <7 5>"), "a pattern is refused")
	check(playback.send("/pattern/in", &"0 2"), "a StringName is refused")
	check(playback.send("/pattern/in", ["0 4"]), "a pattern in an Array is refused")
	check(playback.send("/key/in", 62), "an int is refused")
	check(playback.send("/key/in", 62.0), "a float is refused")
	check(playback.send("/key/in", true), "a bool is refused")
	check(await peak(0.5) > 0.0, "is silent")
	await stop(playing)


func test_a_bad_address_returns_false() -> void:
	write("held.json", {"level": 0.25})
	var playing := player(stream("held.json"))
	playing.play()
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	# Refused at once or once it is built, whichever comes first.
	playback.send("/early", 1)
	await ready(playing)
	check(not playback.send("/nowhere", 1), "a bad address is accepted")
	check(not playback.send("/level/in", "loud"), "text is accepted for a number")
	check(not playback.send("/level/in", Vector2.ONE), "a vector is accepted")
	check(not playback.send("/level/in", [1, [2]]), "a nested Array is accepted")
	check(not playback.send("/level/in", 1 << 40), "a number past 32 bits is accepted")
	check(not playback.send("/level/in", NAN), "NaN is accepted")
	var lines := logged.take()
	check(lines.size() == 7, str(lines))
	for line in lines:
		check(line.begins_with("reuben: held.json: "), line)
		check("/early" in line or "/nowhere" in line or "/level/in" in line, line)
	await stop(playing)


func test_early_sends_have_a_limit() -> void:
	write("held.json", {"level": 0.25})
	var playing := player(stream("held.json"))
	playing.play()
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	# Nothing else runs on this thread meanwhile, but the build may finish: either limit is 256.
	var taken := 0
	for i in 10000:
		if not playback.send("/level/in", 0.5):
			break
		taken += 1
	check(taken >= 256 and taken < 10000, "took %d" % taken)
	check(logged.take().size() == 1, "the refusal was not logged")
	await ready(playing)
	await stop(playing)


func test_a_missing_instrument_is_silent_and_logged_once() -> void:
	var playing := player(stream("missing.json"))
	playing.set("parameters/level", 0.5)
	playing.play()
	await ready(playing)
	check(await peak(0.4) == 0.0, "is not silent")
	var lines := logged.take()
	check(lines.size() == 1 and "missing.json" in lines[0], str(lines))
	await stop(playing)


func test_no_instrument_is_silent_and_logged_once() -> void:
	ReubenStream._build_first(true)
	var playing := player(ReubenStream.new())
	playing.play()
	check(await peak(0.4) == 0.0, "is not silent")
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	check(not playback.is_ready(), "is ready")
	var lines := logged.take()
	check(lines.size() == 1 and "no instrument" in lines[0], str(lines))
	check(not playback.send("/level/in", 1), "takes a send")
	check(logged.take().size() == 1, "the refusal was not logged")
	await stop(playing)


func test_a_removed_parameter_warns_once() -> void:
	write("edited.json", {"kept": 0.25, "gone": 0.0, "untouched": 0.125})
	var playing := player(stream("edited.json"))
	playing.play()
	check(await plays(0.375), "does not play its defaults")
	playing.set("parameters/gone", 0.5)
	check(await plays(0.875), "does not play the value set")
	playing.stop()
	write("edited.json", {"kept": 0.5})
	for i in 3:
		playing.play()
		check(await plays(0.5), "play %d: the old default of `kept` replaced its new one" % i)
		playing.stop()
		await wait(0.1)
	var lines := logged.take()
	check(lines.size() == 1 and "gone" in lines[0], str(lines))
	playing.play()
	await ready(playing)
	for value in [0.75, 0.0]:
		playing.set("parameters/gone", value)
		await wait(0.1)
		check(logged.take().is_empty(), "warned again")

	# An input that is added reaches the player that is already there.
	playing.stop()
	write("edited.json", {"kept": 0.5, "added": 0.25})
	playing.play()
	check(await plays(0.75), "does not play the added input")
	check(playing.get("parameters/added") == 0.25, "the added input is not listed")
	playing.set("parameters/added", 0.125)
	check(await plays(0.625), "the added input cannot be set")
	await stop(playing)


func test_a_broken_save_keeps_the_parameters() -> void:
	write("edited.json", {"level": 0.25})
	var playing := player(stream("edited.json"))
	playing.set("parameters/level", 0.5)
	save("edited.json", "{")
	playing.play()
	await ready(playing)
	await wait(0.2)
	check(logged.take().size() == 1, "the reason was not logged once")
	check(playing.get("parameters/level") == 0.5, "the value is forgotten")
	# What the editor saves a scene from.
	var another := player(playing.stream)
	check(another.get("parameters/level") == 0.25, "the parameter is no longer listed")
	another.free()
	await stop(playing)


func test_a_new_mix_rate_rebuilds_and_keeps_the_values() -> void:
	write("held.json", {"level": 1.0})
	var playing := player(stream("held.json"))
	playing.set("parameters/level", 0.5)
	playing.play()
	check(await plays(0.5), "does not play the value set")
	var playback := await ready(playing)
	for rate in [48000.0, 22050.0]:
		playback._rebuild_at(rate)
		check(await until(func() -> bool: return playback._built_at() == rate), "was not rebuilt")
		check(await plays(0.5), "does not play the value again")
	var lines := logged.take()
	check(lines.size() == 2 and "48000" in lines[0], str(lines))
	check(playback.send("/level/in", [0.75, 0.25]), "a send is refused")
	playback._rebuild_at(44100.0)
	check(await until(func() -> bool: return playback._built_at() == 44100.0), "was not rebuilt")
	# What was mixed before it.
	await wait(0.15)
	check(await plays(0.75), "an older value came back")
	logged.take()
	playing.set("parameters/level", 0.25)
	check(await plays(0.25), "no longer takes a value")
	await stop(playing)


func test_pause_holds_and_resume_gets_the_newest_value() -> void:
	write("held.json", {"level": 1.0})
	var playing := player(stream("held.json"))
	playing.play()
	check(await plays(1.0), "does not play")
	var playback := await ready(playing)
	playing.stream_paused = true
	await wait(0.2)
	var at := playback.get_playback_position()
	for i in 1000:
		playing.set("parameters/level", i / 2000.0)
	check(await peak() == 0.0, "plays while paused")
	check(playback.get_playback_position() == at, "advances while paused")
	playing.set("parameters/level", 0.5)
	playing.stream_paused = false
	check(await plays(0.5), "does not resume at the newest value")
	await stop(playing)


func test_a_bus_effect_changes_it() -> void:
	write("held.json", {"level": 0.5})
	var playing := player(stream("held.json"))
	playing.play()
	check(await plays(0.5), "does not play")
	var half := AudioEffectAmplify.new()
	half.volume_linear = 0.5
	AudioServer.add_bus_effect(0, half, 0)
	check(await plays(0.25), "the effect is not heard")
	AudioServer.remove_bus_effect(0, 0)
	await stop(playing)


## Plays `of` with saves followed, and lists what its playback emits in `reloads`.
func followed(of: ReubenStream, reloads: Array) -> AudioStreamPlayer:
	ProjectSettings.set_setting("reuben/hot_reload", true)
	var playing := player(of)
	playing.play()
	var playback := await ready(playing)
	playback.reloaded.connect(func(ok: bool, message: String) -> void:
		check(OS.get_thread_caller_id() == OS.get_main_thread_id(), "emitted on another thread")
		reloads.append([ok, message]))
	return playing


func test_a_missing_sample_is_logged_once_while_it_is_followed() -> void:
	save("saved.json", FileAccess.get_file_as_string("res://tests/own.json"))
	var playing := await followed(stream("saved.json"), [])
	await wait(0.6)
	var lines := logged.take()
	check(lines.size() == 1 and "hit.WAV" in lines[0], str(lines))
	await stop(playing)


func test_a_save_is_followed() -> void:
	write("saved.json", {"level": 0.25})
	var reloads := []
	var playing := await followed(stream("saved.json"), reloads)
	check(await plays(0.25), "does not play")
	write("saved.json", {"level": 0.5})
	var from := Time.get_ticks_msec()
	check(await until(func() -> bool: return reloads.size() > 0), "nothing was emitted")
	check(Time.get_ticks_msec() - from < 2000, "took %d ms" % (Time.get_ticks_msec() - from))
	check(await plays(0.5), "does not play the edit")
	check(reloads == [[true, "saved.json reloaded"]], str(reloads))

	# One that does not load changes nothing that is heard.
	save("saved.json", "{")
	check(await until(func() -> bool: return reloads.size() > 1), "nothing was emitted")
	check(not reloads[1][0] and reloads[1][1].begins_with("saved.json: "), str(reloads))
	check(await peak() == 0.5, "what played does not play on")
	await wait(0.5)
	check(reloads.size() == 2, str(reloads))
	var lines := logged.take()
	check(lines.size() == 1 and lines[0] == "reuben: " + reloads[1][1], str(lines))
	write("saved.json", {"level": 0.125})
	check(await plays(0.125), "does not play once mended")
	await stop(playing)


func test_a_save_is_not_followed_when_turned_off() -> void:
	write("saved.json", {"level": 0.25})
	var playing := player(stream("saved.json"))
	playing.play()
	check(await plays(0.25), "does not play")
	write("saved.json", {"level": 0.5})
	await wait(1.0)
	check(await peak() == 0.25, "follows it")
	await stop(playing)


func test_an_input_added_by_a_save_can_be_set() -> void:
	write("saved.json", {"level": 0.25})
	var reloads := []
	var shared := stream("saved.json")
	var playing := await followed(shared, reloads)
	var other := await followed(shared, [])
	var at_once := []
	# By then the other may not have reloaded.
	playing.get_stream_playback().reloaded.connect(func(_ok: bool, _message: String) -> void:
		at_once.append(playing.get("parameters/added"))
		playing.set("parameters/added", 0.125)
		other.set("parameters/added", 0.125))
	check(await plays(0.5), "do not both play")
	write("saved.json", {"level": 0.25, "added": 0.0})
	check(await until(func() -> bool: return reloads.size() > 0), "nothing was emitted")
	check(at_once == [0.0], "not listed by the time it is emitted: %s" % [at_once])
	check(await plays(0.75), "the added input cannot be set on both")

	# The second save waits for the paused one to take the first.
	other.stream_paused = true
	write("saved.json", {"level": 0.25, "added": 0.0, "then": 0.0})
	check(await until(func() -> bool: return reloads.size() > 1), "nothing was emitted")
	await wait(0.3)
	write("saved.json", {"level": 0.25, "added": 0.0, "then": 0.0, "last": 0.0})
	check(await until(func() -> bool: return reloads.size() > 2), "nothing was emitted")
	other.set("parameters/last", 0.0625)
	await wait(0.2)
	other.stream_paused = false
	check(await plays(0.8125), "the value set while it was paused is lost")
	await stop(other)
	await stop(playing)


## The editor saves a scene while an instrument in it plays.
func test_a_new_default_is_not_stored_as_the_old_one() -> void:
	write("saved.json", {"level": 0.25, "set": 0.0})
	var playing := await followed(stream("saved.json"), [])
	playing.set("parameters/set", 0.125)
	write("saved.json", {"level": 0.5, "set": 0.0})
	check(await plays(0.625), "does not play the edit")
	var scene := PackedScene.new()
	scene.pack(playing)
	var state := scene.get_state()
	var stored := []
	for i in state.get_node_property_count(0):
		stored.append(String(state.get_node_property_name(0, i)))
	check("parameters/set" in stored and "parameters/level" not in stored, str(stored))
	await stop(playing)


func test_an_input_removed_by_a_save_warns_once() -> void:
	write("saved.json", {"level": 0.25, "gone": 0.0})
	var reloads := []
	var playing := await followed(stream("saved.json"), reloads)
	playing.set("parameters/gone", 0.5)
	check(await plays(0.75), "does not play the value set")
	write("saved.json", {"level": 0.25})
	check(await plays(0.25), "does not play the edit")
	for value in [0.5, 0.25, 0.0]:
		playing.set("parameters/gone", value)
		await wait(0.1)
	var lines := logged.take()
	check(lines.size() == 1 and "gone" in lines[0], str(lines))
	await stop(playing)


func test_a_value_set_survives_a_save_unless_its_default_changed() -> void:
	write("saved.json", {"level": 0.25, "other": 0.0})
	var reloads := []
	var playing := await followed(stream("saved.json"), reloads)
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	playing.set("parameters/level", 0.5)
	check(await plays(0.5), "does not play the value set")
	write("saved.json", {"level": 0.25, "other": 0.125})
	check(await plays(0.625), "the value did not survive")
	write("saved.json", {"level": 0.75, "other": 0.125})
	check(await plays(0.875), "the new default is not played")
	# Nor does a rebuild bring the value back.
	playback._rebuild_at(48000.0)
	check(await until(func() -> bool: return playback._built_at() == 48000.0), "was not rebuilt")
	await wait(0.15)
	check(await peak() == 0.875, "the value came back")
	logged.take()
	playing.set("parameters/level", 0.5)
	check(await plays(0.625), "cannot be set again")
	playback._rebuild_at(44100.0)
	check(await until(func() -> bool: return playback._built_at() == 44100.0), "was not rebuilt")
	await wait(0.15)
	check(await plays(0.625), "the value set since is lost")
	logged.take()
	await stop(playing)


func test_a_broken_instrument_starts_once_saved_whole() -> void:
	save("saved.json", "{")
	var reloads := []
	var playing := await followed(stream("saved.json"), reloads)
	check(await peak(0.4) == 0.0, "is not silent")
	check(reloads.is_empty(), "failing to load is no reload: %s" % [reloads])
	check(logged.take().size() == 1, "the reason was not logged once")
	write("saved.json", {"level": 0.25})
	check(await plays(0.25), "does not start")
	check(reloads.size() == 1 and reloads[0][0], str(reloads))
	check(playing.get("parameters/level") == 0.25, "its input is not listed")
	playing.set("parameters/level", 0.5)
	check(await plays(0.5), "its input cannot be set")
	await stop(playing)


func test_a_save_while_paused_is_heard_on_resume() -> void:
	write("saved.json", {"level": 0.25})
	var reloads := []
	var playing := await followed(stream("saved.json"), reloads)
	check(await plays(0.25), "does not play")
	playing.stream_paused = true
	for level in [0.5, 0.75, 1.0]:
		write("saved.json", {"level": level})
		await wait(0.5)
	check(await peak() == 0.0, "plays while paused")
	playing.stream_paused = false
	check(await plays(1.0), "does not play the last save")
	await stop(playing)


func test_an_input_added_as_it_is_built_is_listed() -> void:
	var inputs := {"level": 0.25}
	for i in 100:
		inputs["in%d" % i] = 0.0
	for delay in 10:
		write("saved.json", inputs)
		ProjectSettings.set_setting("reuben/hot_reload", true)
		var playing := player(stream("saved.json"))
		playing.play()
		OS.delay_msec(delay)
		var edited := inputs.duplicate()
		edited["added"] = 0.25
		write("saved.json", edited)
		check(await plays(0.5), "%d ms: does not play the save" % delay)
		await wait(0.1)
		playing.set("parameters/added", 0.5)
		check(await plays(0.75), "%d ms: the added input cannot be set" % delay)
		await stop(playing)


func test_a_rebuild_keeps_the_newest_of_two_values() -> void:
	write("saved.json", {"level": 0.25, "back": 0.0})
	var shared := stream("saved.json")
	var reloads := []
	var ahead := await followed(shared, reloads)
	ahead.volume_linear = 0.0
	var playing := await followed(shared, [])
	playing.set("parameters/back", 0.5)
	check(await plays(0.75), "does not play the value set")
	write("saved.json", {"level": 0.25})
	check(await plays(0.25), "does not play the edit")
	# The first of these is in flight while it is paused, so the second, which it needs, waits.
	playing.stream_paused = true
	await wait(0.1)
	for edit: Dictionary in [{"level": 0.25, "other": 0.0}, {"level": 0.25, "back": 0.0}]:
		var before := reloads.size()
		write("saved.json", edit)
		check(await until(func() -> bool: return reloads.size() > before), "nothing was emitted")
		await wait(0.3)
	playing.set("parameters/back", 0.125)
	var playback := playing.get_stream_playback() as ReubenStreamPlayback
	playback._rebuild_at(48000.0)
	check(await until(func() -> bool: return playback._built_at() == 48000.0), "was not rebuilt")
	playing.stream_paused = false
	await wait(0.2)
	check(await plays(0.375), "an older value came back")
	logged.take()
	await stop(playing)
	await stop(ahead)


func test_an_input_only_a_later_player_has_is_refused_when_not_followed() -> void:
	write("saved.json", {"level": 0.25})
	var shared := stream("saved.json")
	var before := player(shared)
	before.play()
	await ready(before)
	write("saved.json", {"level": 0.25, "added": 0.0})
	var after := player(shared)
	after.play()
	await ready(after)
	await wait(0.1)
	before.set("parameters/added", 0.125)
	await wait(0.2)
	var lines := logged.take()
	check(lines.size() == 1 and "/added/in" in lines[0], str(lines))
	await stop(before)
	await stop(after)


func test_freeing_a_player_as_it_reloads() -> void:
	write("saved.json", {"level": 0.25})
	for i in 20:
		var playing := await followed(stream("saved.json"), [])
		var id := playing.get_instance_id()
		if i % 2 == 0:
			playing.get_stream_playback().reloaded.connect(func(_ok: bool, _message: String) -> void:
				instance_from_id(id).free())
		write("saved.json", {"level": 0.5 if i % 2 else 0.75})
		if i % 2 == 0:
			check(await until(func() -> bool: return not is_instance_id_valid(id)), "did not reload")
		else:
			await wait(0.15 + i * 0.01)
			playing.free()
		write("saved.json", {"level": 0.25})


func test_the_demo_works() -> void:
	ProjectSettings.set_setting("reuben/instruments_dir", "res://reuben")
	var demo: Control = load("res://demo.tscn").instantiate()
	root.add_child(demo)
	var score: AudioStreamPlayer = demo.get_node("Score")
	demo.get_node("Play").button_pressed = true
	await ready(score)
	check(await peak(1.0) > 0.01, "is silent")
	demo.get_node("Tension").value = 0.75
	check(score.get("parameters/tension") == 0.75, "the slider sets nothing")
	demo.get_node("Play").button_pressed = false
	check(not score.playing, "does not stop")
	demo.free()

	# The brightness, as how fast the sound moves for its level.
	var brightness: Array[float] = []
	for tension in [0.0, 1.0]:
		var playback: ReubenStreamPlayback = stream("tension.json").instantiate_playback()
		playback.start()
		check(await until(playback.is_ready), "was not ready in time")
		playback.send("/tension/in", tension)
		playback.mix_audio(1.0, 44100)
		var level := 0.0
		var change := 0.0
		var last := 0.0
		for frame in playback.mix_audio(1.0, 4 * 44100):
			check(absf(frame.x) < 1.0, "clips at tension %s" % tension)
			level += frame.x * frame.x
			change += (frame.x - last) ** 2
			last = frame.x
		brightness.append(sqrt(change / level))
	check(brightness[1] > 1.5 * brightness[0], "tension does not brighten it: %s" % [brightness])
	ProjectSettings.set_setting("reuben/instruments_dir", DIR)


func test_each_of_the_demo_s_mappings_is_heard() -> void:
	var text := FileAccess.get_file_as_string("res://reuben/tension.json")
	var heard := func(instrument: String) -> PackedVector2Array:
		save("mapped.json", instrument)
		var playback: ReubenStreamPlayback = stream("mapped.json").instantiate_playback()
		playback.start()
		check(await until(playback.is_ready), "was not ready in time")
		playback.send("/tension/in", 1.0)
		return playback.mix_audio(1.0, 3 * 44100)
	var whole: PackedVector2Array = await heard.call(text)
	check(whole == await heard.call(text), "does not sound the same twice")
	for name in ["/tension_key", "/tension_notes", "/tension_kicks", "/tension_cutoff"]:
		var edited: Dictionary = JSON.parse_string(text)
		edited.format_version = int(edited.format_version)
		for node: Dictionary in edited.nodes:
			if node.address == name:
				node.inputs.out_max = node.inputs.out_min
		check(whole != await heard.call(JSON.stringify(edited)), name + " changes nothing")


func test_two_players_are_two_instruments() -> void:
	write("held.json", {"level": 0.25})
	var shared := stream("held.json")
	var a := player(shared)
	var b := player(shared)
	a.play()
	b.play()
	check(await plays(0.5), "do not both play")
	a.set("parameters/level", 0.5)
	check(await plays(0.75), "one's value is the other's")
	await stop(a)
	check(await plays(0.25), "stopping one stops the other")
	await stop(b)


func test_the_instruments_folder_is_listed() -> void:
	DirAccess.make_dir_recursive_absolute(DIR.path_join("scores"))
	write("scores/first.json", {"level": 0.25})
	for property in stream("").get_property_list():
		if property.name == "instrument":
			var names: PackedStringArray = property.hint_string.split(",")
			check("groovebox.json" in names and "scores/first.json" in names, str(names))
			check("samples/testvox.wav" not in names, "lists a sample")
			return
	check(false, "there is no instrument property")


func test_play_stop_free_while_building() -> void:
	write("held.json", {"level": 1.0})
	var shared := stream("held.json")
	var heavy := stream("groovebox.json")
	var left: Array[AudioStreamPlayer] = []
	for round in 200:
		var playing := player(heavy if round % 21 == 0 else shared)
		playing.play()
		if round % 3 == 0:
			await process_frame
		match round % 4:
			0: playing.free()
			1:
				playing.stop()
				playing.play()
				playing.stop()
				left.append(playing)
			2:
				playing.stop()
				playing.free()
			3:
				playing.play()
				playing.play()
				left.append(playing)
	for playing in left:
		playing.stop()
	await quiet()
	await wait(0.1)
	check(await peak() == 0.0, "an old one still sounds")
	for playing in left:
		playing.free()
