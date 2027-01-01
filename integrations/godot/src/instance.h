#pragma once

#include <atomic>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include <godot_cpp/variant/variant.hpp>
#include <reuben.h>

#include "interface.h"

// Where the addon keeps its copy of the built-in library.
inline constexpr const char *LIBRARY_DIR = "res://addons/reuben/library";

// One value as the C ABI takes it, with the text it points at.
struct Value {
	uint8_t kind = REUBEN_ARG_INT;
	int32_t i = 0;
	float f = 0.0f;
	std::string s;

	// False if reuben has no such value.
	static bool from(const godot::Variant &p_value, Value &r_value);
	ReubenArg arg() const { return { kind, i, f, s.c_str() }; }
};

// What one playback plays. The playback and the worker share it; the worker alone makes and frees
// the handles.
struct Instance {
	// Those made and not yet released.
	static std::atomic<int> alive;
	Instance() { alive++; }

	// Set before the worker first sees it.
	std::string source;
	std::string instruments_dir;
	bool watch = false;
	std::shared_ptr<Interface> interface;
	uint64_t stream_id = 0;
	uint64_t playback_id = 0;

	// The playback is gone, so nothing will hear this.
	std::atomic<bool> abandoned{ false };
	// Godot has given it the player's parameters, and it plays: any that comes now is set by someone.
	std::atomic<bool> started{ false };
	// The rate it is, or is being, built at.
	std::atomic<float> rate{ 0.0f };
	// The rate what plays was built at; 0 until something does.
	std::atomic<float> built_at{ 0.0f };
	// A test's stand-in for the device's rate.
	std::atomic<float> pretend_rate{ 0.0f };

	// Any thread but the audio thread.
	bool send(const std::string &p_address, const std::vector<Value> &p_values);
	// Say that `p_value` is nothing that can be sent.
	void refuse(const std::string &p_address, const godot::Variant &p_value);
	void set_parameter(const std::string &p_name, const godot::Variant &p_value);
	bool is_ready();
	bool is_building();
	ReubenStats stats();

	// The audio thread.
	void mix(float *p_interleaved, size_t p_frames);

	// The worker.
	// Whether the device now plays at another rate, which is said. `build` then builds for it.
	bool device_changed(float p_rate);
	void build();
	void poll();
	void release();

private:
	enum State {
		BUILDING,
		READY,
		FAILED,
	};

	// A parameter or a message, in the order they came.
	struct Early {
		bool parameter;
		std::string target;
		std::vector<Value> values;
		godot::Variant given;
		// For a parameter: it is set by someone, not one of those the player sends as it starts.
		bool deliberate;
	};

	// Never held while anything is read or built.
	std::mutex mutex;
	State state = BUILDING;
	ReubenControl *control = nullptr;
	std::vector<Early> early;
	size_t early_sends = 0;
	// The newest value the game gave each input, to give again on a rebuild.
	std::map<std::string, Value> set;
	// Parameters the player has given. It gives each once as it starts to play, which for a
	// positional player is later than `play()`: any after that is set by someone.
	std::set<std::string> given;
	// The parameters of what plays. The interface may be ahead, by another player of the stream.
	std::set<std::string> inputs;
	// While a reload may be swapping, `inputs` may be behind what plays.
	bool reloading = false;
	// The newest value of each parameter that could not be given for one of those two reasons.
	std::map<std::string, Value> waiting;
	// Parameters that were given what they do not take, which is said once.
	std::set<std::string> refused;

	// The handle the audio thread plays, and the two cells it is changed through: the worker fills
	// `incoming`, and frees what it finds in `outgoing`.
	ReubenRender *current = nullptr;
	std::atomic<ReubenRender *> incoming{ nullptr };
	std::atomic<ReubenRender *> outgoing{ nullptr };

	ReubenConfig config(float p_rate) const;
	// Publish the interface the instrument has now.
	void describe();
	// Every event waiting, with its kind.
	std::vector<std::pair<uint8_t, std::string>> events();
	// After a reload that plays.
	void follow_reload();
	bool deliver(ReubenControl *p_control, const std::string &p_address, const std::vector<Value> &p_values, std::string &r_error);
	void apply(ReubenControl *p_control, const Early &p_early);
	void apply_parameter(ReubenControl *p_control, const std::string &p_name, const godot::Variant &p_value, bool p_deliberate);
	// False if the input is gone, which is said once. True too if the value waits to be given.
	bool give(ReubenControl *p_control, const std::string &p_name, const Value &p_value);
	void warn_once(const std::string &p_name, const std::string &p_why);
	void warn_gone(const std::string &p_name);
	// `p_message` as it is logged, naming the source.
	std::string worded(const std::string &p_message) const;
	void report(uint8_t p_kind, const std::string &p_message);
};
