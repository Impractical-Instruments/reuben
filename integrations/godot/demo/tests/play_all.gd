## Plays every instrument at the top of the instruments folder, which must be as many as the argument
## says: `test.sh` runs it on an exported pack, away from the project.
extends SceneTree

const Log := preload("log.gd")

var logged := Log.new()


func _init() -> void:
	run.call_deferred()


func run() -> void:
	OS.add_logger(logged)
	var failures: PackedStringArray = []
	var names := DirAccess.get_files_at("res://reuben")
	names = Array(names).filter(func(name: String) -> bool: return name.ends_with(".json"))
	if names.size() != int(OS.get_cmdline_user_args()[0]):
		failures.append("found %s" % [names])
	for name in names:
		var stream := ReubenStream.new()
		stream.instrument = name
		var playback: ReubenStreamPlayback = stream.instantiate_playback()
		playback.start()
		var most := 0.0
		for i in 1000:
			if playback.is_ready():
				break
			await create_timer(0.01).timeout
		for i in 200:
			for frame in playback.mix_audio(1.0, 512):
				most = maxf(most, absf(frame.x))
		if most < 0.01:
			failures.append("%s is silent" % name)
		print("%s peaks at %f" % [name, most])
	await create_timer(0.3).timeout
	# A sample or a nested document that was not packed is a warning.
	failures.append_array(logged.take())
	for failure in failures:
		printerr("play_all: ", failure)
	OS.remove_logger(logged)
	quit(1 if failures else 0)
