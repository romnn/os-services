package main

import (
	"errors"
	"fmt"
	"image"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"

	"github.com/jezek/xgb"
	"github.com/jezek/xgb/xproto"
)

const expectedDisplays = 2

func prepare(folder string) error {
	// pgrep fails when it finds none.
	if _, err := run("pgrep", "-x", "ipkvm-os-servic"); err == nil {
		return errors.New("another instance of the service runs")
	}
	// It logs for each connection that this Xwayland has no file of authority.
	xgb.Logger.SetOutput(io.Discard)
	// The KVMs that the user approved stay as they are.
	return os.Setenv("XDG_CONFIG_HOME", filepath.Join(folder, "config"))
}

var connected = regexp.MustCompile(`(?m)^(\S+) connected (?:primary )?(\d+x\d+\+\d+\+\d+) `)

func findDisplays() ([]display, error) {
	outputs, err := run("xrandr")
	if err != nil {
		return nil, err
	}
	var displays []display
	for _, output := range connected.FindAllStringSubmatch(outputs, -1) {
		var left, top, width, height int
		if _, err := fmt.Sscanf(output[2], "%dx%d+%d+%d", &width, &height, &left, &top); err != nil {
			return nil, fmt.Errorf("xrandr says %q: %w", output[0], err)
		}
		// The service uses the kernel's names, such as card0-DP-1.
		connectors, _ := filepath.Glob("/sys/class/drm/card*-" + output[1])
		if len(connectors) == 0 {
			return nil, fmt.Errorf("the kernel has no connector %s", output[1])
		}
		displays = append(displays, display{
			name:  filepath.Base(connectors[0]),
			place: image.Rect(left, top, left+width, top+height),
		})
	}
	return displays, nil
}

func attach() error {
	if _, err := run("sudo", "modprobe", "vhci-hcd"); err != nil {
		return err
	}
	_, err := run("sudo", "usbip", "attach", "-r", "127.0.0.1", "-b", "1-1")
	return err
}

func pointer() (image.Point, error) {
	x, err := xgb.NewConn()
	if err != nil {
		return image.Point{}, err
	}
	defer x.Close()
	at, err := xproto.QueryPointer(x, xproto.Setup(x).DefaultScreen(x).Root).Reply()
	if err != nil {
		return image.Point{}, err
	}
	return image.Pt(int(at.RootX), int(at.RootY)), nil
}

func (t *test) writeClipboard(text string) {
	t.start(nil, "wl-copy", "--foreground", text)
}

func readClipboard() (string, error) {
	return run("wl-paste", "--no-newline")
}

func openWindows(picture string) (string, error) {
	_, pictureErr := run("grim", picture)
	windows, err := run("swaymsg", "-t", "get_tree")
	return windows, errors.Join(pictureErr, err)
}

// openWindow opens the window of a display in Xwayland, where the test sees its
// place on the desktop.
// The window closes with the test.
func (t *test) openWindow(d display) {
	color := func(hex string) uint32 { return uint32(must(strconv.ParseUint(hex, 16, 32))) }
	x := must(xgb.NewConn())
	screen := xproto.Setup(x).DefaultScreen(x)
	window := must(xproto.NewWindowId(x))
	// It has its size from the start: of the windows of one pixel, sway never showed
	// one in fifty.
	try(xproto.CreateWindowChecked(x, screen.RootDepth, window, screen.Root,
		0, 0, uint16(d.place.Dx()), uint16(d.place.Dy()), 0,
		xproto.WindowClassInputOutput, screen.RootVisual, xproto.CwBackPixel|xproto.CwEventMask,
		[]uint32{color(d.color), xproto.EventMaskButtonPress | xproto.EventMaskKeyPress}).Check())
	try(xproto.MapWindowChecked(x, window).Check())

	// Sway opens a window on any display, and knows this one only after a moment.
	_, output, _ := strings.Cut(d.name, "-")
	fill := fmt.Sprintf("[id=%d] move container to output %s, fullscreen enable", window, output)
	t.await(fmt.Sprintf("the window of this test to fill %s at %v", d.name, d.place), func() (string, bool) {
		if _, err := run("swaymsg", fill); err != nil {
			return err.Error(), false
		}
		size := must(xproto.GetGeometry(x, xproto.Drawable(window)).Reply())
		at := must(xproto.TranslateCoordinates(x, window, screen.Root, 0, 0).Reply())
		left, top := int(at.DstX), int(at.DstY)
		place := image.Rect(left, top, left+int(size.Width), top+int(size.Height))
		return place.String(), place == d.place
	})
	try(os.WriteFile(d.file+".window", []byte("ready for click type\n"), 0o644))
	go takeInput(x, window, d, color(d.next))
}

// takeInput writes down what the window gets, until its connection closes.
func takeInput(x *xgb.Conn, window xproto.Window, d display, next uint32) {
	const enter = 0xff0d
	line := ""
	for {
		event, err := x.WaitForEvent()
		if event == nil && err == nil {
			return
		}
		switch event := event.(type) {
		case xproto.ButtonPressEvent:
			if event.Detail == xproto.ButtonIndex1 {
				_ = os.WriteFile(d.file+".clicked", nil, 0o644)
			}
		case xproto.KeyPressEvent:
			keys, err := xproto.GetKeyboardMapping(x, event.Detail, 1).Reply()
			if err != nil {
				return
			}
			// The numbers of letters, digits and the space are those of ASCII.
			if key := keys.Keysyms[0]; key != enter {
				line += string(rune(key))
				continue
			}
			_ = os.WriteFile(d.file+".typed", []byte(line+"\n"), 0o644)
			xproto.ChangeWindowAttributes(x, window, xproto.CwBackPixel, []uint32{next})
			xproto.ClearArea(x, false, window, 0, 0, 0, 0)
		}
	}
}

// Only the log on Windows says why an encoder is not used.
func (t *test) checkEncoders() {}

// The signal of terminate ends the service.
func (t *test) stopService() error { return nil }

func terminate(p *os.Process) error {
	return p.Signal(syscall.SIGTERM)
}
