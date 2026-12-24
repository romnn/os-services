#pragma once

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <chrono>
#include <vector>

// How long each stage of a frame takes. With OS_SERVICES_KMS_STAGES=1, the
// median and the 95th percentile of each stage go to stderr every 5 seconds.
class StageTimer {
 public:
  explicit StageTimer(const char *pipeline) : pipeline(pipeline) {
    const char *wanted = getenv("OS_SERVICES_KMS_STAGES");
    enabled = wanted && wanted[0] == '1';
    window_started = Clock::now();
  }
  void begin_frame() {
    if (enabled)
      frame_started = last = Clock::now();
  }
  // A frame whose capture began at `captured_us` of the clock.
  void begin_frame(uint64_t captured_us) {
    if (enabled)
      frame_started = last = Clock::time_point(std::chrono::microseconds(captured_us));
  }
  // The time since the last mark belongs to `stage`.
  void mark(const char *stage) {
    if (!enabled)
      return;
    auto now = Clock::now();
    add(stage, now - last);
    last = now;
  }
  void end_frame() {
    if (!enabled)
      return;
    add("total", last - frame_started);
    ++frames;
    if (last - window_started >= std::chrono::seconds(5))
      report();
  }

 private:
  using Clock = std::chrono::steady_clock;
  struct Stage {
    const char *name;
    std::vector<double> samples;
  };
  static double ms(Clock::duration d) {
    return std::chrono::duration<double, std::milli>(d).count();
  }
  void add(const char *name, Clock::duration time) {
    auto stage = std::find_if(stages.begin(), stages.end(), [&](const Stage &s) {
      return !strcmp(s.name, name);
    });
    if (stage == stages.end())
      stage = stages.insert(stage, Stage{name, {}});
    stage->samples.push_back(ms(time));
  }
  void report() {
    const double seconds = ms(last - window_started) / 1000.0;
    fprintf(stderr, "%s stages %.1fs frames=%zu fps=%.1f", pipeline, seconds, frames,
            double(frames) / seconds);
    for (auto &stage : stages) {
      auto &values = stage.samples;
      std::sort(values.begin(), values.end());
      auto at = [&](double q) {
        return values.empty()
                   ? 0.0
                   : values[std::min(values.size() - 1, size_t(q * double(values.size())))];
      };
      fprintf(stderr, " %s=%.2f/%.2f", stage.name, at(0.5), at(0.95));
      values.clear();
    }
    fprintf(stderr, " (ms p50/p95)\n");
    window_started = last;
    frames = 0;
  }

  const char *pipeline;
  bool enabled = false;
  size_t frames = 0;
  Clock::time_point window_started, frame_started, last;
  std::vector<Stage> stages;
};
