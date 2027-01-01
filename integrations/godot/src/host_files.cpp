#include "host_files.h"

#include <godot_cpp/classes/file_access.hpp>

using namespace godot;

static bool read(void *, const char *path, ReubenEmit emit, void *sink) {
	Ref<FileAccess> file = FileAccess::open(String::utf8(path), FileAccess::READ);
	if (file.is_null()) {
		return false;
	}
	const uint64_t length = file->get_length();
	const PackedByteArray bytes = file->get_buffer(length);
	emit(sink, bytes.ptr(), bytes.size());
	return static_cast<uint64_t>(bytes.size()) == length;
}

static bool exists(void *, const char *path) {
	return FileAccess::file_exists(String::utf8(path));
}

static uint64_t stamp(void *, const char *path) {
	const String file = String::utf8(path);
	// Godot logs an error for the size of a file that is not there.
	if (!FileAccess::file_exists(file)) {
		return 0;
	}
	// The time is in whole seconds: a file still being written grows within one.
	return (FileAccess::get_modified_time(file) << 32) ^ static_cast<uint64_t>(FileAccess::get_size(file));
}

ReubenFiles host_files() {
	return { nullptr, read, exists, stamp };
}
