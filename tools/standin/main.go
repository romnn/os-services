// Standin is a KVM without the hardware, for tests of the service. It plugs
// itself into the computer it runs on, as a USB device that vhci_hcd attaches,
// and plays the KVM's side of PROTOCOL.md with a keyboard and a mouse.
//
// It writes the video that it gets to a file, which begins again with each
// stream, says on its output what it gets, and takes these commands on its
// input, one on each line:
//
//	show NAME     turn the video on, from the display with this name
//	move X Y      move the mouse to this point of the picture, in percent
//	click         press the left button
//	type TEXT     type small letters, digits and spaces, then Enter
//	slow MBIT     pass on only so many Mbit/s to the viewer, or 0 for all
//	ages          say how old the pictures were at the viewer since the last time
//	pause         turn the video off, as when no viewer is there
//	copy TEXT     set the clipboard
//	paste         get the clipboard
//	run COMMAND   run it in a shell
//	send FILE     send a file
//
// check.sh runs a whole session with it.
package main

import (
	"bufio"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/binary"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "standin:", err)
		os.Exit(1)
	}
}

func run() error {
	if len(os.Args) != 2 {
		return fmt.Errorf("usage: standin VIDEO, a file for the H.264 stream")
	}
	video, err := os.OpenFile(os.Args[1], os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return err
	}
	_, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return err
	}
	h, err := plugIn()
	if err != nil {
		return err
	}
	report("fingerprint %s", fingerprint(key))
	k := &kvm{host: h, key: key, video: video, reach: everywhere}
	go func() { report("unplugged: %v", h.serve(k)) }()
	commands := bufio.NewScanner(os.Stdin)
	for commands.Scan() {
		if err := k.execute(commands.Text()); err != nil {
			report("error: %v", err)
		}
	}
	return commands.Err()
}

// report writes a line to the output, for people and for check.sh.
func report(format string, args ...any) {
	fmt.Printf(format+"\n", args...)
}

func (k *kvm) execute(line string) error {
	command, argument, _ := strings.Cut(line, " ")
	if command == "type" {
		return k.typeLine(argument)
	}
	k.host.mu.Lock()
	defer k.host.mu.Unlock()
	k.id++
	switch command {
	case "show":
		k.display = argument
		k.sendSettings()
		k.turnVideo(true)
	case "move":
		var x, y float64
		if _, err := fmt.Sscan(argument, &x, &y); err != nil {
			return err
		}
		k.x, k.y = k.reach.X.at(x/100), k.reach.Y.at(y/100)
		k.press(0)
	case "click":
		k.press(1)
		k.press(0)
	case "slow":
		if _, err := fmt.Sscan(argument, &k.line.rate); err != nil {
			return err
		}
	case "ages":
		k.line.report()
	case "pause":
		k.turnVideo(false)
	case "copy":
		k.sendMessage(clipboardSet, k.id, argument)
	case "paste":
		k.sendMessage(clipboardGet, k.id)
	case "run":
		k.command = argument
		k.sendMessage(terminalOpen, k.id, []uint16{0, 0})
	case "send":
		file, err := os.ReadFile(argument)
		if err != nil {
			return err
		}
		k.file = file
		name := filepath.Base(argument)
		k.sendMessage(fileDrop, uint32(1), k.id, uint64(len(file)), uint16(len(name)), name)
	default:
		return fmt.Errorf("no command %q", command)
	}
	return nil
}

// press reports the mouse with these buttons down.
func (k *kvm) press(buttons uint8) {
	bytes, _ := binary.Append([]byte{buttons}, binary.LittleEndian, []uint16{k.x, k.y})
	k.host.send(mouse, bytes)
}

// typeLine holds each key for a moment, as a person does. Of a line that came
// all at once, a busy computer lost keys.
func (k *kvm) typeLine(text string) error {
	// The usages of the keys start at 4, in this order.
	const keys = "abcdefghijklmnopqrstuvwxyz1234567890\n\x1b\b\t "
	for _, letter := range text + "\n" {
		key := strings.IndexRune(keys, letter)
		if key < 0 {
			return fmt.Errorf("no key for %q", letter)
		}
		for _, held := range []byte{byte(4 + key), 0} {
			k.host.mu.Lock()
			k.host.send(keyboard, []byte{0, 0, held, 0, 0, 0, 0, 0})
			k.host.mu.Unlock()
			time.Sleep(20 * time.Millisecond)
		}
	}
	return nil
}
