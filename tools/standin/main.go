// Standin is a KVM without the hardware, for tests of the service. It is a USB
// device that usbip attaches to the computer it runs on, and plays the KVM's
// side of PROTOCOL.md with a keyboard and a mouse.
//
// It writes the video that it gets to a file, which begins again with each
// stream, says on its output what it gets, and takes these commands on its
// input, one on each line:
//
//	show NAME     turn the video on, from the display with this name
//	move X Y      move the mouse to this point of the picture, in percent
//	click         press the left button
//	type TEXT     type small letters, digits and spaces, then Enter
//	pause         turn the video off, as when no viewer is there
//	copy TEXT     set the clipboard
//	paste         get the clipboard
//	run COMMAND   run it in a shell
//	send FILE     send a file
//	forget        let the session end, which is an error otherwise
//
// check.sh runs a whole session with it.
package main

import (
	"bufio"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/binary"
	"fmt"
	"net"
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
	listener, err := net.Listen("tcp", "127.0.0.1:3240")
	if err != nil {
		return err
	}
	report("fingerprint %s", fingerprint(key))
	h, err := plugIn(listener)
	if err != nil {
		return err
	}
	k := &kvm{host: h, key: key, video: video, reach: everywhere}
	go func() { report("error: unplugged: %v", h.serve(k)) }()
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
	case "forget":
		k.forgotten = true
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
