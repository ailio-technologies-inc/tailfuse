//go:build unix

package packets

import "golang.org/x/sys/unix"

// dupFD duplicates fd, closed on exec.
func dupFD(fd int) (int, error) {
	return unix.FcntlInt(uintptr(fd), unix.F_DUPFD_CLOEXEC, 0)
}
