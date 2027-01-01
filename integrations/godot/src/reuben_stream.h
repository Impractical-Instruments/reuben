#pragma once

#include <memory>

#include <godot_cpp/classes/audio_stream.hpp>
#include <godot_cpp/classes/audio_stream_playback.hpp>

#include "interface.h"

// A reuben instrument as an audio stream. Each `play()` starts a fresh one.
class ReubenStream : public godot::AudioStream {
	GDCLASS(ReubenStream, godot::AudioStream)

	godot::String instrument;
	std::shared_ptr<Interface> interface = std::make_shared<Interface>();

protected:
	static void _bind_methods();
	void _validate_property(godot::PropertyInfo &p_property) const;

public:
	void set_instrument(const godot::String &p_instrument);
	godot::String get_instrument() const { return instrument; }

	godot::Ref<godot::AudioStreamPlayback> _instantiate_playback() const override;
	godot::String _get_stream_name() const override { return instrument; }
	double _get_length() const override { return 0.0; }
	bool _is_monophonic() const override { return false; }
	godot::TypedArray<godot::Dictionary> _get_parameter_list() const override;

#ifdef DEBUG_ENABLED
	// For the tests: how many instruments there are.
	static int _instances();
	// Whether a playback is built before Godot gives it the player's parameters, as happens when the
	// worker is quick.
	static void _build_first(bool p_first);
#endif
};
