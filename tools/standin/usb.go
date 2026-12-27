package main

import (
	"bufio"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"slices"
	"sync"
	"syscall"
	"time"
	"unicode/utf16"
)

// The numbers of the endpoints. The keyboard and the mouse have one to the
// computer, and OS Services one in each direction.
const (
	keyboard = 1
	mouse    = 2
	services = 3
)

// A report of the keyboard is one of the boot protocol: a byte of modifiers,
// an empty one, and six keys.
var keyboardReport = []byte{
	0x05, 0x01, 0x09, 0x06, 0xa1, 0x01,
	0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
	0x75, 0x08, 0x95, 0x01, 0x81, 0x01,
	0x19, 0x00, 0x29, 0x65, 0x25, 0x65, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00,
	0xc0,
}

// A report of the mouse is a byte of three buttons, then x and y from 0 to
// 32767.
var mouseReport = []byte{
	0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00,
	0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x81, 0x02,
	0x75, 0x05, 0x95, 0x01, 0x81, 0x01,
	0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02,
	0xc0, 0xc0,
}

// USB 2.0, and the ID 1209:0001, which is free for tests.
var device = []byte{18, 1, 0, 2, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0, 1, 0, 1, 0, 1}

const product = "Stand-in KVM"

var configuration = concat(
	// The length in the third and fourth byte is filled in below.
	[]byte{9, 2, 0, 0, 3, 1, 0, 0x80, 50},
	hidInterface(0, keyboardReport), endpoint(0x80|keyboard, 3, 8),
	hidInterface(1, mouseReport), endpoint(0x80|mouse, 3, 8),
	[]byte{9, 4, 2, 0, 2, 0xff, 0x4a, 0x01, 0},
	endpoint(services, 2, 512), endpoint(0x80|services, 2, 512),
)

func init() {
	binary.LittleEndian.PutUint16(configuration[2:], uint16(len(configuration)))
}

func hidInterface(number byte, report []byte) []byte {
	return []byte{
		9, 4, number, 0, 1, 3, 0, 0, 0,
		9, 0x21, 0x11, 0x01, 0, 1, 0x22, byte(len(report)), 0,
	}
}

func endpoint(address, kind byte, packet uint16) []byte {
	return []byte{7, 5, address, kind, byte(packet), byte(packet >> 8), 4}
}

func concat(parts ...[]byte) (all []byte) {
	for _, part := range parts {
		all = append(all, part...)
	}
	return all
}

// setup is a control request.
type setup struct {
	Type, Request        uint8
	Value, Index, Length uint16
}

// describe answers the requests that every device gets. False refuses one.
func describe(s setup) ([]byte, bool) {
	report := [][]byte{keyboardReport, mouseReport}
	switch {
	case s.Type == 0x80 && s.Request == 6 && s.Value == 0x100:
		return device, true
	case s.Type == 0x80 && s.Request == 6 && s.Value == 0x200:
		return configuration, true
	case s.Type == 0x80 && s.Request == 6 && s.Value == 0x300: // the languages
		return []byte{4, 3, 0x09, 0x04}, true
	case s.Type == 0x80 && s.Request == 6 && s.Value == 0x301:
		text, _ := binary.Append(nil, binary.LittleEndian, utf16.Encode([]rune(product)))
		return append([]byte{byte(2 + len(text)), 3}, text...), true
	case s.Type == 0x81 && s.Request == 6 && s.Value == 0x2200 && int(s.Index) < len(report):
		return report[s.Index], true
	// The computer sets the configuration, and the idle rate and the lights of
	// the keyboard.
	case s.Type == 0x00 && s.Request == 9, s.Type == 0x21 && (s.Request == 9 || s.Request == 10):
		return nil, true
	}
	return nil, false
}

// The messages of USB/IP have 48 bytes, before any data. The kernel describes
// them in Documentation/usb/usbip_protocol.rst.
type (
	urb struct {
		Command, Sequence, Device, In, Endpoint uint32
		// The flags of a transfer, or the sequence number of the one to end.
		Flags                                 uint32
		Length, StartFrame, Packets, Interval uint32
		Setup                                 [8]byte
	}
	urbResult struct {
		Command, Sequence, Device, In, Endpoint uint32
		Status                                  int32
		Length                                  uint32
		_                                       [20]byte
	}
)

// The commands of these messages. Every other one of the host submits a transfer.
const (
	unlink    = 2
	submitted = 3
	unlinked  = 4
)

// host is the USB host of this computer, the kernel's vhci_hcd. It speaks
// USB/IP with the device over a socket.
type host struct {
	socket *os.File
	// Held while a transfer or a command is worked on, by all of the stand-in.
	mu sync.Mutex
	// What waits on each endpoint to the computer: reads for data, or data for
	// a read, but never both.
	reads [4][]urb
	data  [4][][]byte
	// The writes that wait until the KVM reads again.
	late []uint32
}

