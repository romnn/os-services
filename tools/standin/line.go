package main

import (
	"slices"
	"syscall"
	"time"
	"unsafe"
)

// held is how many pictures the KVM holds for its viewer. It reads no more
// before the first of them is on the line.
const held = 8

// line is the KVM's way to its viewer, which can be slower than the video.
type line struct {
	// How much passes, in Mbit/s, or 0 if all of it does.
	rate float64
	// When each picture that waits gets on the line, and when the last is over.
	starts []time.Time
	free   time.Time
	// When the KVM reads the next picture.
	reads time.Time
	// How old each picture was when the viewer had it.
	ages []time.Duration
}

// pass puts a picture that was captured at this time of the computer's
// monotonic clock on the line.
func (l *line) pass(capturedMicros uint64, size int) {
	now := time.Now()
	l.starts = slices.DeleteFunc(l.starts, func(start time.Time) bool { return !start.After(now) })
	l.reads = now
	if len(l.starts) >= held {
		l.reads = l.starts[len(l.starts)-held]
	}
	start := l.reads
	if l.free.After(start) {
		start = l.free
	}
	l.starts = append(l.starts, start)
	l.free = start
	if l.rate > 0 {
		l.free = start.Add(time.Duration(float64(size*8) / l.rate * float64(time.Microsecond)))
	}
	age := time.Duration(monotonicMicros()-capturedMicros) * time.Microsecond
	l.ages = append(l.ages, age+l.free.Sub(now))
}

// reset forgets the pictures that wait, as the KVM does when a stream begins.
func (l *line) reset() {
	*l = line{rate: l.rate, ages: l.ages}
}

// report says how old the pictures were since the last time it was asked.
func (l *line) report() {
	slices.Sort(l.ages)
	at := func(share float64) int64 {
		if len(l.ages) == 0 {
			return 0
		}
		return l.ages[int(share*float64(len(l.ages)-1))].Milliseconds()
	}
	report("pictures %d, ms old: median %d, 95%% %d, most %d", len(l.ages), at(.5), at(.95), at(1))
	l.ages = nil
}

func monotonicMicros() uint64 {
	var now syscall.Timespec
	_, _, _ = syscall.Syscall(syscall.SYS_CLOCK_GETTIME, 1, uintptr(unsafe.Pointer(&now)), 0)
	return uint64(now.Nano() / 1000)
}
