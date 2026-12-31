//go:build linux || windows

package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"image"
	"io"
	"math"
	"net"
	"os"
	"runtime/debug"
	"strings"
	"time"
)

// messageID is how the envelope in PROTOCOL.md names a message.
type messageID struct{ Service, Kind uint16 }

type envelope struct {
	ID     messageID
	Length uint32
}

const envelopeLength = 8

// The messages that the stand-in sends or takes.
var (
	sessionHello  = messageID{0, 1}
	sessionReady  = messageID{0, 2}
	sessionClose  = messageID{0, 4}
	sessionConfig = messageID{0, 5}
	sessionInfo   = messageID{0, 6}

	videoCapabilities = messageID{1, 1}
	videoConfig       = messageID{1, 3}
	videoStatus       = messageID{1, 4}
	videoFrame        = messageID{1, 5}

	clipboardCapabilities = messageID{2, 1}
	clipboardGet          = messageID{2, 2}
	clipboardContent      = messageID{2, 3}
	clipboardSet          = messageID{2, 4}
	clipboardStatus       = messageID{2, 5}
	clipboardConfig       = messageID{2, 7}

	terminalCapabilities = messageID{3, 1}
	terminalOpen         = messageID{3, 2}
	terminalOpened       = messageID{3, 3}
	terminalInput        = messageID{3, 4}
	terminalOutput       = messageID{3, 5}
	terminalExited       = messageID{3, 8}

	fileDrop   = messageID{4, 2}
	fileReady  = messageID{4, 3}
	fileChunk  = messageID{4, 4}
	fileCredit = messageID{4, 5}
	fileDone   = messageID{4, 6}
)

const (
	protocolMajor = 5
	resetSession  = 0x40
	sessionState  = 0x41
	mostInChunk   = 65524
	helloLength   = 52
)

// kvm is the KVM's side of the protocol.
type kvm struct {
	host *host
	log  *journal
	key  ed25519.PrivateKey
	// The current stream, from its first picture on.
	video *os.File

	token [16]byte
	// Whether the handshake is done, whether the computer then opened the
	// session, and whether the user wants it to end.
	active, open, forgotten bool
	// The bytes of the messages that are not complete.
	received []byte
	// The last ID of a request, a shell or a file.
	id uint32

	// The display that the user picked, and whether its video shall play.
	display string
	playing bool
	// Whether the next picture is the first of a stream.
	begins bool
	reach  reach
	// Where the mouse is.
	x, y uint16

	// What the next shell runs, what it said, and how often it asked for the
	// place of the cursor.
	command string
	output  []byte
	asked   int
	// The file on its way, and how much of it was sent and may be sent.
	file         []byte
	sent, credit uint64
}

// play is the KVM from when usbip attaches it.
// The computer has it until the test ends, so an end before that is an error.
func (k *kvm) play(listener net.Listener) {
	defer func() {
		if broken := recover(); broken != nil {
			k.log.fault("the stand-in broke: %v\n%s", broken, debug.Stack())
		}
	}()
	if err := k.host.plugIn(listener); err != nil {
		k.log.fault("not plugged in: %v", err)
		return
	}
	k.log.fault("unplugged: %v", k.host.serve(k))
}

// sendMessage sends the fields one after the other as the payload.
func (k *kvm) sendMessage(id messageID, fields ...any) {
	var payload []byte
	for _, field := range fields {
		if text, ok := field.(string); ok {
			field = []byte(text)
		}
		var err error
		if payload, err = binary.Append(payload, binary.LittleEndian, field); err != nil {
			panic(err)
		}
	}
	message, _ := binary.Append(nil, binary.LittleEndian, envelope{id, uint32(len(payload))})
	k.host.send(services, append(message, payload...))
}

// control answers a control request of the computer. False refuses it.
func (k *kvm) control(s setup) ([]byte, bool) {
	if s.Type != 0xc1 {
		return describe(s)
	}
	var phase byte
	switch {
	case s.Value != protocolMajor:
		return nil, false
	case s.Request == resetSession:
		if k.active {
			k.log.fault("the session began again without an end")
		}
		k.open = false
		_, _ = rand.Read(k.token[:])
		k.active, k.received, k.host.data[services] = false, nil, nil
	case s.Request == sessionState && k.active:
		phase = 2
	case s.Request == sessionState:
		phase = 1
	default:
		return nil, false
	}
	return concat([]byte("JKV5"), []byte{phase, 0, 0, 0}, k.token[:]), true
}

