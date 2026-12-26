// Standin is a KVM without the hardware, for tests of the service. It plugs
// itself into the computer it runs on, as a USB device that vhci_hcd attaches,
// and plays the KVM's side of PROTOCOL.md with a keyboard and a mouse.
//
// It writes the video that it gets to a file, says on its output what it
// hears, and takes these commands on its input, one on each line:
//
//	show NAME     show the display with this name, one of those in "info"
//	move X Y      move the mouse to this point of the picture, from 0 0 to 1 1
//	click         press the left button
//	type TEXT     type small letters, digits and spaces, then Enter
//	pause         turn the video off, as when no viewer is there
//	resume        turn it on again
//	copy TEXT     set the clipboard
//	paste         get the clipboard
//	run COMMAND   run it in a shell
//	send FILE     send a file
//	replug        pull the plug and put it in again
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
	video, err := os.Create(os.Args[1])
	if err != nil {
		return err
	}
	_, key, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return err
	}
	k := &kvm{key: key, video: video, reach: everywhere}
	say("fingerprint %s", fingerprint(key))
	h, err := plugIn(k)
	if err != nil {
		return err
	}
	commands := bufio.NewScanner(os.Stdin)
	for commands.Scan() {
		if commands.Text() == "replug" {
			h.socket.Close()
			if h, err = plugIn(k); err != nil {
				return err
			}
			continue
		}
		if err := k.obey(commands.Text()); err != nil {
			say("error: %v", err)
		}
	}
	return commands.Err()
}

// say writes a line to the output, for people and for check.sh.
func say(format string, args ...any) {
	fmt.Printf(format+"\n", args...)
}

func (k *kvm) obey(line string) error {
	command, argument, _ := strings.Cut(line, " ")
	if command == "type" {
		return k.typeLine(argument)
	}
	k.mu.Lock()
	defer k.mu.Unlock()
	k.id++
	switch command {
	case "show":
		k.display = argument
		k.tellSettings()
	case "move":
		var x, y float64
		if _, err := fmt.Sscan(argument, &x, &y); err != nil {
			return err
		}
		k.x, k.y = k.reach.X.at(x), k.reach.Y.at(y)
		k.press(0)
	case "click":
		k.press(1)
		k.press(0)
	case "pause", "resume":
		k.turnVideo(command == "resume")
	case "copy":
		k.tell(clipboardSet, k.id, argument)
	case "paste":
		k.tell(clipboardGet, k.id)
	case "run":
		k.command = argument
		k.tell(terminalOpen, k.id, []uint16{0, 0})
	case "send":
		file, err := os.ReadFile(argument)
		if err != nil {
			return err
		}
		k.file = file
		name := filepath.Base(argument)
		k.tell(fileDrop, uint32(1), k.id, uint64(len(file)), uint16(len(name)), name)
	default:
		return fmt.Errorf("no command %q", command)
	}
	return nil
}

// press reports the mouse with these buttons down.
func (k *kvm) press(buttons uint8) {
	report, _ := binary.Append([]byte{buttons}, binary.LittleEndian, []uint16{k.x, k.y})
	k.send(mouse, report)
}

// typeLine types no faster than a person. The kernel drops the keys that a
// busy desktop does not take in time.
func (k *kvm) typeLine(text string) error {
	// The usages of the keys start at 4, in this order.
	const keys = "abcdefghijklmnopqrstuvwxyz1234567890\n\x1b\b\t "
	for _, letter := range text + "\n" {
		key := strings.IndexRune(keys, letter)
		if key < 0 {
			return fmt.Errorf("no key for %q", letter)
		}
		for _, held := range []byte{byte(4 + key), 0} {
			k.send(keyboard, []byte{0, 0, held, 0, 0, 0, 0, 0})
			time.Sleep(20 * time.Millisecond)
		}
	}
	return nil
}