// plugIn attaches a USB device to this computer, until the program ends.
func plugIn() (*host, error) {
	ends, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		return nil, err
	}
	defer syscall.Close(ends[1])
	// The port 0, a device ID of our own choice, and high speed.
	attach := fmt.Sprintf("0 %d 1 3", ends[1])
	err = os.WriteFile("/sys/devices/platform/vhci_hcd.0/attach", []byte(attach), 0)
	if err != nil {
		return nil, fmt.Errorf("%w (this needs root and the module vhci-hcd)", err)
	}
	return &host{socket: os.NewFile(uintptr(ends[0]), "vhci_hcd")}, nil
}

// serve answers the transfers of the host as this KVM, until the socket closes.
func (h *host) serve(k *kvm) error {
	in := bufio.NewReader(h.socket)
	for {
		var u urb
		if err := binary.Read(in, binary.BigEndian, &u); err != nil {
			return err
		}
		var written []byte
		if u.Command != unlink && u.In == 0 {
			written = make([]byte, u.Length)
			if _, err := io.ReadFull(in, written); err != nil {
				return err
			}
		}
		h.mu.Lock()
		h.handle(k, u, written)
		h.mu.Unlock()
	}
}

func (h *host) handle(k *kvm, u urb, written []byte) {
	switch {
	case u.Command == unlink:
		h.unlink(u)
	case u.Endpoint == 0:
		var s setup
		_, _ = binary.Decode(u.Setup[:], binary.LittleEndian, &s)
		if answer, known := k.control(s); known {
			h.finish(u, 0, answer[:min(len(answer), int(u.Length))])
		} else {
			h.finish(u, -int32(syscall.EPIPE), nil)
		}
	case u.In == 0:
		if wait := time.Until(k.line.reads); wait > 0 && u.Endpoint == services {
			h.late = append(h.late, u.Sequence)
			time.AfterFunc(wait, func() {
				h.mu.Lock()
				defer h.mu.Unlock()
				if h.forget(u.Sequence) {
					h.handle(k, u, written)
				}
			})
			return
		}
		k.receive(written)
		h.finish(u, 0, nil)
	default:
		h.reads[u.Endpoint] = append(h.reads[u.Endpoint], u)
		h.finishReads(u.Endpoint)
	}
}

// finish answers a transfer, with data if the computer reads.
func (h *host) finish(u urb, status int32, data []byte) {
	length := uint32(len(data))
	if u.In == 0 {
		length = u.Length
	}
	h.write(urbResult{Command: submitted, Sequence: u.Sequence, Status: status, Length: length}, data)
}

// write sends one message. One that fails is not reported: the socket closed,
// which ends serve.
func (h *host) write(result urbResult, data []byte) {
	message, _ := binary.Append(nil, binary.BigEndian, result)
	_, _ = h.socket.Write(append(message, data...))
}

// send gives data to the reads of an endpoint.
func (h *host) send(endpoint uint32, data []byte) {
	h.data[endpoint] = append(h.data[endpoint], data)
	h.finishReads(endpoint)
}

// finishReads gives each read the next data. What is longer than a read goes on
// in the one after it.
func (h *host) finishReads(endpoint uint32) {
	reads, data := h.reads[endpoint], h.data[endpoint]
	for len(reads) > 0 && len(data) > 0 {
		length := min(len(data[0]), int(reads[0].Length))
		h.finish(reads[0], 0, data[0][:length])
		reads = reads[1:]
		data[0] = data[0][length:]
		if len(data[0]) == 0 {
			data = data[1:]
		}
	}
	h.reads[endpoint], h.data[endpoint] = reads, data
}

// forget takes a write from those that wait. False if it is not among them.
func (h *host) forget(sequence uint32) bool {
	i := slices.Index(h.late, sequence)
	if i >= 0 {
		h.late = slices.Delete(h.late, i, i+1)
	}
	return i >= 0
}

// unlink ends a read or a write that still waits. One that is no longer there
// has its answer.
func (h *host) unlink(u urb) {
	status := int32(0)
	if h.forget(u.Flags) {
		status = -int32(syscall.ECONNRESET)
	}
	for endpoint, reads := range h.reads {
		waits := func(read urb) bool { return read.Sequence == u.Flags }
		if i := slices.IndexFunc(reads, waits); i >= 0 {
			h.reads[endpoint] = slices.Delete(reads, i, i+1)
			status = -int32(syscall.ECONNRESET)
		}
	}
	h.write(urbResult{Command: unlinked, Sequence: u.Sequence, Status: status}, nil)
}
