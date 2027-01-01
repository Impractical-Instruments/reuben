#include "instance.h"

#include <algorithm>
#include <cmath>
#include <iterator>
#include <utility>

#include <godot_cpp/core/object.hpp>

#include "host_files.h"
#include "relay.h"

using namespace godot;

// As many as reuben holds for an instance that is built.
static const size_t MAX_EARLY_SENDS = 256;

std::atomic<int> Instance::alive{ 0 };

// The text at `p_text`, which is freed.
static std::string take(char *p_text) {
	const std::string text = p_text == nullptr ? "" : p_text;
	reuben_string_free(p_text);
	return text;
}

bool Value::from(const Variant &p_value, Value &r_value) {
	switch (p_value.get_type()) {
		case Variant::BOOL:
			r_value.i = static_cast<bool>(p_value) ? 1 : 0;
			return true;
		case Variant::INT: {
			const int64_t i = p_value;
			r_value.i = static_cast<int32_t>(i);
			return r_value.i == i;
		}
		case Variant::FLOAT:
			r_value.kind = REUBEN_ARG_FLOAT;
			r_value.f = static_cast<float>(static_cast<double>(p_value));
			return true;
		case Variant::STRING:
		case Variant::STRING_NAME:
			r_value.kind = REUBEN_ARG_STRING;
			r_value.s = String(p_value).utf8().get_data();
			return true;
		default:
			return false;
	}
}

// Why `p_value` is none of those.
static std::string unsendable(const Variant &p_value) {
	return p_value.get_type() == Variant::INT
			? "the number is past 32 bits"
			: std::string("no value of type ") + Variant::get_type_name(p_value.get_type()).utf8().get_data() + " can be sent";
}

// The address of the interface input a parameter sets.
static std::string address_of(const std::string &p_name) {
	return "/" + p_name + "/in";
}

// With `mutex` held if `p_control` is the one that plays.
bool Instance::deliver(ReubenControl *p_control, const std::string &p_address, const std::vector<Value> &p_values, std::string &r_error) {
	std::vector<ReubenArg> args;
	for (const Value &value : p_values) {
		args.push_back(value.arg());
	}
	char *error = nullptr;
	const bool sent = reuben_send(p_control, p_address.c_str(), args.data(), args.size(), &error);
	r_error = take(error);
	// Named as `address_of` names it, this is the input's newest value.
	const size_t around = address_of("").size();
	if (sent && !p_values.empty() && p_address.size() > around) {
		const std::string name = p_address.substr(1, p_address.size() - around);
		if (address_of(name) == p_address && interface->holds(name)) {
			set[name] = p_values[0];
			waiting.erase(name);
		}
	}
	return sent;
}

std::string Instance::worded(const std::string &p_message) const {
	// reuben starts most of what it says with the source.
	const bool named = source.empty() || p_message.compare(0, source.size(), source) == 0;
	return "reuben: " + (named ? p_message : source + ": " + p_message);
}

void Instance::report(uint8_t p_kind, const std::string &p_message) {
	Relay::report(p_kind, worded(p_message));
}

bool Instance::send(const std::string &p_address, const std::vector<Value> &p_values) {
	std::string error;
	{
		std::lock_guard<std::mutex> lock(mutex);
		switch (state) {
			case BUILDING:
				if (early_sends < MAX_EARLY_SENDS) {
					early_sends++;
					early.push_back({ false, p_address, p_values, Variant(), false });
					return true;
				}
				error = "the instrument is not taking messages";
				break;
			case READY:
				if (deliver(control, p_address, p_values, error)) {
					return true;
				}
				break;
			case FAILED:
				error = "nothing plays, so nothing takes messages";
				break;
		}
	}
	// Unlocked: a script may be listening to the log, and may send.
	Relay::log(REUBEN_EVENT_FAILED, String::utf8(worded(error).c_str()));
	return false;
}

void Instance::refuse(const std::string &p_address, const Variant &p_value) {
	Relay::log(REUBEN_EVENT_FAILED, String::utf8(worded(p_address + ": " + unsendable(p_value)).c_str()));
}

