//go:build unix

package packets

import (
	"runtime"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

// The system's tun fd (own false) stays the system's. os.File closes its fd when it is garbage collected, long after the device was let go:
// by then the number can be the next tunnel's, which then carried nothing while its routes stood (a Mac, 2026-12-28).
func TestFileDeviceNeverClosesAnFDItDoesNotOwn(t *testing.T) {
	fds, err := unix.Socketpair(unix.AF_UNIX, unix.SOCK_DGRAM, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer unix.Close(fds[0])
	defer unix.Close(fds[1])
	if err := unix.SetNonblock(fds[0], true); err != nil {
		t.Fatal(err)
	}
	func() {
		d, err := NewFileDevice(fds[0], true, false)
		if err != nil {
			t.Fatal(err)
		}
		read := make(chan error, 1)
		go func() { _, err := d.ReadPacket(make([]byte, 100)); read <- err }()
		time.Sleep(20 * time.Millisecond)
		d.Close()
		select {
		case err := <-read:
			if err == nil {
				t.Fatal("ReadPacket returned a packet after Close")
			}
		case <-time.After(5 * time.Second):
			t.Fatal("Close did not unblock ReadPacket")
		}
	}()
	for range 5 {
		runtime.GC()
		time.Sleep(20 * time.Millisecond)
	}
	if _, err := unix.FcntlInt(uintptr(fds[0]), unix.F_GETFD, 0); err != nil {
		t.Fatalf("the system's fd was closed: %v", err)
	}
	// Still in the state the system had it in: the next device on it reads.
	d, err := NewFileDevice(fds[0], true, false)
	if err != nil {
		t.Fatal(err)
	}
	defer d.Close()
	if _, err := unix.Write(fds[1], []byte{0, 0, 0, afInet, 0x45, 1}); err != nil {
		t.Fatal(err)
	}
	b := make([]byte, 100)
	if n, err := d.ReadPacket(b); err != nil || n != 2 || b[0] != 0x45 {
		t.Fatalf("ReadPacket = %d, %v", n, err)
	}
}
