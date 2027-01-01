## Quits with an instrument still playing, and enough in the tree that taking it down outlasts a mix:
## Godot then frees the playback after the extension is shut down. test.sh checks the exit code.
extends SceneTree


func _init() -> void:
	run.call_deferred()


func run() -> void:
	ProjectSettings.set_setting("reuben/instruments_dir", "user://instruments")
	# The last child is freed first, and the rest then take their time.
	for i in 20000:
		root.add_child(Label.new())
	var playing := AudioStreamPlayer.new()
	playing.stream = ReubenStream.new()
	playing.stream.instrument = "groovebox.json"
	root.add_child(playing)
	playing.play()
	while not playing.get_stream_playback().is_ready():
		await process_frame
	await create_timer(0.1).timeout
	quit()
