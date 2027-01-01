#include "reuben_stream_playback.h"

#include <algorithm>

#include <godot_cpp/core/class_db.hpp>

#include "worker.h"

using namespace godot;

static_assert(sizeof(AudioFrame) == 2 * sizeof(float));

void ReubenStreamPlayback::_bind_methods() {
	ClassDB::bind_method(D_METHOD("send", "address", "value"), &ReubenStreamPlayback::send);
	ClassDB::bind_method(D_METHOD("is_ready"), &ReubenStreamPlayback::is_ready);
	ClassDB::bind_method(D_METHOD("get_stats"), &ReubenStreamPlayback::get_stats);
	ADD_SIGNAL(MethodInfo("reloaded", PropertyInfo(Variant::BOOL, "ok"), PropertyInfo(Variant::STRING, "message")));
#ifdef DEBUG_ENABLED
	ClassDB::bind_method(D_METHOD("_rebuild_at", "rate"), &ReubenStreamPlayback::_rebuild_at);
	ClassDB::bind_method(D_METHOD("_built_at"), &ReubenStreamPlayback::_built_at);
#endif
}

ReubenStreamPlayback::~ReubenStreamPlayback() {
	if (instance != nullptr) {
		worker::release(instance);
	}
}

void ReubenStreamPlayback::play(std::shared_ptr<Instance> p_instance) {
	instance = p_instance;
	instance->playback_id = get_instance_id();
	worker::build(p_instance);
}

bool ReubenStreamPlayback::send(const String &p_address, const Variant &p_value) {
	ERR_FAIL_NULL_V(instance, false);
	Array values;
	if (p_value.get_type() == Variant::ARRAY) {
		values = p_value;
	} else {
		values.push_back(p_value);
	}
	const std::string address = p_address.utf8().get_data();
	std::vector<Value> taken;
	for (int64_t i = 0; i < values.size(); i++) {
		Value value;
		if (!Value::from(values[i], value)) {
			instance->refuse(address, values[i]);
			return false;
		}
		taken.push_back(value);
	}
	return instance->send(address, taken);
}

bool ReubenStreamPlayback::is_ready() const {
	return instance != nullptr && instance->is_ready();
}

Dictionary ReubenStreamPlayback::get_stats() const {
	const ReubenStats stats = instance == nullptr ? ReubenStats{} : instance->stats();
	Dictionary result;
	result["load_avg"] = stats.load_avg;
	result["load_peak"] = stats.load_peak;
	result["dropped_messages"] = stats.dropped_messages;
	return result;
}

void ReubenStreamPlayback::_start(double) {
	if (instance != nullptr) {
		instance->started = true;
	}
	playing = true;
}

void ReubenStreamPlayback::_set_parameter(const StringName &p_name, const Variant &p_value) {
	if (instance != nullptr) {
		instance->set_parameter(String(p_name).utf8().get_data(), p_value);
	}
}

// The audio thread: no allocation, lock, free, or call into Godot, here or below.
int32_t ReubenStreamPlayback::_mix(AudioFrame *p_buffer, float, int32_t p_frames) {
	if (instance == nullptr || !playing.load(std::memory_order_relaxed)) {
		std::fill_n(&p_buffer->left, 2 * p_frames, 0.0f);
		return p_frames;
	}
	instance->mix(&p_buffer->left, p_frames);
	// Nothing else writes it.
	position.store(position.load(std::memory_order_relaxed) + p_frames / static_cast<double>(instance->rate.load(std::memory_order_relaxed)),
			std::memory_order_relaxed);
	return p_frames;
}

#ifdef DEBUG_ENABLED
void ReubenStreamPlayback::_rebuild_at(double p_rate) {
	instance->pretend_rate = p_rate;
}

double ReubenStreamPlayback::_built_at() const {
	return instance->built_at;
}
#endif
