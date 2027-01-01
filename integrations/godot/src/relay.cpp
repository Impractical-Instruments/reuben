#include "relay.h"

#include <godot_cpp/core/class_db.hpp>
#include <godot_cpp/variant/utility_functions.hpp>
#include <reuben.h>

using namespace godot;

Relay *Relay::singleton = nullptr;

void Relay::_bind_methods() {
	ClassDB::bind_method(D_METHOD("_report", "kind", "message"), &Relay::_report);
	ClassDB::bind_method(D_METHOD("_parameters_changed", "stream"), &Relay::_parameters_changed);
}

void Relay::start() {
	singleton = memnew(Relay);
}

void Relay::finish() {
	memdelete(singleton);
	singleton = nullptr;
}

void Relay::report(uint8_t p_kind, const std::string &p_message) {
	singleton->call_deferred("_report", p_kind, String::utf8(p_message.c_str()));
}

void Relay::parameters_changed(uint64_t p_stream) {
	singleton->call_deferred("_parameters_changed", p_stream);
}

void Relay::log(int p_kind, const String &p_message) {
	switch (p_kind) {
		case REUBEN_EVENT_RELOADED:
			UtilityFunctions::print(p_message);
			break;
		case REUBEN_EVENT_WARNING:
			UtilityFunctions::push_warning(p_message);
			break;
		default:
			UtilityFunctions::push_error(p_message);
			break;
	}
}

void Relay::_parameters_changed(uint64_t p_stream) {
	// Streams are made and freed on this thread, so it is not freed in between.
	Object *stream = ObjectDB::get_instance(p_stream);
	if (stream != nullptr) {
		stream->emit_signal("parameter_list_changed");
	}
}
