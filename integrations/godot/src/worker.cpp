#include "worker.h"

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <deque>
#include <thread>

#include <godot_cpp/classes/audio_server.hpp>

using namespace godot;
using Clock = std::chrono::steady_clock;

static const auto POLL_EVERY = std::chrono::milliseconds(100);

namespace {

struct Job {
	bool release;
	std::shared_ptr<Instance> instance;
};

std::mutex mutex;
std::condition_variable wake;
std::deque<Job> jobs;
bool finishing = false;
std::thread thread;

void poll(const std::shared_ptr<Instance> &p_instance) {
	p_instance->poll();
	const float rate = AudioServer::get_singleton()->get_mix_rate();
	// A device that was just opened may not know its rate yet.
	if (rate > 0.0f && p_instance->device_changed(rate)) {
		p_instance->build();
	}
}

void run() {
	std::vector<std::shared_ptr<Instance>> built;
	Clock::time_point next_round = Clock::now() + POLL_EVERY;
	// The next of `built` to poll in this round. One may take a while to reload, so a job goes first.
	size_t next = 0;
	for (;;) {
		Job job = {};
		{
			std::unique_lock<std::mutex> lock(mutex);
			const auto due = [] { return finishing || !jobs.empty(); };
			if (built.empty()) {
				wake.wait(lock, due);
			} else if (next >= built.size()) {
				wake.wait_until(lock, next_round, due);
			}
			if (!jobs.empty()) {
				job = std::move(jobs.front());
				jobs.pop_front();
			} else if (finishing) {
				return;
			}
		}
		if (job.instance != nullptr) {
			if (job.release) {
				job.instance->release();
				built.erase(std::remove(built.begin(), built.end(), job.instance), built.end());
			} else if (!job.instance->abandoned) {
				job.instance->build();
				if (std::find(built.begin(), built.end(), job.instance) == built.end()) {
					built.push_back(job.instance);
				}
			}
		} else if (next < built.size()) {
			const std::shared_ptr<Instance> instance = built[next++];
			if (!instance->abandoned) {
				poll(instance);
			}
		} else if (Clock::now() >= next_round) {
			next = 0;
			next_round = Clock::now() + POLL_EVERY;
		}
	}
}

// False once the worker has finished: no thread may be started that nothing will join.
bool ask(bool p_release, std::shared_ptr<Instance> p_instance) {
	{
		std::lock_guard<std::mutex> lock(mutex);
		if (finishing) {
			return false;
		}
		if (!thread.joinable()) {
			thread = std::thread(run);
		}
		jobs.push_back({ p_release, std::move(p_instance) });
	}
	wake.notify_one();
	return true;
}

} // namespace

void worker::build(std::shared_ptr<Instance> p_instance) {
	ask(false, std::move(p_instance));
}

void worker::release(std::shared_ptr<Instance> p_instance) {
	p_instance->abandoned = true;
	// Godot frees a playback that plays as it quits after this extension is shut down.
	if (!ask(true, p_instance)) {
		p_instance->release();
	}
}

void worker::finish() {
	{
		std::lock_guard<std::mutex> lock(mutex);
		finishing = true;
		if (!thread.joinable()) {
			return;
		}
	}
	wake.notify_one();
	thread.join();
}
