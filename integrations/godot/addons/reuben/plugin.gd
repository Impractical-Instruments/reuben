@tool
extends EditorPlugin

const ExportPlugin := preload("export_plugin.gd")

var exporter := ExportPlugin.new()


func _enter_tree() -> void:
	add_export_plugin(exporter)
	prepare_folder()
	ProjectSettings.settings_changed.connect(prepare_folder)


func _exit_tree() -> void:
	ProjectSettings.settings_changed.disconnect(prepare_folder)
	remove_export_plugin(exporter)


func prepare_folder() -> void:
	var folder: String = ProjectSettings.get_setting("reuben/instruments_dir", "res://reuben")
	# One at the top would hide the whole project.
	if folder.trim_suffix("/") == "res:/" or folder.is_empty():
		push_warning("reuben: `reuben/instruments_dir` must be a folder within the project.")
		return
	if not DirAccess.dir_exists_absolute(folder):
		DirAccess.make_dir_recursive_absolute(folder)
	# Keeps Godot from importing the samples, and from reading the instruments as its own JSON.
	var ignore := folder.path_join(".gdignore")
	if not FileAccess.file_exists(ignore):
		FileAccess.open(ignore, FileAccess.WRITE)
