//go:build linux || windows

package main

import (
	"path/filepath"
	"regexp"
	"testing"
)

func TestNewestPictureIsNamedByItsColors(t *testing.T) {
	older := []byte{0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255}
	newer := []byte{250, 3, 1, 255, 0, 0, 255, 0, 0, 255, 0, 0, 128, 0, 127}
	const want = "ff0000 ff0000 ff0000 ff0000 --00--"
	if colors := newestColors(append(older, newer...)); colors != want {
		t.Errorf("got %q, want %q", colors, want)
	}
	if colors := newestColors(nil); colors != "no picture" {
		t.Errorf("without a picture, got %q", colors)
	}
}

func TestOnlyTheCurrentStepAnswers(t *testing.T) {
	log, err := newJournal(filepath.Join(t.TempDir(), "standin.log"))
	if err != nil {
		t.Fatal(err)
	}
	defer log.file.Close()
	closed := regexp.MustCompile(`^session closed, reason (\d)$`)

	// An end from before the step is not the one that the step waits for.
	log.report("session closed, reason 0")
	log.begin()
	if match, _ := log.find(closed); match != nil {
		t.Errorf("found %q of the step before", match)
	}
	log.report("session closed, reason 3")
	if match, _ := log.find(closed); match == nil || match[1] != "3" {
		t.Errorf("found %q, want the reason 3", match)
	}

	// An error counts in every step.
	log.fault("unplugged")
	log.begin()
	if log.firstFault() == nil {
		t.Error("the error is gone with the next step")
	}
}
