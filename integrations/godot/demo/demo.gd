## Three instruments to play by hand: README.md says what to try.
extends VBoxContainer

var low_pass := AudioEffectLowPassFilter.new()


func _ready() -> void:
	low_pass.cutoff_hz = 400.0
	AudioServer.add_bus_effect(0, low_pass, 0)
	AudioServer.set_bus_effect_enabled(0, 0, false)

	add_row($Groovebox, "drive", 1.0, 30.0, 0.1)
	add_row($Cloud, "pitch", -24.0, 24.0, 0.1)
	add_row($Melody, "key", 48.0, 72.0, 1.0)

	var pattern := LineEdit.new()
	pattern.name = "Pattern"
	pattern.text = "0 2 4 <7 5>"
	pattern.text_submitted.connect(send_pattern)
	add_labelled("Melody's pattern (Enter sends it while it plays)", pattern)

	var effect := CheckButton.new()
	effect.name = "LowPass"
	effect.text = "Low-pass filter on the Master bus"
	effect.toggled.connect(func(on: bool) -> void: AudioServer.set_bus_effect_enabled(0, 0, on))
	add_child(effect)


func _exit_tree() -> void:
	for i in AudioServer.get_bus_effect_count(0):
		if AudioServer.get_bus_effect(0, i) == low_pass:
			AudioServer.remove_bus_effect(0, i)
			return


func add_row(player: AudioStreamPlayer, parameter: String, low: float, high: float, step: float) -> void:
	var row := HBoxContainer.new()
	row.name = player.name + "Row"
	row.add_theme_constant_override("separation", 16)
	add_child(row)

	var title := Label.new()
	title.text = player.name
	title.custom_minimum_size.x = 110.0
	row.add_child(title)

	var play := CheckButton.new()
	play.name = "Play"
	play.text = "Play"
	row.add_child(play)
	var pause := CheckButton.new()
	pause.name = "Pause"
	pause.text = "Pause"
	pause.toggled.connect(func(on: bool) -> void: player.stream_paused = on)
	row.add_child(pause)
	play.toggled.connect(func(on: bool) -> void:
		pause.button_pressed = false
		if on:
			player.play()
		else:
			player.stop())

	var property := "parameters/" + parameter
	var value := Label.new()
	value.custom_minimum_size.x = 110.0
	var slider := HSlider.new()
	slider.name = "Slider"
	slider.min_value = low
	slider.max_value = high
	slider.step = step
	slider.size_flags_horizontal = SIZE_EXPAND_FILL
	slider.size_flags_vertical = SIZE_SHRINK_CENTER
	slider.value_changed.connect(func(to: float) -> void:
		player.set(property, to)
		value.text = "%s %s" % [parameter, to])
	slider.value = player.get(property)
	value.text = "%s %s" % [parameter, slider.value]
	row.add_child(value)
	row.add_child(slider)


func add_labelled(text: String, control: Control) -> void:
	var label := Label.new()
	label.text = text
	add_child(label)
	add_child(control)


func send_pattern(pattern: String) -> void:
	if $Melody.playing:
		($Melody.get_stream_playback() as ReubenStreamPlayback).send("/pattern/in", pattern)
