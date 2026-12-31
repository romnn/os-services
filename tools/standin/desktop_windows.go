package main

import (
	"errors"
	"fmt"
	"image"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

const expectedDisplays = 1

func prepare(string) error { return nil }

func findDisplays() ([]display, error) {
	screens, err := run("window", "displays")
	if err != nil {
		return nil, err
	}
	var displays []display
	for screen := range strings.Lines(screens) {
		var name string
		var left, top, width, height int
		if _, err := fmt.Sscan(screen, &name, &width, &height, &left, &top); err != nil {
			return nil, fmt.Errorf("window displays says %q: %w", screen, err)
		}
		displays = append(displays, display{name: name, place: image.Rect(left, top, left+width, top+height)})
	}
	return displays, nil
}

func attach() error {
	_, err := run("usbip", "attach", "-r", "127.0.0.1", "-b", "1-1")
	return err
}

func pointer() (at image.Point, err error) {
	said, err := run("window", "pointer")
	if err != nil {
		return at, err
	}
	_, err = fmt.Sscan(said, &at.X, &at.Y)
	return at, err
}

func (t *test) writeClipboard(text string) {
	must(run("window", "copy", text))
}

func readClipboard() (string, error) {
	return run("window", "paste")
}

func openWindows(picture string) (string, error) {
	return run("window", "desktop", picture)
}

func (t *test) openWindow(d display) {
	t.start(os.Stdout, "window", "#"+d.color, "#"+d.next,
		strconv.Itoa(d.place.Min.X), strconv.Itoa(d.place.Min.Y),
		strconv.Itoa(d.place.Dx()), strconv.Itoa(d.place.Dy()), d.file)
	t.awaitReady(d, "click")
}

func logs() string {
	return filepath.Join(os.Getenv("LOCALAPPDATA"), "IP-KVM OS Services", "logs")
}

// checkEncoders checks that where the processor encodes, the log says of each
// encoder in hardware that it cannot do the size of the display.
func (t *test) checkEncoders() {
	var log strings.Builder
	for _, file := range must(filepath.Glob(filepath.Join(logs(), "*"))) {
		log.Write(must(os.ReadFile(file)))
	}
	if !strings.Contains(log.String(), "encoder=") {
		fail("no log in %s says which encoder ran", logs())
	}
	if !strings.Contains(log.String(), "encoder=openh264") {
		return
	}
	size := t.displays[0].size()
	for _, encoder := range []string{"h264_qsv", "h264_nvenc", "h264_amf"} {
		if !strings.Contains(log.String(), fmt.Sprintf("%s cannot encode %s: ", encoder, size)) {
			fail("the log does not say why %s does not encode %s", encoder, size)
		}
	}
	fmt.Println("ok: the log says why the processor encodes")
}

// stopService asks the service to end, which has no console for a signal, and
// saves its logs.
func (t *test) stopService() error {
	_, err := run(t.service, "--stop")
	return errors.Join(err, os.CopyFS(filepath.Join(t.folder, "logs"), os.DirFS(logs())))
}

func terminate(p *os.Process) error {
	return p.Kill()
}
