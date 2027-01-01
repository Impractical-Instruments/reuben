#pragma once

#include <string>

#include <godot_cpp/classes/object.hpp>

// Carries what the worker has to say to the main thread, where Godot logs it and emits its signals.
// It outlives the worker, which a stream or a playback may not.
class Relay : public godot::Object {
	GDCLASS(Relay, godot::Object)

	static Relay *singleton;

	void _report(int p_kind, const godot::String &p_message) { log(p_kind, p_message); }
	void _reloaded(uint64_t p_playback, bool p_ok, const godot::String &p_message);
	void _parameters_changed(uint64_t p_stream);

protected:
	static void _bind_methods();

public:
	static void start();
	static void finish();

	// At once, on the calling thread: for what a script just did, whose line Godot then names.
	static void log(int p_kind, const godot::String &p_message);
	// Any thread but the audio thread.
	static void report(uint8_t p_kind, const std::string &p_message);
	static void reloaded(uint64_t p_playback, bool p_ok, const std::string &p_message);
	static void parameters_changed(uint64_t p_stream);
};
