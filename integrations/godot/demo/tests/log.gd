## What was logged. Called from any thread.
extends Logger

var lock := Mutex.new()
var lines: PackedStringArray = []


func _log_error(_function: String, _file: String, _line: int, code: String, rationale: String,
		_editor: bool, _type: int, _traces: Array[ScriptBacktrace]) -> void:
	lock.lock()
	lines.append(rationale if rationale else code)
	lock.unlock()


func _log_message(_message: String, _error: bool) -> void:
	pass


func take() -> PackedStringArray:
	lock.lock()
	var taken := lines
	lines = []
	lock.unlock()
	return taken
