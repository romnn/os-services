//go:build linux || windows

package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/json"
	"fmt"
	"image"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
)

// display is one as the desktop has it, and the window of the test that fills it.
// The window takes a left click, for which FILE.clicked appears, and then a line,
// for FILE.typed, and changes its color to the next one.
// FILE.window gets a line whenever it changes what the window would get.
type display struct {
	name              string
	place             image.Rectangle
	file, color, next string
}

func (d display) size() string {
	return fmt.Sprintf("%dx%d", d.place.Dx(), d.place.Dy())
}

// session goes through all steps, and says what passed.
func (t *test) session() {
	t.log.report("fingerprint %s", fingerprint(t.kvm.key))
	try(attach())
	t.start(must(os.Create(filepath.Join(t.folder, "service.log"))), t.service, "--run")
	t.hear(`session closed, reason 3`)

	t.log.begin()
	t.approve()
	t.hear(`shell offered, flags 0`)
	t.ask(func() { t.kvm.run("true") })
	t.hear(`shell opened, status 1`)
	t.forget()
	fmt.Println("ok: the KVM gets no shell that the user does not allow")

	t.log.begin()
	try(os.MkdirAll(filepath.Dir(t.settings), 0o755))
	try(os.WriteFile(t.settings, []byte("allow-terminal = true\n"), 0o644))
	t.approve()
	var offered struct{ Displays []string }
	try(json.Unmarshal([]byte(t.hear(`info (.*)`)[1]), &offered))
	t.hear(`shell offered, flags 1`)
	// The KVM turns the video on only after the computer turned it off.
	t.hear(`video on=false .*`)
	fmt.Println("ok: the session opens once its KVM is approved")

	// The service offers to read and to write it once the desktop has one.
	t.hear(`clipboard offered, flags 3`)
	t.ask(func() { t.kvm.copy("text from the KVM") })
	t.hear(`clipboard set, status 0`)
	t.awaitClipboard("text from the KVM")
	t.writeClipboard("text from the desktop")
	t.awaitClipboard("text from the desktop")
	t.ask(t.kvm.paste)
	t.hear(`clipboard status 0 text "text from the desktop"`)
	// The shell of the service does the sum.
	t.ask(func() { t.kvm.run("echo $((1234 * 5678))") })
	t.hear(`shell said .*7006652.*`)
	t.checkFile()
	fmt.Println("ok: clipboard, shell and file")

	colors := [][2]string{{"ff0000", "00ff00"}, {"0000ff", "ffff00"}}
	for i := range t.displays {
		d := &t.displays[i]
		d.file = filepath.Join(t.folder, fmt.Sprintf("display-%d", i))
		d.color, d.next = colors[i][0], colors[i][1]
		t.openWindow(*d)
	}
	for i, d := range t.displays {
		if !slices.Contains(offered.Displays, d.name) {
			fail("the service does not name %s, only %q", d.name, offered.Displays)
		}
		t.checkDisplay(d, fmt.Sprintf("typed line %d", i))
		fmt.Println("ok: picture, mouse and keyboard on", d.name)
	}
	t.checkEncoders()

	t.forget()
	try(t.log.firstFault())
	fmt.Println("ok: the session ends once its KVM is no longer approved, and does not open again")
}

// ask lets the stand-in do something, as a step of its own.
func (t *test) ask(do func()) {
	t.log.begin()
	t.kvm.host.mu.Lock()
	defer t.kvm.host.mu.Unlock()
	do()
}

// hear waits until the stand-in says a whole line like this in the current step,
// and returns the line and its groups.
func (t *test) hear(line string) (match []string) {
	pattern := regexp.MustCompile("^" + line + "$")
	t.await("the stand-in to say "+line, func() (string, bool) {
		var last []string
		match, last = t.log.find(pattern)
		return fmt.Sprintf("%q", last), match != nil
	})
	return match
}

func (t *test) approve() {
	must(run(t.service, "--approve-kvm", fingerprint(t.kvm.key)))
}

// forget takes the user's approval of the KVM back, which ends the session.
func (t *test) forget() {
	t.ask(t.kvm.forget)
	must(run(t.service, "--forget-kvm", fingerprint(t.kvm.key)))
	t.hear(`session closed, reason 0`)
	t.hear(`session closed, reason 3`)
}

func (t *test) awaitClipboard(wanted string) {
	t.await(fmt.Sprintf("the clipboard to have %q", wanted), func() (string, bool) {
		text, err := readClipboard()
		if err != nil {
			return err.Error(), false
		}
		return fmt.Sprintf("%q", text), text == wanted
	})
}

func (t *test) checkFile() {
	sent := make([]byte, 3_000_000)
	must(rand.Read(sent))
	t.ask(func() { t.kvm.drop("standin.bin", sent) })
	path := t.hear(`file status 0 at (.*)`)[1]
	arrived := must(os.ReadFile(path))
	if !bytes.Equal(arrived, sent) {
		fail("the file at %s is not the one that was sent", path)
	}
	try(os.Remove(path))
}

