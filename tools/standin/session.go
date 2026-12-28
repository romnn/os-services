package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"os"
	"strings"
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
			report("error: the session began again without an end")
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
			report("the hello is not for this session")
			return
		}
		k.active = true
		k.sendMessage(sessionReady, ready(k.key, payload))
		k.sendSettings()
	case sessionClose:
		report("session closed, reason %d", payload[0])
		if k.open && !k.forgotten {
			report("error: the session ended, which nobody asked for")
		}
		k.active, k.open, k.forgotten = false, false, false
	case sessionInfo:
		k.open = true
		report("info %s", payload)

	case videoCapabilities:
		report("video offered, codecs %d", number(0))
		if number(0) == 0 {
			report("error: the computer took its video back")
			return
		}
		// The computer ends the session without an answer.
		k.turnVideo(k.playing)
	case videoStatus:
		k.begins = payload[3] == 1
		on, failure := payload[0] == 1, number(28)
		report("video on=%t size %dx%d at %d fps", on, number(4), number(8), number(12))
		if failure != 0 || k.playing && !on {
			report("error: the video ended, or did not begin: %d", failure)
		}
	case videoFrame:
		k.picture(number(8), payload[12:])

	case clipboardCapabilities:
		report("clipboard offered, flags %d", number(0))
		k.sendMessage(clipboardConfig, uint8(1))
	case clipboardStatus:
		report("clipboard set, status %d", payload[4])
	case clipboardContent:
		report("clipboard status %d text %q", payload[4], payload[8:])

	case terminalCapabilities:
		report("shell offered, flags %d", number(0))
	case terminalOpened:
		report("shell opened, status %d", payload[4])
		k.sendMessage(terminalInput, number(0), k.command+"\r")
		k.output, k.asked = nil, 0
	case terminalOutput:
		// A message can end anywhere in the output.
		k.output = append(k.output, payload[4:]...)
		report("shell said %q", k.output)
		// PowerShell waits until the terminal says where its cursor is.
		for ; k.asked < bytes.Count(k.output, []byte("\x1b[6n")); k.asked++ {
			k.sendMessage(terminalInput, number(0), "\x1b[1;1R")
		}
	case terminalExited:
		report("shell ended, reason %d", payload[4])

	case fileReady:
		k.sent, k.credit = 0, uint64(number(4))
		k.sendFile(number(0))
	case fileCredit:
		k.credit += uint64(number(4))
		k.sendFile(number(0))
	case fileDone:
		report("file status %d at %s", payload[4], payload[8:])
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

func (k *kvm) picture(flags uint32, unit []byte) {
	if k.begins {
		k.begins = false
		_ = k.video.Truncate(0)
		_, _ = k.video.Seek(0, io.SeekStart)
		report("stream begins, flags %d", flags)
	}
	if _, err := k.video.Write(unit); err != nil {
		report("error: %v", err)
	}
	if now := reachOf(unit); now != k.reach {
		k.reach = now
		report("mouse x %d-%d y %d-%d", now.X.First, now.X.Last, now.Y.First, now.Y.Last)
	}
}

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