// receive takes what the computer wrote. Messages do not begin where writes do.
func (k *kvm) receive(written []byte) {
	k.received = append(k.received, written...)
	for len(k.received) >= envelopeLength {
		var e envelope
		_, _ = binary.Decode(k.received, binary.LittleEndian, &e)
		end := envelopeLength + int(e.Length)
		if len(k.received) < end {
			return
		}
		payload := k.received[envelopeLength:end]
		k.received = k.received[end:]
		k.handle(e.ID, payload)
	}
}

func (k *kvm) handle(id messageID, payload []byte) {
	number := func(at int) uint32 { return binary.LittleEndian.Uint32(payload[at:]) }
	switch id {
	case sessionHello:
		if len(payload) != helloLength || !bytes.Equal(payload[4:20], k.token[:]) {
			k.log.report("the hello is not for this session")
			return
		}
		k.active = true
		k.sendMessage(sessionReady, ready(k.key, payload))
		k.sendSettings()
	case sessionClose:
		k.log.report("session closed, reason %d", payload[0])
		if k.open && !k.forgotten {
			k.log.fault("the session ended, which nobody asked for")
		}
		k.active, k.open, k.forgotten = false, false, false
	case sessionInfo:
		k.open = true
		k.log.report("info %s", payload)

	case videoCapabilities:
		k.log.report("video offered, codecs %d", number(0))
		if number(0) == 0 {
			k.log.fault("the computer took its video back")
			return
		}
		// The computer ends the session without an answer.
		k.turnVideo(k.playing)
	case videoStatus:
		k.begins = payload[3] == 1
		on, failure := payload[0] == 1, number(28)
		k.log.report("video on=%t size %dx%d at %d fps", on, number(4), number(8), number(12))
		if failure != 0 || k.playing && !on {
			k.log.fault("the video ended, or did not begin: %d", failure)
		}
	case videoFrame:
		k.picture(number(8), payload[12:])

	case clipboardCapabilities:
		k.log.report("clipboard offered, flags %d", number(0))
		k.sendMessage(clipboardConfig, uint8(1))
	case clipboardStatus:
		k.log.report("clipboard set, status %d", payload[4])
	case clipboardContent:
		k.log.report("clipboard status %d text %q", payload[4], payload[8:])

	case terminalCapabilities:
		k.log.report("shell offered, flags %d", number(0))
	case terminalOpened:
		k.log.report("shell opened, status %d", payload[4])
		k.sendMessage(terminalInput, number(0), k.command+"\r")
		k.output, k.asked = nil, 0
	case terminalOutput:
		// A message can end anywhere in the output.
		k.output = append(k.output, payload[4:]...)
		k.log.report("shell said %q", k.output)
		// PowerShell waits until the terminal says where its cursor is.
		for ; k.asked < bytes.Count(k.output, []byte("\x1b[6n")); k.asked++ {
			k.sendMessage(terminalInput, number(0), "\x1b[1;1R")
		}
	case terminalExited:
		k.log.report("shell ended, reason %d", payload[4])

	case fileReady:
		k.sent, k.credit = 0, uint64(number(4))
		k.sendFile(number(0))
	case fileCredit:
		k.credit += uint64(number(4))
		k.sendFile(number(0))
	case fileDone:
		k.log.report("file status %d at %s", payload[4], payload[8:])
	}
}

// ready is the payload that answers a hello, signed with the KVM's key.
func ready(key ed25519.PrivateKey, hello []byte) []byte {
	const context = "IP-KVM OS Services session.ready v5"
	signed := concat([]byte{protocolMajor, 0, 0, 0}, hello[4:20], key.Public().(ed25519.PublicKey))
	return append(signed, ed25519.Sign(key, concat([]byte(context), hello, signed))...)
}

// fingerprint is how a user knows the KVM.
func fingerprint(key ed25519.PrivateKey) string {
	digest := sha256.Sum256(key.Public().(ed25519.PublicKey))
	return strings.ReplaceAll(fmt.Sprintf("% X", digest[:8]), " ", ":")
}

func (k *kvm) sendSettings() {
	settings, _ := json.Marshal(map[string]any{
		"terminal_enabled": true,
		"files_enabled":    true,
		"capture_display":  k.display,
	})
	k.sendMessage(sessionConfig, settings)
}