// checkDisplay sees the picture of a display in the video, and uses its window
// through the mouse and the keyboard of the KVM.
func (t *test) checkDisplay(d display, line string) {
	t.ask(func() { t.kvm.show(d.name) })
	if size := t.hear(`video on=true size (\d+x\d+) .*`)[1]; size != d.size() {
		fail("the service says %s of %s, which has %s", size, d.name, d.size())
	}
	t.hear(`stream begins, flags 3`)

	// Not 0 0, which Windows takes for a mouse that did not move.
	for _, percent := range []image.Point{{100, 100}, {0, 100}, {100, 0}, {50, 50}, {25, 50}} {
		wanted := d.place.Min.Add(image.Pt(percent.X*(d.place.Dx()-1)/100, percent.Y*(d.place.Dy()-1)/100))
		t.await(fmt.Sprintf("the mouse at %v, which is %v percent of %s", wanted, percent, d.name), func() (string, bool) {
			// The first pictures of a stream may not name the place of the display, so a
			// later move can lead elsewhere.
			t.ask(func() { t.kvm.move(percent) })
			at := must(pointer())
			// A pixel beside it counts too.
			off := at.Sub(wanted)
			return at.String(), at.In(d.place) && max(off.X, -off.X, off.Y, -off.Y) <= 1
		})
	}
	t.awaitReady(d, "click")
	t.ask(t.kvm.click)
	t.await("the click on "+d.name, func() (string, bool) {
		_, err := os.Stat(d.file + ".clicked")
		return "none", err == nil
	})

	// What is typed changes the color, and the video has to follow.
	t.awaitVideo(d, d.color)
	t.awaitReady(d, "type")
	try(t.kvm.typeLine(line))
	t.await(fmt.Sprintf("%q on %s", line, d.name), func() (string, bool) {
		typed, _ := os.ReadFile(d.file + ".typed")
		return fmt.Sprintf("%q", typed), string(typed) == line+"\n"
	})
	t.awaitVideo(d, d.next)

	t.ask(t.kvm.pause)
	t.hear(`video on=false .*`)
	t.checkVideo(d)
}

// awaitReady waits until the window would get a "click", or what someone would
// "type".
func (t *test) awaitReady(d display, input string) {
	t.await(fmt.Sprintf("the window on %s to be ready for %q", d.name, input), func() (string, bool) {
		log, _ := os.ReadFile(d.file + ".window")
		lines := strings.Split(strings.TrimSpace(string(log)), "\n")
		state := lines[len(lines)-1]
		return fmt.Sprintf("%q", state), strings.HasPrefix(state, "ready for ") && strings.Contains(state, input)
	})
}

// awaitVideo waits until the newest picture has this color, up to its edges.
func (t *test) awaitVideo(d display, color string) {
	wanted := strings.TrimSpace(strings.Repeat(color+" ", 5))
	t.await(fmt.Sprintf("the video of %s to show %s", d.name, wanted), func() (string, bool) {
		// The stand-in still writes the video, so its end may not decode yet.
		pictures, _ := run("ffmpeg", "-v", "error", "-f", "h264", "-i", t.kvm.video.Name(), "-filter_complex",
			`format=rgb24,split=5[a][b][c][d][e]; [a]scale=1:1[all];
			 [b]crop=4:ih:0:0,scale=1:1[left]; [c]crop=4:ih:iw-4:0,scale=1:1[right];
			 [d]crop=iw:4:0:0,scale=1:1[top]; [e]crop=iw:4:0:ih-4,scale=1:1[bottom];
			 [all][left][right][top][bottom]hstack=5`, "-f", "rawvideo", "-")
		newest := newestColors([]byte(pictures))
		return newest, newest == wanted
	})
}

// newestColors says of the last picture the average color in all, and at its left,
// right, top and bottom edge, which have three bytes each.
// A channel between dark and bright is "--".
func newestColors(pictures []byte) string {
	const each = 5 * 3
	if len(pictures) < each {
		return "no picture"
	}
	var colors strings.Builder
	for i, channel := range pictures[len(pictures)-each:] {
		if i > 0 && i%3 == 0 {
			colors.WriteByte(' ')
		}
		switch {
		case channel > 200:
			colors.WriteString("ff")
		case channel < 50:
			colors.WriteString("00")
		default:
			colors.WriteString("--")
		}
	}
	return colors.String()
}

// checkVideo checks that each picture of the last stream has the size of the
// display and decodes without an error, and saves the last one.
func (t *test) checkVideo(d display) {
	video := t.kvm.video.Name()
	sizes := strings.Fields(must(run("ffprobe", "-v", "error", "-show_entries", "frame=width,height", "-of", "csv=p=0:s=x", video)))
	for _, size := range sizes {
		// ffprobe adds an x where a picture comes with more data.
		if size = strings.TrimSuffix(size, "x"); size != d.size() {
			fail("a picture of %s has %s, and the display %s", d.name, size, d.size())
		}
	}
	if len(sizes) == 0 {
		fail("the video of %s has no pictures", d.name)
	}
	ctx, cancel := context.WithTimeout(context.Background(), limit)
	defer cancel()
	// ffmpeg can end well after errors of its decoder.
	complaint, err := exec.CommandContext(ctx, "ffmpeg", "-v", "error", "-xerror", "-f", "h264", "-i", video,
		"-vf", fmt.Sprintf(`select=eq(n\,%d)`, len(sizes)-1), "-update", "1", d.file+".png").CombinedOutput()
	if err != nil || len(complaint) > 0 {
		fail("the video of %s does not decode: %v %s", d.name, err, complaint)
	}
}
