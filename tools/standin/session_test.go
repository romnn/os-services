package main

import (
	"bytes"
	"crypto/ed25519"
	"encoding/hex"
	"testing"
)

// The hello and the answer that the service tests its own side with, in
// src/protocol/identity.rs.
func TestReadyIsWhatTheServiceAccepts(t *testing.T) {
	const (
		hello = "05000000" + "07070707070707070707070707070707" +
			"0909090909090909090909090909090909090909090909090909090909090909"
		want = "05000000" + "07070707070707070707070707070707" +
			"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c" +
			"d0026ddb131d87d728505167b1da2caec267d5db0c62aab8416bcfefbd86234d" +
			"6df84ce30155302f43ae2fbec53e6e2255fafd7ff834bd0056d46ba882672d08"
	)
	key := ed25519.NewKeyFromSeed(bytes.Repeat([]byte{1}, ed25519.SeedSize))
	payload, _ := hex.DecodeString(hello)
	if got := hex.EncodeToString(ready(key, payload)); got != want {
		t.Errorf("ready is\n%s, want\n%s", got, want)
	}
	if got, want := fingerprint(key), "34:75:0F:98:BD:59:FC:FC"; got != want {
		t.Errorf("the fingerprint is %s, want %s", got, want)
	}
}

// The mouse goes where jetkvm-desktop sends it, on the right one of two equal
// displays and on one that is the whole desktop.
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
