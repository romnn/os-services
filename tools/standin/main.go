//go:build linux || windows

// Standin runs a whole session of the service in its KVM mode without a KVM,
// and says whether it passed:
//
//	standin SERVICE FOLDER
//
// It is the KVM itself: a USB device that usbip attaches to the computer it runs
// on, which plays the KVM's side of PROTOCOL.md with a keyboard and a mouse.
// The new FOLDER then has the logs, the last video, and the last picture of each
// display.
// CI runs it after each build, on Linux in the virtual machine that machine.sh
// makes.
//
// Run it only in a virtual machine, as the user of its desktop: it takes the mouse,
// the keyboard and the clipboard.
// The displays are not turned, and do not overlap.
// It needs ffmpeg and usbip.
//
//   - On Linux, the desktop is sway with Xwayland.
//     It has exactly two displays, which are not scaled.
//     SERVICE needs its --install-linux-access, and the stand-in needs sudo without
//     a password, xrandr, wl-clipboard and grim.
//   - On Windows, it runs as an administrator, with the usbip of usbip-win2 and the
//     program of window.cs in the PATH.
//     The program of desktop.cs starts it on a desktop of its own, where no window
//     of the user's covers the test's.
package main

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime/debug"
	"strings"
	"syscall"
	"time"
)

// limit is how long the test waits for anything.
const limit = time.Minute

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: standin SERVICE FOLDER, a new one for the logs")
		os.Exit(2)
	}
	if err := testService(os.Args[1], os.Args[2]); err != nil {
		fmt.Printf("FAILED: %v. The logs are in %s.\n", err, os.Args[2])
		os.Exit(1)
	}
	fmt.Println("PASSED")
}

// test is one session, and what it needs.
type test struct {
	service, folder string
	// The service's settings, which are the user's on Windows.
	settings string
	displays []display
	kvm      *kvm
	log      *journal
	started  []*process
}

func testService(service, folder string) (err error) {
	t := &test{}
	if t.service, err = filepath.Abs(service); err != nil {
		return err
	}
	if t.folder, err = filepath.Abs(folder); err != nil {
		return err
	}
	if err := os.Mkdir(t.folder, 0o755); err != nil {
		return err
	}
	if err := prepare(t.folder); err != nil {
		return err
	}
	config, err := os.UserConfigDir()
	if err != nil {
		return err
	}
	t.settings = filepath.Join(config, "ipkvm-os-services", "config.toml")
	if _, err := os.Stat(t.settings); !errors.Is(err, fs.ErrNotExist) {
		return fmt.Errorf("%s is there already", t.settings)
	}
	// The desktop says which displays there are, and where.
	// The service is tested.
	if t.displays, err = findDisplays(); err != nil {
		return err
	}
	if len(t.displays) != expectedDisplays {
		return fmt.Errorf("this needs %d displays, and there are %d", expectedDisplays, len(t.displays))
	}
	if t.log, err = newJournal(filepath.Join(t.folder, "standin.log")); err != nil {
		return err
	}
	video, err := os.Create(filepath.Join(t.folder, "video.h264"))
	if err != nil {
		return err
	}
	_, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return err
	}
	listener, err := net.Listen("tcp", "127.0.0.1:3240")
	if err != nil {
		return err
	}
	t.kvm = &kvm{host: &host{}, log: t.log, key: key, video: video, reach: everywhere}

	defer func() {
		if broken := recover(); broken != nil {
			if failed, ok := broken.(failure); ok {
				err = failed.error
			} else {
				err = fmt.Errorf("the test broke: %v\n%s", broken, debug.Stack())
			}
			// Something on the desktop can be the reason, such as a window over the one
			// of this test.
			t.recordDesktop()
			// The KVM can still be approved.
			_, _ = run(t.service, "--forget-kvm", fingerprint(t.kvm.key))
		}
		if ended := t.end(); err == nil {
			err = ended
		}
	}()
	interrupts := make(chan os.Signal, 1)
	signal.Notify(interrupts, os.Interrupt, syscall.SIGTERM)
	go func() { t.log.fault("the test got the signal %v", <-interrupts) }()
	go t.kvm.play(listener)
	t.session()
	return nil
}

// failure is an error that ends the session.
type failure struct{ error }

// fail ends the session from wherever it is, as testing.T does. testService
// recovers from it.
func fail(format string, args ...any) {
	panic(failure{fmt.Errorf(format, args...)})
}

func try(err error) {
	if err != nil {
		fail("%w", err)
	}
}

func must[T any](value T, err error) T {
	try(err)
	return value
}

// await looks again and again until it is done.
// If that takes too long, the session fails with what it waited for and what it saw
// instead.
func (t *test) await(wanted string, look func() (seen string, done bool)) {
	for deadline := time.Now().Add(limit); ; time.Sleep(100 * time.Millisecond) {
		// An error counts at any time, such as an end of the session or of the video
		// that nobody asked for.
		try(t.log.firstFault())
		seen, done := look()
		if done {
			return
		}
		if time.Now().After(deadline) {
			fail("waited %v for %s, and saw %s", limit, wanted, seen)
		}
	}
}

// run waits until a program ends, and says what it wrote to its output.
func run(name string, args ...string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), limit)
	defer cancel()
	command := exec.CommandContext(ctx, name, args...)
	// A child of the program can keep the output open.
	command.WaitDelay = time.Second
	output, err := command.Output()
	if err != nil {
		var complaint []byte
		if exit := (*exec.ExitError)(nil); errors.As(err, &exit) {
			complaint = exit.Stderr
		}
		err = fmt.Errorf("%s %s: %w %s", filepath.Base(name), strings.Join(args, " "), errors.Join(err, ctx.Err()), complaint)
	}
	return string(output), err
}

// process is a program that runs beside the test.
type process struct {
	*exec.Cmd
	ended chan struct{}
}

// start runs a program until the test ends.
// Without an output, what it says is lost.
func (t *test) start(output io.Writer, name string, args ...string) {
	p := &process{exec.Command(name, args...), make(chan struct{})}
	p.Stdout, p.Stderr = output, output
	try(p.Start())
	t.started = append(t.started, p)
	go func() {
		_ = p.Wait()
		close(p.ended)
	}()
}

// end ends what the test started, and takes back what it changed for the user.
// It is an error if something did not end by itself, or is left behind.
func (t *test) end() error {
	t.log.report("the test ends")
	err := t.stopService()
	for _, p := range t.running() {
		_ = terminate(p.Process)
	}
	for deadline := time.Now().Add(limit); len(t.running()) > 0 && time.Now().Before(deadline); {
		time.Sleep(100 * time.Millisecond)
	}
	for _, p := range t.running() {
		err = errors.Join(err, fmt.Errorf("%s did not end when it was asked to", filepath.Base(p.Path)))
		_ = p.Process.Kill()
		<-p.ended
	}
	if left := os.Remove(t.settings); !errors.Is(left, fs.ErrNotExist) {
		err = errors.Join(err, left)
	}
	return err
}

func (t *test) running() (running []*process) {
	for _, p := range t.started {
		select {
		case <-p.ended:
		default:
			running = append(running, p)
		}
	}
	return running
}

// recordDesktop saves a picture of the desktop, and which windows are open.
func (t *test) recordDesktop() {
	windows, err := openWindows(filepath.Join(t.folder, "desktop.png"))
	if err != nil {
		windows += err.Error() + "\n"
	}
	_ = os.WriteFile(filepath.Join(t.folder, "desktop.txt"), []byte(windows), 0o644)
}
