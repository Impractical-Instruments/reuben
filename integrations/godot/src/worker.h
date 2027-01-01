#pragma once

#include <memory>

#include "instance.h"

// The one thread that builds, polls and frees instances, in the order it is asked.
namespace worker {

// Build it, or build it again at its new `rate`.
void build(std::shared_ptr<Instance> p_instance);
// Free its handles. Nothing mixes it any more.
void release(std::shared_ptr<Instance> p_instance);
// Free what was given back, and end the thread.
void finish();

} // namespace worker
