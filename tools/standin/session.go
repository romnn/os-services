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
	"strings"
	"sync"
)

// The messages of PROTOCOL.md that the stand-in sends or takes: the service in
// the upper half, and the kind in the lower one.
const (
	sessionHello  = 0<<16 | 1
	sessionReady  = 0<<16 | 2
	sessionClose  = 0<<16 | 4
	sessionConfig = 0<<16 | 5
	sessionInfo   = 0<<16 | 6

	videoCapabilities = 1<<16 | 1
	videoConfig       = 1<<16 | 3
	videoStatus       = 1<<16 | 4
	videoFrame        = 1<<16 | 5

	clipboardCapabilities = 2<<16 | 1
	clipboardGet          = 2<<16 | 2
	clipboardContent      = 2<<16 | 3
	clipboardSet          = 2<<16 | 4
	clipboardStatus       = 2<<16 | 5
	clipboardConfig       = 2<<16 | 7

	terminalOpen   = 3<<16 | 2
	terminalOpened = 3<<16 | 3
	terminalInput  = 3<<16 | 4
	terminalOutput = 3<<16 | 5
	terminalExited = 3<<16 | 8

	fileDrop   = 4<<16 | 2
	fileReady  = 4<<16 | 3
	fileChunk  = 4<<16 | 4
	fileCredit = 4<<16 | 5
	fileDone   = 4<<16 | 6
)

const (
	protocolMajor  = 5
	resetSession   = 0x40
	sessionState   = 0x41
	mostInChunk    = 65524
	envelopeLength = 8
	helloLength    = 52
)

// kvm is the KVM's side of the protocol.
type kvm struct {
	key   ed25519.PrivateKey
	video io.Writer

	mu sync.Mutex
	// Sends to the computer over the endpoint with this number.
	send func(endpoint uint32, data []byte)

	// The token of the session, whether the handshake is done, and what came
	// of the next message.
	token  [16]byte
	active bool
	came   []byte
	// The last ID of a request, a shell or a file.
	id uint32

	// The display that the user picked.
	display string
	// Whether the next picture is the first of a stream.
	begins bool
	reach  reach
	// Where the mouse is.
	x, y uint16

	// What the next shell runs.
	command string
	// The file on its way, and how much of it was sent and may be sent.
	file         []byte
	sent, credit uint64
}

// tell sends a message, whose payload is the fields one after the other.
func (k *kvm) tell(kind uint32, fields ...any) {
	var payload []byte
	for _, field := range fields {
		if text, ok := field.(string); ok {
			field = []byte(text)
		}
		payload, _ = binary.Append(payload, binary.LittleEndian, field)
	}
	envelope := []uint32{kind>>16 | kind<<16, uint32(len(payload))}
	message, _ := binary.Append(nil, binary.LittleEndian, envelope)
	k.send(services, append(message, payload...))
}

// control answers a control request of the computer. False refuses it.
func (k *kvm) control(s setup) ([]byte, bool) {
	k.mu.Lock()
	defer k.mu.Unlock()
	if s.Type != 0xc1 {
		return describe(s)
	}
	var phase byte
	switch {
	case s.Value != protocolMajor:
		return nil, false
	case s.Request == resetSession:
		_, _ = rand.Read(k.token[:])
		k.active, k.came = false, nil
	case s.Request == sessionState && k.active:
		phase = 2
	case s.Request == sessionState:
		phase = 1
	default:
		return nil, false
	}
	return concat([]byte("JKV5"), []byte{phase, 0, 0, 0}, k.token[:]), true
}

// hear takes what the computer wrote. Messages do not begin where writes do.
func (k *kvm) hear(written []byte) {
	k.mu.Lock()
	defer k.mu.Unlock()
	k.came = append(k.came, written...)
	for len(k.came) >= envelopeLength {
		service := binary.LittleEndian.Uint16(k.came)
		kind := binary.LittleEndian.Uint16(k.came[2:])
		end := envelopeLength + int(binary.LittleEndian.Uint32(k.came[4:]))
		if len(k.came) < end {
			return
		}
		payload := k.came[envelopeLength:end]
		k.came = k.came[end:]
		k.take(uint32(service)<<16|uint32(kind), payload)
	}
}

func (k *kvm) take(kind uint32, payload []byte) {
	number := func(at int) uint32 { return binary.LittleEndian.Uint32(payload[at:]) }
	switch kind {
	case sessionHello:
		if len(payload) != helloLength || !bytes.Equal(payload[4:20], k.token[:]) {
			say("the hello is not for this session")
			return
		}
		k.active = true
		k.tell(sessionReady, ready(k.key, payload))
		k.tellSettings()
	case sessionClose:
		k.active = false
		say("session closed, reason %d", payload[0])
	case sessionInfo:
		say("info %s", payload)

	case videoCapabilities:
		say("video offered, codecs %d", number(0))
		if number(0) != 0 {
			k.turnVideo(true)
		}
	case videoStatus:
		k.begins = payload[3] == 1
		say("video on=%d size %dx%d error %d", payload[0], number(4), number(8), number(28))
	case videoFrame:
		k.picture(number(8), payload[12:])

	case clipboardCapabilities:
		say("clipboard offered, flags %d", number(0))
		k.tell(clipboardConfig, uint8(1))
	case clipboardStatus:
		say("clipboard set, status %d", payload[4])
	case clipboardContent:
		say("clipboard status %d text %q", payload[4], payload[8:])

	case terminalOpened:
		say("shell opened, status %d", payload[4])
		k.tell(terminalInput, number(0), k.command+"\n")
	case terminalOutput:
		say("shell says %q", payload[4:])
	case terminalExited:
		say("shell ended, reason %d", payload[4])

	case fileReady:
		k.sent, k.credit = 0, uint64(number(4))
		k.sendFile(number(0))
	case fileCredit:
		k.credit += uint64(number(4))
		k.sendFile(number(0))
	case fileDone:
		say("file status %d at %s", payload[4], payload[8:])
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

func (k *kvm) tellSettings() {
	settings, _ := json.Marshal(map[string]any{
		"terminal_enabled": true,
		"files_enabled":    true,
		"capture_display":  k.display,
	})
	k.tell(sessionConfig, settings)
}

// turnVideo asks for H.264 at the bitrate and the frame rate of the computer's
// choice, from a display of 1920x1080 beside its other ones.
func (k *kvm) turnVideo(on bool) {
	const extend, h264 = uint8(1), uint8(0)
	k.tell(videoConfig, on, extend, h264, uint8(0), []uint32{1920, 1080, 0, 0})
}

func (k *kvm) picture(flags uint32, unit []byte) {
	_, _ = k.video.Write(unit)
	if k.begins {
		k.begins = false
		say("stream begins, flags %d", flags)
	}
	if now := reachOf(unit); now != k.reach {
		k.reach = now
		say("mouse x %d-%d y %d-%d", now.X.First, now.X.Last, now.Y.First, now.Y.Last)
	}
}

func (k *kvm) sendFile(id uint32) {
	for may := min(k.credit, uint64(len(k.file))); k.sent < may; {
		end := min(may, k.sent+mostInChunk)
		k.tell(fileChunk, id, k.sent, k.file[k.sent:end])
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

// at is the position for a point of the picture, as jetkvm-desktop rounds it.
func (s span) at(fraction float64) uint16 {
	return uint16(math.Round(float64(s.First) + fraction*float64(s.Last-s.First)))
}
