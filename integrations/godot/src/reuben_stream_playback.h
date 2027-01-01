#pragma once

#include <atomic>
#include <memory>

#include <godot_cpp/classes/audio_frame.hpp>
#include <godot_cpp/classes/audio_stream_playback.hpp>

#include "instance.h"

// One instrument playing. It is silent until the worker has built it.
class ReubenStreamPlayback : public godot::AudioStreamPlayback {
	GDCLASS(ReubenStreamPlayback, godot::AudioStreamPlayback)

	std::shared_ptr<Instance> instance;
	std::atomic<bool> playing{ false };
	// In seconds.
	std::atomic<double> position{ 0.0 };

protected:
	static void _bind_methods();

public:
	~ReubenStreamPlayback() override;

	void play(std::shared_ptr<Instance> p_instance);

	bool send(const godot::String &p_address, const godot::Variant &p_value);
	bool is_ready() const;
	godot::Dictionary get_stats() const;

	void _start(double) override;
	void _stop() override { playing = false; }
	bool _is_playing() const override { return playing; }
	int32_t _get_loop_count() const override { return 0; }
	double _get_playback_position() const override { return position; }
	void _seek(double) override {}
	void _set_parameter(const godot::StringName &p_name, const godot::Variant &p_value) override;
	int32_t _mix(godot::AudioFrame *p_buffer, float p_rate_scale, int32_t p_frames) override;

#ifdef DEBUG_ENABLED
	// For the tests: as if the device's rate had changed.
	void _rebuild_at(double p_rate);
	double _built_at() const;
#endif
};