void Instance::set_parameter(const std::string &p_name, const Variant &p_value) {
	std::lock_guard<std::mutex> lock(mutex);
	const bool deliberate = !given.insert(p_name).second || started;
	if (state == READY) {
		apply_parameter(control, p_name, p_value, deliberate);
	} else if (state == BUILDING) {
		// Only the newest, where it now belongs among the messages.
		early.erase(std::remove_if(early.begin(), early.end(), [&](const Early &e) {
			return e.parameter && e.target == p_name;
		}), early.end());
		early.push_back({ true, p_name, {}, p_value, deliberate });
	}
}

void Instance::warn_once(const std::string &p_name, const std::string &p_why) {
	if (refused.insert(p_name).second) {
		report(REUBEN_EVENT_WARNING, p_why);
	}
}

void Instance::warn_gone(const std::string &p_name) {
	report(REUBEN_EVENT_WARNING, "it has no input `" + p_name + "` any more, so the value set for it is not used");
}

// This and `apply_parameter`: with `mutex` held if `p_control` is the one that plays.
bool Instance::give(ReubenControl *p_control, const std::string &p_name, const Value &p_value) {
	char *error = nullptr;
	if (reuben_set_parameter(p_control, p_name.c_str(), p_value.arg(), &error)) {
		set[p_name] = p_value;
		waiting.erase(p_name);
		return true;
	}
	const std::string why = take(error);
	if (reloading || (watch && inputs.count(p_name) == 0 && interface->names().count(p_name) != 0)) {
		waiting[p_name] = p_value;
		return true;
	}
	// Asked only now: what plays may still have an input that an edit since removed.
	switch (interface->find(p_name)) {
		case Interface::GONE:
			warn_gone(p_name);
			return false;
		case Interface::GONE_AND_SAID:
			return false;
		default:
			warn_once(p_name, why);
			return true;
	}
}

void Instance::apply_parameter(ReubenControl *p_control, const std::string &p_name, const Variant &p_value, bool p_deliberate) {
	if (!p_deliberate) {
		const Interface::Verdict verdict = interface->judge(p_name, p_value);
		if (verdict == Interface::GONE) {
			warn_gone(p_name);
		}
		if (verdict != Interface::SEND) {
			return;
		}
	}
	Value value;
	if (Value::from(p_value, value)) {
		give(p_control, p_name, value);
	} else {
		warn_once(p_name, p_name + ": " + unsendable(p_value));
	}
}

void Instance::apply(ReubenControl *p_control, const Early &p_early) {
	if (p_early.parameter) {
		apply_parameter(p_control, p_early.target, p_early.given, p_early.deliberate);
		return;
	}
	std::string error;
	if (!deliver(p_control, p_early.target, p_early.values, error)) {
		report(REUBEN_EVENT_WARNING, error);
	}
}

bool Instance::is_ready() {
	std::lock_guard<std::mutex> lock(mutex);
	return state == READY;
}

bool Instance::is_building() {
	std::lock_guard<std::mutex> lock(mutex);
	return state == BUILDING;
}

ReubenStats Instance::stats() {
	ReubenStats stats = {};
	std::lock_guard<std::mutex> lock(mutex);
	reuben_stats(control, &stats);
	return stats;
}

void Instance::mix(float *p_interleaved, size_t p_frames) {
	// One change at a time: the last handle out must have been collected.
	if (incoming.load(std::memory_order_relaxed) != nullptr && outgoing.load(std::memory_order_acquire) == nullptr) {
		ReubenRender *next = incoming.exchange(nullptr, std::memory_order_acq_rel);
		if (next != nullptr) {
			outgoing.store(current, std::memory_order_release);
			current = next;
		}
	}
	// Silence while there is none.
	reuben_fill(current, p_interleaved, p_frames);
}

bool Instance::device_changed(float p_rate) {
	const float pretend = pretend_rate.load();
	const float now = pretend > 0.0f ? pretend : p_rate;
	if (built_at.load() == 0.0f || rate.load() == now) {
		return false;
	}
	report(REUBEN_EVENT_WARNING, "the mix rate is now " + std::to_string(std::lround(now)) + " Hz, so it starts over with the values that were set");
	rate = now;
	return true;
}

