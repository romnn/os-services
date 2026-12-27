// The bitrate of FFmpeg's hardware encoders, for the native code of each
// platform.
#pragma once

#include <libavcodec/avcodec.h>
#include <stdint.h>

// Gives an encoder its bitrate. A burst above it waits in a queue on the way
// to the viewer, and the picture is late by as much, so the buffer holds the
// bits of only two pictures.
static inline void set_bit_rate(AVCodecContext *encoder, int kbps, int fps) {
  encoder->bit_rate = (int64_t)kbps * 1000;
  encoder->rc_max_rate = encoder->bit_rate;
  encoder->rc_buffer_size = (int)(encoder->bit_rate * 2 / fps);
}
