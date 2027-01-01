#include <godot_cpp/classes/project_settings.hpp>
#include <godot_cpp/core/class_db.hpp>
#include <godot_cpp/godot.hpp>

#include "relay.h"
#include "reuben_stream.h"
#include "reuben_stream_playback.h"
#include "worker.h"

using namespace godot;

static void add_setting(const String &p_name, const Variant &p_initial, PropertyHint p_hint = PROPERTY_HINT_NONE) {
	ProjectSettings *settings = ProjectSettings::get_singleton();
	if (!settings->has_setting(p_name)) {
		settings->set_setting(p_name, p_initial);
	}
	settings->set_initial_value(p_name, p_initial);
	settings->set_as_basic(p_name, true);
	Dictionary info;
	info["name"] = p_name;
	info["type"] = p_initial.get_type();
	info["hint"] = p_hint;
	settings->add_property_info(info);
}

static void initialize(ModuleInitializationLevel p_level) {
	if (p_level != MODULE_INITIALIZATION_LEVEL_SCENE) {
		return;
	}
	ERR_FAIL_COND_MSG(reuben_abi_version() != REUBEN_ABI_VERSION, "reuben: this library was linked with another version of reuben.");
	add_setting("reuben/instruments_dir", "res://reuben", PROPERTY_HINT_DIR);
	add_setting("reuben/hot_reload", true);
	GDREGISTER_INTERNAL_CLASS(Relay);
	GDREGISTER_CLASS(ReubenStream);
	GDREGISTER_CLASS(ReubenStreamPlayback);
	Relay::start();
}

static void uninitialize(ModuleInitializationLevel p_level) {
	if (p_level == MODULE_INITIALIZATION_LEVEL_SCENE) {
		worker::finish();
		Relay::finish();
	}
}

extern "C" GDExtensionBool GDE_EXPORT reuben_init(GDExtensionInterfaceGetProcAddress p_get_proc_address,
		GDExtensionClassLibraryPtr p_library, GDExtensionInitialization *r_initialization) {
	GDExtensionBinding::InitObject init(p_get_proc_address, p_library, r_initialization);
	init.register_initializer(initialize);
	init.register_terminator(uninitialize);
	init.set_minimum_library_initialization_level(MODULE_INITIALIZATION_LEVEL_SCENE);
	return init.init();
}
