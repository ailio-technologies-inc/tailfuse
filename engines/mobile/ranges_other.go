//go:build !darwin

package engine

import "context"

// rangeWatch: off darwin there is nothing to watch (Android runs one VPN at
// a time, so no other client can hold the Tailscale ranges beside ours).
func rangeWatch(context.Context) (rangeSource, <-chan struct{}) { return nil, nil }
