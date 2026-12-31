//go:build linux || windows

package main

import (
	"fmt"
	"os"
	"regexp"
	"sync"
)

// journal is what the stand-in says of the session, one line for each event.
// The steps of the test wait for these lines, and standin.log has them too.
type journal struct {
	mu    sync.Mutex
	file  *os.File
	lines []string
	// Where the current step begins.
	step int
	// The first error.
	err error
}

func newJournal(path string) (*journal, error) {
	file, err := os.Create(path)
	return &journal{file: file}, err
}

func (j *journal) report(format string, args ...any) {
	j.mu.Lock()
	defer j.mu.Unlock()
	j.write(fmt.Sprintf(format, args...))
}

// write needs the lock.
func (j *journal) write(line string) {
	j.lines = append(j.lines, line)
	_, _ = fmt.Fprintln(j.file, line)
}

// fault reports what fails the test at any time.
func (j *journal) fault(format string, args ...any) {
	err := fmt.Errorf(format, args...)
	j.mu.Lock()
	defer j.mu.Unlock()
	j.write("error: " + err.Error())
	if j.err == nil {
		j.err = err
	}
}

func (j *journal) firstFault() error {
	j.mu.Lock()
	defer j.mu.Unlock()
	return j.err
}

// begin starts a step.
// Only what the stand-in says from here on is an answer.
func (j *journal) begin() {
	j.mu.Lock()
	defer j.mu.Unlock()
	j.step = len(j.lines)
}

// find is the first line of the step that the pattern matches, and its groups.
// If there is none, it is nil, and last has the end of the step.
func (j *journal) find(pattern *regexp.Regexp) (match, last []string) {
	j.mu.Lock()
	defer j.mu.Unlock()
	said := j.lines[j.step:]
	for _, line := range said {
		if match = pattern.FindStringSubmatch(line); match != nil {
			return match, nil
		}
	}
	return nil, said[max(0, len(said)-3):]
}
