#include "reuben_stream.h"

#include <godot_cpp/classes/audio_server.hpp>
#include <godot_cpp/classes/dir_access.hpp>
#include <godot_cpp/classes/os.hpp>
#include <godot_cpp/classes/project_settings.hpp>
#include <godot_cpp/core/class_db.hpp>

#include "host_files.h"
#include "reuben_stream_playback.h"
#include "worker.h"

using namespace godot;

static String instruments_dir() {
	return ProjectSettings::get_singleton()->get_setting("reuben/instruments_dir", "res://reuben");
}

static void find_instruments(const String &p_dir, const String &p_within, PackedStringArray &r_found) {
	for (const String &name : DirAccess::get_files_at(p_dir)) {
		// The list is joined with commas.
		if (name.get_extension() == "json" && !name.contains(",")) {
			r_found.push_back(p_within.path_join(name));
		}
	}
	for (const String &name : DirAccess::get_directories_at(p_dir)) {
		find_instruments(p_dir.path_join(name), p_within.path_join(name), r_found);
	}
}

void ReubenStream::_bind_methods() {
	ClassDB::bind_method(D_METHOD("set_instrument", "instrument"), &ReubenStream::set_instrument);
	ClassDB::bind_method(D_METHOD("get_instrument"), &ReubenStream::get_instrument);
	ADD_PROPERTY(PropertyInfo(Variant::STRING, "instrument"), "set_instrument", "get_instrument");
#ifdef DEBUG_ENABLED
	ClassDB::bind_static_method("ReubenStream", D_METHOD("_instances"), &ReubenStream::_instances);
	ClassDB::bind_static_method("ReubenStream", D_METHOD("_build_first", "first"), &ReubenStream::_build_first);
#endif
}

void ReubenStream::_validate_property(PropertyInfo &p_property) const {
	if (p_property.name == StringName("instrument") && DirAccess::dir_exists_absolute(instruments_dir())) {
		PackedStringArray found;
		find_instruments(instruments_dir(), "", found);
		found.sort();
		p_property.hint = PROPERTY_HINT_ENUM_SUGGESTION;
		p_property.hint_string = String(",").join(found);
	}
}

void ReubenStream::set_instrument(const String &p_instrument) {
	if (instrument == p_instrument) {
		return;
	}
	instrument = p_instrument;
	const std::shared_ptr<Interface> before = interface;
	interface = std::make_shared<Interface>();
	interface->follow(*before);
	emit_signal("parameter_list_changed");
	emit_changed();
}

#ifdef DEBUG_ENABLED
static bool build_first = false;

int ReubenStream::_instances() {
	return Instance::alive;
}

void ReubenStream::_build_first(bool p_first) {
	build_first = p_first;
}
#endif

Ref<AudioStreamPlayback> ReubenStream::_instantiate_playback() const {
	auto instance = std::make_shared<Instance>();
	instance->source = instrument.utf8().get_data();
	instance->instruments_dir = instruments_dir().utf8().get_data();
	instance->watch = OS::get_singleton()->has_feature("editor") &&
			static_cast<bool>(ProjectSettings::get_singleton()->get_setting("reuben/hot_reload", true));
	instance->interface = interface;
	instance->stream_id = get_instance_id();
	instance->rate = AudioServer::get_singleton()->get_mix_rate();
	Ref<ReubenStreamPlayback> playback;
	playback.instantiate();
	playback->play(instance);
#ifdef DEBUG_ENABLED
	while (build_first && instance->is_building()) {
		OS::get_singleton()->delay_msec(1);
	}
#endif
	return playback;
}

TypedArray<Dictionary> ReubenStream::_get_parameter_list() const {
	TypedArray<Dictionary> list;
	if (!interface->list(list) && !instrument.is_empty()) {
		const CharString folder = instruments_dir().utf8();
		ReubenConfig config = {};
		config.files = host_files();
		config.instruments_dir = folder.get_data();
		config.library_dir = LIBRARY_DIR;
		config.sample_rate = AudioServer::get_singleton()->get_mix_rate();
		char *json = nullptr;
		// Playing it says why, if it does not load.
		reuben_describe(&config, instrument.utf8().get_data(), &json, nullptr);
		interface->update(json);
		reuben_string_free(json);
		interface->list(list);
	}
	return list;
}
