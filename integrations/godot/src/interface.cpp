#include "interface.h"

#include <algorithm>

#include <godot_cpp/classes/json.hpp>
#include <godot_cpp/core/object.hpp>

using namespace godot;

// Numbers as `float`, which is what the instrument holds: a scene file may round the double.
static bool same(const Variant &a, const Variant &b) {
	const auto number = [](const Variant &v) {
		return v.get_type() == Variant::INT || v.get_type() == Variant::FLOAT || v.get_type() == Variant::BOOL;
	};
	if (number(a) && number(b)) {
		return static_cast<float>(static_cast<double>(a)) == static_cast<float>(static_cast<double>(b));
	}
	return a == b;
}

// The parameter for one input of the interface, or false if it is not one: text, notes, audio.
static bool parameter(const Dictionary &p_input, Dictionary &r_info, Variant &r_initial) {
	const String kind = p_input["kind"];
	if (!p_input.has("default") || p_input.has("channel")) {
		return false;
	}
	PropertyInfo info(Variant::FLOAT, String(p_input["name"]));
	if (kind == "enum") {
		const PackedStringArray variants = p_input["variants"];
		info.type = Variant::INT;
		info.hint = PROPERTY_HINT_ENUM;
		info.hint_string = String(",").join(variants);
		r_initial = variants.find(p_input["default"]);
	} else if (kind == "value" || kind == "signal" || kind == "int") {
		if (kind == "int") {
			info.type = Variant::INT;
			r_initial = static_cast<int64_t>(p_input["default"]);
		} else {
			r_initial = static_cast<double>(p_input["default"]);
		}
		if (p_input.has("min") && p_input.has("max")) {
			info.hint = PROPERTY_HINT_RANGE;
			info.hint_string = String::num(p_input["min"]) + "," + String::num(p_input["max"]) +
					(kind == "int" ? ",1" : ",0.001");
			if (p_input.get("curve", "") == Variant("exponential")) {
				info.hint_string += ",exp";
			}
			if (p_input.has("unit")) {
				info.hint_string += ",suffix:" + String(p_input["unit"]);
			}
		}
	} else {
		return false;
	}
	r_info = info;
	r_info["default_value"] = r_initial;
	return true;
}

static void remember(std::vector<Variant> &r_initials, const Variant &p_initial) {
	const auto is = [&](const Variant &known) { return same(known, p_initial); };
	if (std::none_of(r_initials.begin(), r_initials.end(), is)) {
		r_initials.push_back(p_initial);
	}
}

void Interface::follow(Interface &p_before) {
	std::scoped_lock lock(mutex, p_before.mutex);
	earlier = p_before.earlier;
	for (const auto &[name, p] : p_before.parameters) {
		remember(earlier[name], p.initial);
	}
}

bool Interface::update(const char *p_json) {
	const Dictionary boundary = p_json == nullptr ? Dictionary() : Dictionary(JSON::parse_string(String::utf8(p_json)));
	std::lock_guard<std::mutex> lock(mutex);
	described = true;
	loads = p_json != nullptr;
	if (!loads) {
		return false;
	}

	std::vector<std::string> new_order;
	std::map<std::string, Parameter> new_parameters;
	held.clear();
	const Array inputs = boundary["inputs"];
	for (int64_t i = 0; i < inputs.size(); i++) {
		const Dictionary input = inputs[i];
		const String kind = input["kind"];
		if (kind == "value" || kind == "signal" || kind == "int" || kind == "enum" || kind == "string") {
			held.insert(String(input["name"]).utf8().get_data());
		}
		Parameter p;
		if (parameter(input, p.info, p.initial)) {
			const std::string name = String(input["name"]).utf8().get_data();
			const auto old = parameters.find(name);
			if (seen && old != parameters.end() && old->second.info["type"] == p.info["type"]) {
				p.info["default_value"] = old->second.info["default_value"];
			}
			new_order.push_back(name);
			new_parameters[name] = p;
			listed.insert(name);
			said.erase(name);
		}
	}

	bool changed = new_order != order;
	for (const auto &[name, old] : parameters) {
		const auto now = new_parameters.find(name);
		if (now == new_parameters.end() || !same(now->second.initial, old.initial)) {
			remember(earlier[name], old.initial);
		}
		changed = changed || now == new_parameters.end() || now->second.info != old.info;
	}
	order = std::move(new_order);
	parameters = std::move(new_parameters);
	return changed && seen;
}

bool Interface::list(TypedArray<Dictionary> &r_list) {
	std::lock_guard<std::mutex> lock(mutex);
	if (!described) {
		return false;
	}
	seen = true;
	for (const std::string &name : order) {
		r_list.push_back(parameters[name].info.duplicate());
	}
	return true;
}

Interface::Verdict Interface::judge(const std::string &p_name, const Variant &p_value) {
	std::lock_guard<std::mutex> lock(mutex);
	const auto now = parameters.find(p_name);
	if (now != parameters.end() && same(p_value, now->second.initial)) {
		return NOT_SET;
	}
	const auto before = earlier.find(p_name);
	if (before != earlier.end()) {
		for (const Variant &initial : before->second) {
			if (same(p_value, initial)) {
				return NOT_SET;
			}
		}
	}
	// Kept by the player from another stream.
	if (loads && listed.count(p_name) == 0) {
		return NOT_SET;
	}
	return find_locked(p_name);
}

Interface::Verdict Interface::find(const std::string &p_name) {
	std::lock_guard<std::mutex> lock(mutex);
	return find_locked(p_name);
}

Interface::Verdict Interface::find_locked(const std::string &p_name) {
	// One that does not load now may have the input again once it does.
	if (!loads || parameters.count(p_name) != 0 || listed.count(p_name) == 0) {
		return SEND;
	}
	return said.insert(p_name).second ? GONE : GONE_AND_SAID;
}

std::set<std::string> Interface::names() {
	std::lock_guard<std::mutex> lock(mutex);
	return std::set<std::string>(order.begin(), order.end());
}

bool Interface::holds(const std::string &p_name) {
	std::lock_guard<std::mutex> lock(mutex);
	return held.count(p_name) != 0;
}
