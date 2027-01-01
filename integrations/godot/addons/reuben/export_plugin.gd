## Packs the instruments folder and the addon's library whole, as they are: an instrument can be
## chosen while the game runs, and Godot itself packs nothing from a folder it does not import.
@tool
extends EditorExportPlugin

const LIBRARY := "res://addons/reuben/library"
const KINDS: PackedStringArray = ["json", "wav", "mid"]

var packed := {}


## The instruments folder, or nothing if the setting names the whole project.
static func instruments_folder() -> String:
	var folder: String = ProjectSettings.get_setting("reuben/instruments_dir", "res://reuben")
	return "" if folder.trim_suffix("/") == "res:/" else folder


func _get_name() -> String:
	return "reuben"


func _export_begin(_features: PackedStringArray, _debug: bool, _path: String, _flags: int) -> void:
	packed.clear()
	var folder := instruments_folder()
	if folder.is_empty():
		report("`reuben/instruments_dir` must be a folder within the project.")
	else:
		pack(folder)
	if DirAccess.dir_exists_absolute(LIBRARY):
		pack(LIBRARY)
	else:
		report("%s is missing: run the addon's `build.sh`." % LIBRARY)


func pack(folder: String) -> void:
	for name in DirAccess.get_files_at(folder):
		var path := folder.path_join(name)
		if name.get_extension().to_lower() not in KINDS or path in packed:
			continue
		packed[path] = true
		var bytes := FileAccess.get_file_as_bytes(path)
		if FileAccess.get_open_error() != OK:
			report("Cannot read %s." % path)
			continue
		add_file(path, bytes, false)
	for name in DirAccess.get_directories_at(folder):
		pack(folder.path_join(name))


func report(message: String) -> void:
	get_export_platform().add_message(EditorExportPlatform.EXPORT_MESSAGE_ERROR, "reuben", message)
