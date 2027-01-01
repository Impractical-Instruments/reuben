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
	return FileAccess::get_modified_time(String::utf8(path));
}

ReubenFiles host_files() {
	return { nullptr, read, exists, stamp };
}
