//go:build linux || windows

package main

import "testing"

// The right one of two equal displays, and one that is the whole desktop.
func TestMouseGoesIntoTheShownDisplay(t *testing.T) {
	unit := concat([]byte{0, 0, 0, 1, 6, 5, 24}, reachID,
		[]byte{0xc0, 0x00, 0xff, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80, 0, 0, 1, 0x65})
	for _, test := range []struct {
		unit     []byte
		x, y     float64
		atX, atY uint16
	}{
		{unit, 0, 0.5, 16384, 16384},
		{unit, 0.5, 1, 24576, 32767},
		{unit, 1, 0, 32767, 0},
		{[]byte{0, 0, 1, 0x65}, 0.5, 1, 16384, 32767},
	} {
		r := reachOf(test.unit)
		if x, y := r.X.at(test.x), r.Y.at(test.y); x != test.atX || y != test.atY {
			t.Errorf("%v %v goes to %d %d, want %d %d", test.x, test.y, x, y, test.atX, test.atY)
		}
	}
}