ReubenConfig Instance::config(float p_rate) const {
	ReubenConfig config = {};
	config.files = host_files();
	config.instruments_dir = instruments_dir.c_str();
	config.library_dir = LIBRARY_DIR;
	config.sample_rate = p_rate;
	config.watch = watch;
	return config;
}

void Instance::describe() {
	const ReubenConfig with = config(rate.load());
	char *json = nullptr;
	// Why it does not load is an event of the instance, so it is not said here.
	reuben_describe(&with, source.c_str(), &json, nullptr);
	if (interface->update(json)) {
		Relay::parameters_changed(stream_id);
	}
	reuben_string_free(json);
}

void Instance::build() {
	const float at = rate.load();
	const bool again = built_at.load() != 0.0f;

	ReubenControl *new_control = nullptr;
	ReubenRender *new_render = nullptr;
	char *error = nullptr;
	const ReubenConfig with = config(at);
	const bool made = reuben_create(&with, source.c_str(), &new_control, &new_render, &error);
	// Not before: a save in between would play without being listed, as it is no reload.
	describe();
	if (!made) {
		report(REUBEN_EVENT_FAILED, take(error));
		std::lock_guard<std::mutex> lock(mutex);
		if (!again) {
			state = FAILED;
			early.clear();
		}
		return;
	}

	ReubenControl *old_control = nullptr;
	if (again) {
		std::lock_guard<std::mutex> lock(mutex);
		inputs = interface->names();
		for (const auto &[name, value] : std::exchange(waiting, {})) {
			set[name] = value;
		}
		for (const auto &[name, value] : std::map<std::string, Value>(set)) {
			if (!give(new_control, name, value)) {
				set.erase(name);
			}
		}
		old_control = control;
		control = new_control;
	} else {
		{
			std::lock_guard<std::mutex> lock(mutex);
			inputs = interface->names();
		}
		for (;;) {
			std::vector<Early> batch;
			{
				std::lock_guard<std::mutex> lock(mutex);
				batch.swap(early);
				if (batch.empty()) {
					control = new_control;
					state = READY;
					break;
				}
			}
			for (const Early &e : batch) {
				apply(new_control, e);
			}
		}
	}
	// Filled, until now, if the audio thread has not run since the last rebuild.
	reuben_render_free(incoming.exchange(new_render, std::memory_order_acq_rel));
	built_at.store(at);
	reuben_control_free(old_control);
	// What comes of the build, before anything is reloaded.
	for (const auto &[kind, message] : events()) {
		report(kind, message);
	}
}

std::vector<std::pair<uint8_t, std::string>> Instance::events() {
	std::vector<std::pair<uint8_t, std::string>> all;
	ReubenEvent event = {};
	while (reuben_poll(control, &event)) {
		all.push_back({ event.kind, take(event.message) });
	}
	return all;
}

void Instance::poll() {
	reuben_render_free(outgoing.exchange(nullptr, std::memory_order_acq_rel));
	{
		std::lock_guard<std::mutex> lock(mutex);
		reloading = true;
	}
	for (const auto &[kind, message] : events()) {
		if (kind == REUBEN_EVENT_RELOADED) {
			follow_reload();
		}
		report(kind, message);
		if (kind == REUBEN_EVENT_RELOADED || kind == REUBEN_EVENT_FAILED) {
			Relay::reloaded(playback_id, kind == REUBEN_EVENT_RELOADED, message);
		}
	}
	std::lock_guard<std::mutex> lock(mutex);
	reloading = false;
	for (const auto &[name, value] : std::exchange(waiting, {})) {
		give(control, name, value);
	}
}

void Instance::follow_reload() {
	describe();
	std::lock_guard<std::mutex> lock(mutex);
	inputs = interface->names();
	// It may take what it did not.
	refused.clear();
	for (auto value = set.begin(); value != set.end();) {
		value = reuben_was_reset(control, value->first.c_str()) ? set.erase(value) : std::next(value);
	}
}

void Instance::release() {
	reuben_render_free(current);
	reuben_render_free(incoming.load());
	reuben_render_free(outgoing.load());
	reuben_control_free(control);
	alive--;
}
