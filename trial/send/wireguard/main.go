// A tunnel of Tailscale's WireGuard with both of its ends on this computer: one
// at an interface of the system, the other in this program. The other end sends
// the last packet of a picture back once it has all of them. Their number and
// count stand at the start of each packet.
//
//	wireguard INTERFACE
package main

import (
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"log"
	"os"
	"os/exec"
	"runtime"

	"github.com/tailscale/wireguard-go/conn"
	"github.com/tailscale/wireguard-go/device"
	"github.com/tailscale/wireguard-go/tun"
	"golang.org/x/crypto/curve25519"
)

const (
	here  = "198.51.100.1"
	there = "198.51.100.2"
	mtu   = 1280
)

// The other end. What it gets is IPv4 without options, and UDP.
type answers struct {
	number, count uint32
	ready         chan []byte
	events        chan tun.Event
}

func (a *answers) Write(packets [][]byte, offset int) (int, error) {
	for _, packet := range packets {
		packet = packet[offset:]
		if len(packet) < 36 || packet[0] != 0x45 || packet[9] != 17 {
			continue
		}
		if number := binary.LittleEndian.Uint32(packet[28:]); number != a.number {
			a.number, a.count = number, 0
		}
		a.count++
		if a.count == binary.LittleEndian.Uint32(packet[32:]) {
			// The two checksums are the same with the two ends exchanged.
			answer := append([]byte(nil), packet...)
			copy(answer[12:16], packet[16:20])
			copy(answer[16:20], packet[12:16])
			copy(answer[20:22], packet[22:24])
			copy(answer[22:24], packet[20:22])
			a.ready <- answer
		}
	}
	return len(packets), nil
}

func (a *answers) Read(slab []byte, packets []tun.ReadPacket) (int, error) {
	size := copy(slab[tun.ReadPacketSpacing:], <-a.ready)
	packets[0] = tun.ReadPacket{Offset: tun.ReadPacketSpacing, Size: size}
	return 1, nil
}

func (a *answers) File() *os.File           { return nil }
func (a *answers) MTU() (int, error)        { return mtu, nil }
func (a *answers) Name() (string, error)    { return "answers", nil }
func (a *answers) Events() <-chan tun.Event { return a.events }
func (a *answers) Close() error             { return nil }
func (a *answers) BatchSize() int           { return conn.IdealBatchSize }

func pair() (private, public []byte) {
	private = make([]byte, 32)
	check(rand.Read(private))
	return private, check(curve25519.X25519(private, curve25519.Basepoint))
}

func check[T any](value T, err error) T {
	if err != nil {
		log.Fatal(err)
	}
	return value
}

func end(link tun.Device, private, other []byte, port, to int, allowed string) {
	end := device.NewDevice(link, conn.NewDefaultBind(), device.NewLogger(device.LogLevelError, ""))
	settings := fmt.Sprintf("private_key=%s\nlisten_port=%d\npublic_key=%s\nallowed_ip=%s/32\nendpoint=127.0.0.1:%d\n",
		hex.EncodeToString(private), port, hex.EncodeToString(other), allowed, to)
	check(0, end.IpcSet(settings))
	check(0, end.Up())
}

func main() {
	link := check(tun.CreateTUN(os.Args[1], mtu))
	name := check(link.Name())
	far := &answers{ready: make(chan []byte, 16), events: make(chan tun.Event, 1)}
	private, public := pair()
	otherPrivate, otherPublic := pair()
	end(link, private, otherPublic, 4001, 4002, there)
	end(far, otherPrivate, public, 4002, 4001, here)

	commands := [][]string{{"ip", "addr", "add", here + "/24", "dev", name}, {"ip", "link", "set", name, "up"}}
	if runtime.GOOS == "windows" {
		commands = [][]string{
			{"netsh", "interface", "ip", "set", "address", "name=" + name, "static", here, "255.255.255.0"},
			{"netsh", "interface", "ipv4", "set", "subinterface", name, fmt.Sprintf("mtu=%d", mtu), "store=active"},
		}
	}
	for _, command := range commands {
		out, err := exec.Command(command[0], command[1:]...).CombinedOutput()
		if err != nil {
			log.Fatalf("%v: %v %s", command, err, out)
		}
	}

	fmt.Println("ready, packets at once:", link.BatchSize())
	select {}
}