// turnVideo asks for H.264 at the bitrate and the frame rate of the computer's
// choice, from a display of 1920x1080 beside its other ones.
func (k *kvm) turnVideo(on bool) {
	k.playing = on
	const extend, h264 = uint8(1), uint8(0)
	k.sendMessage(videoConfig, on, extend, h264, uint8(0), []uint32{1920, 1080, 0, 0})
}

// The next ones are what a user does at the KVM.
// Each needs the lock of the host, but typeLine, which takes it for each key.

// show turns the video on, from the display with this name.
func (k *kvm) show(display string) {
	k.display = display
	k.sendSettings()
	k.turnVideo(true)
}

// pause turns the video off, as when no viewer is there.
func (k *kvm) pause() {
	k.turnVideo(false)
}

// move moves the mouse to this point of the picture, in percent.
func (k *kvm) move(percent image.Point) {
	k.x, k.y = k.reach.X.at(float64(percent.X)/100), k.reach.Y.at(float64(percent.Y)/100)
	k.press(0)
}

func (k *kvm) click() {
	k.press(1)
	k.press(0)
}

// press reports the mouse with these buttons down.
func (k *kvm) press(buttons uint8) {
	bytes, _ := binary.Append([]byte{buttons}, binary.LittleEndian, []uint16{k.x, k.y})
	k.host.send(mouse, bytes)
}

// typeLine types small letters, digits and spaces, then Enter.
// It holds each key for a moment, as a person does.
// Of a line that came all at once, a busy computer lost keys.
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

// copy sets the clipboard of the computer.
func (k *kvm) copy(text string) {
	k.id++
	k.sendMessage(clipboardSet, k.id, text)
}

// paste gets the clipboard of the computer.
func (k *kvm) paste() {
	k.id++
	k.sendMessage(clipboardGet, k.id)
}

// run runs a command in a shell.
func (k *kvm) run(command string) {
	k.id++
	k.command = command
	k.sendMessage(terminalOpen, k.id, []uint16{0, 0})
}

// drop sends a file with this name.
func (k *kvm) drop(name string, file []byte) {
	k.id++
	k.file = file
	k.sendMessage(fileDrop, uint32(1), k.id, uint64(len(file)), uint16(len(name)), name)
}

// forget lets the session end, which is an error otherwise.
func (k *kvm) forget() {
	k.forgotten = true
}

func (k *kvm) picture(flags uint32, unit []byte) {
	if k.begins {
		k.begins = false
		_ = k.video.Truncate(0)
		_, _ = k.video.Seek(0, io.SeekStart)
		k.log.report("stream begins, flags %d", flags)
	}
	if _, err := k.video.Write(unit); err != nil {
		k.log.fault("%v", err)
	}
	if now := reachOf(unit); now != k.reach {
		k.reach = now
		k.log.report("mouse x %d-%d y %d-%d", now.X.First, now.X.Last, now.Y.First, now.Y.Last)
	}
}

// sendFile sends as much of the file as the computer takes now.
func (k *kvm) sendFile(id uint32) {
	for may := min(k.credit, uint64(len(k.file))); k.sent < may; {
		end := min(may, k.sent+mostInChunk)
		k.sendMessage(fileChunk, id, k.sent, k.file[k.sent:end])
		k.sent = end
	}
}

// reach is the positions of the mouse that reach the display in a picture.
type reach struct{ X, Y span }

type span struct{ First, Last uint16 }

const last = 32767

var everywhere = reach{span{0, last}, span{0, last}}

// The UUID of the message in the video that names them.
var reachID = []byte("\x6b\x1e\x0f\x5d\x52\xa7\x4c\x39\x9d\x84\x2f\xc6\x71\xe8\x3a\x95")

func reachOf(unit []byte) reach {
	at := bytes.Index(unit, reachID)
	if at < 0 {
		return everywhere
	}
	var r reach
	if _, err := binary.Decode(unit[at+len(reachID):], binary.BigEndian, &r); err != nil {
		return everywhere
	}
	// The highest bit only keeps zero bytes out of the stream.
	for _, position := range []*uint16{&r.X.First, &r.X.Last, &r.Y.First, &r.Y.Last} {
		*position &= last
	}
	return r
}

// at is the position after this fraction of the span, to the nearest one.
func (s span) at(fraction float64) uint16 {
	return uint16(math.Round(float64(s.First) + fraction*float64(s.Last-s.First)))
}
