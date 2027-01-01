## Packs the instruments folder and the addon's library whole, as they are: an instrument can be
## chosen while the game runs, and Godot itself packs nothing from a folder it does not import.
@tool
extends EditorExportPlugin

const LIBRARY := "res://addons/reuben/library"
const KINDS: PackedStringArray = ["json", "wav", "mid"]


func _get_name() -> String:
	return "reuben"


func _export_begin(_features: PackedStringArray, _debug: bool, _path: String, _flags: int) -> void:
	pack(ProjectSettings.get_setting("reuben/instruments_dir", "res://reuben"))
	pack(LIBRARY)


func pack(folder: String) -> void:
	for name in DirAccess.get_files_at(folder):
		if name.get_extension().to_lower() in KINDS:
			var path := folder.path_join(name)
			var bytes := FileAccess.get_file_as_bytes(path)
			if FileAccess.get_open_error() != OK:
				get_export_platform().add_message(
						EditorExportPlatform.EXPORT_MESSAGE_ERROR, "reuben", "Cannot read %s." % path)
				continue
			add_file(path, bytes, false)
	for name in DirAccess.get_directories_at(folder):
		pack(folder.path_join(name))
