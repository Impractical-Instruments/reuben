#pragma once

#include <map>
#include <mutex>
#include <set>
#include <string>
#include <vector>

#include <godot_cpp/variant/typed_array.hpp>

// What a stream publishes of its instrument: the inputs Godot lists as parameters. The stream and
// every playback of it share one, from the main thread and the worker.
class Interface {
public:
	enum Verdict {
		SEND,
		// Nobody set it: the player sends every parameter on each `play()`, defaults included.
		NOT_SET,
		// The instrument had it, and no longer does. Said once, until the input is back.
		GONE,
		GONE_AND_SAID,
	};

	// Start from what a player may have kept of `p_before`, the instrument the stream had until now.
	void follow(Interface &p_before);

	// Take what `reuben_describe` answered, or null where the instrument does not load, which keeps
	// what was listed: a scene saved meanwhile would lose the values of whatever is not. True if
	// the list is another one than a player has seen.
	bool update(const char *p_json);

	// The list, for a player. False if nothing was described yet.
	bool list(godot::TypedArray<godot::Dictionary> &r_list);

	// What to do with a value a player sent as it started to play. One that equals a default the
	// stream published is one nobody set.
	Verdict judge(const std::string &p_name, const godot::Variant &p_value);

	// GONE, GONE_AND_SAID, or SEND for an input there is or never was.
	Verdict find(const std::string &p_name);

	// The inputs listed now.
	std::set<std::string> names();

	// Whether the input keeps the value it is sent, as a number or a text does and a note does not.
	bool holds(const std::string &p_name);

private:
	struct Parameter {
		// Its `default_value` is the first one a player saw, and stays so: the player keeps that one,
		// and the editor would store it in the scene once it is not the default.
		godot::Dictionary info;
		// The default it has now.
		godot::Variant initial;
	};

	std::mutex mutex;
	bool described = false;
	bool loads = false;
	bool seen = false;
	std::vector<std::string> order;
	std::map<std::string, Parameter> parameters;
	// Every name listed since this instrument was named.
	std::set<std::string> listed;
	// Defaults published before, by this instrument or the one it followed. A player that was there
	// still sends them.
	std::map<std::string, std::vector<godot::Variant>> earlier;
	std::set<std::string> said;
	std::set<std::string> held;

	// With `mutex` held.
	Verdict find_locked(const std::string &p_name);
};
