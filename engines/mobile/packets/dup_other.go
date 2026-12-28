//go:build !unix

package packets

import "errors"

// dupFD: only the phones and the Mac hand the engine a system fd.
func dupFD(int) (int, error) { return -1, errors.ErrUnsupported }
