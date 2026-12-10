package engine

import (
	"context"
	"fmt"
	"net/netip"
	"sort"
	"strings"
	"time"

	"github.com/ailio-technologies-inc/tailfuse/engines/mobile/packets"
)

// Who holds the Tailscale ranges (all-apps mode on a Mac).
//
// The tunnel asks for 100.64.0.0/10 and fd7a:115c:a1e0::/48 beside its own
// synthetic ranges (tunnelSettings). When another client already holds them
// (the official Tailscale app, signed in to any tailnet, or another VPN that
// uses the CGNAT range), macOS installs the tunnel's copies scoped to its
// interface: only sockets bound to the tunnel use them, and the kernel sends
// a real 100.x address to the other client, which has never heard of that
// device. The synthetic ranges stay the tunnel's alone, so while the ranges
// are someone else's the DNS responder answers every owned name from the pool
// (packets.Mux.SetSyntheticOnly). Names keep working; a bare 100.x address
// goes to the other client, and State says so (all_apps_range_holder).
//
// The check runs when the tun is attached and again on every change to the
// routing table (a route socket on darwin), with a slow tick as a safety net.

// rangeIface is one network interface as the check sees it.
type rangeIface struct {
	Name     string
	Index    int
	Loopback bool // lo0: its routes are the Mac's own addresses, not a claim
	Addrs    []netip.Prefix
}

// rangeRoute is one routing-table entry as the check sees it.
type rangeRoute struct {
	Dst    netip.Prefix
	Index  int  // the interface it leaves by
	Scoped bool // RTF_IFSCOPE: only sockets bound to that interface use it
}

// rangeSource reads the system's interfaces and routes. Stubbed in tests;
// systemRanges on darwin, nil elsewhere (one VPN at a time: nothing to check).
type rangeSource func() ([]rangeIface, []rangeRoute, error)

// rangeHolder names whoever holds a Tailscale range instead of the tunnel, or
// "" when the tunnel does. The tunnel's own interface is the one with
// packets.TunnelV4 or TunnelV6 on it. Another interface holds a range when it
// has an unscoped route overlapping it, or (no route table to go by) an
// address inside it. A holder with a Tailscale v6 address is named as the
// Tailscale app. With no other holder, the tunnel's own route for a range
// being scoped (macOS can leave it so after the other client goes away) also
// means the system will not send that range to the tunnel.
func rangeHolder(ifaces []rangeIface, routes []rangeRoute) string {
	own := map[int]bool{}
	byIndex := map[int]rangeIface{}
	for _, i := range ifaces {
		byIndex[i.Index] = i
		for _, a := range i.Addrs {
			if a.Addr() == packets.TunnelV4 || a.Addr() == packets.TunnelV6 {
				own[i.Index] = true
			}
		}
	}
	// A route inside a range (the default route covers everything and is
	// no claim to it).
	inRange := func(p netip.Prefix) bool {
		for _, t := range []netip.Prefix{packets.TailscaleV4, packets.TailscaleV6} {
			if p.Bits() >= t.Bits() && t.Contains(p.Addr()) {
				return true
			}
		}
		return false
	}
	holders := map[int]bool{}
	for _, r := range routes {
		if r.Scoped || own[r.Index] || byIndex[r.Index].Loopback || !r.Dst.IsValid() || !inRange(r.Dst) {
			continue
		}
		holders[r.Index] = true
	}
	if len(routes) == 0 {
		for _, i := range ifaces {
			if own[i.Index] || i.Loopback {
				continue
			}
			for _, a := range i.Addrs {
				if packets.IsTailscaleIP(a.Addr()) {
					holders[i.Index] = true
				}
			}
		}
	}
	if len(holders) == 0 {
		for _, r := range routes {
			if own[r.Index] && r.Scoped && (r.Dst == packets.TailscaleV4 || r.Dst == packets.TailscaleV6) {
				if i, ok := byIndex[r.Index]; ok && i.Name != "" {
					return "no one (" + i.Name + "'s route to " + r.Dst.String() + " is scoped to it)"
				}
				return "no one (the tunnel's route to " + r.Dst.String() + " is scoped to it)"
			}
		}
		return ""
	}
	var names []string
	for idx := range holders {
		i, ok := byIndex[idx]
		name := i.Name
		if !ok || name == "" {
			name = fmt.Sprintf("interface %d", idx)
		}
		if ok && isTailscaleApp(i) {
			name += " (the Tailscale app)"
		}
		names = append(names, name)
	}
	sort.Strings(names)
	return strings.Join(names, ", ")
}

// isTailscaleApp: the interface carries a Tailscale ULA (fd7a:115c:a1e0::/48),
// which only a Tailscale client assigns.
func isTailscaleApp(i rangeIface) bool {
	for _, a := range i.Addrs {
		if packets.TailscaleV6.Contains(a.Addr()) {
			return true
		}
	}
	return false
}

// rangeCheckEvery is the safety-net tick between route-socket wake-ups.
const rangeCheckEvery = 30 * time.Second

// watchRanges keeps m's synthetic-only mode in step with who holds the
// Tailscale ranges until ctx ends. wake (may be nil) fires on routing
// changes. The first check runs at once.
func (e *Engine) watchRanges(ctx context.Context, m *packets.Mux, src rangeSource, wake <-chan struct{}) {
	tick := time.NewTicker(rangeCheckEvery)
	defer tick.Stop()
	for {
		e.checkRanges(m, src)
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
		case <-wake:
			// Changes come in bursts (an interface going up adds several
			// routes): settle before reading the table.
			t := time.NewTimer(300 * time.Millisecond)
			select {
			case <-ctx.Done():
				t.Stop()
				return
			case <-t.C:
			}
			for len(wake) > 0 {
				<-wake
			}
		}
	}
}

// checkRanges reads src once and applies the answer.
func (e *Engine) checkRanges(m *packets.Mux, src rangeSource) {
	ifaces, routes, err := src()
	if err != nil {
		e.opts.Logf("all-apps mode: reading the routing table: %v", err)
		return
	}
	e.setRangeHolder(m, rangeHolder(ifaces, routes))
}

// setRangeHolder records who holds the ranges ("" when the tunnel does) and
// switches m to match. Logs and fires "changed" only when it changes.
func (e *Engine) setRangeHolder(m *packets.Mux, holder string) {
	e.mu.Lock()
	if e.aa.mux != m {
		e.mu.Unlock()
		return // a stopped session's watcher
	}
	prev := e.aa.rangeHolder
	e.aa.rangeHolder = holder
	e.mu.Unlock()
	m.SetSyntheticOnly(holder != "")
	if prev == holder {
		return
	}
	e.updateHostRoutes()
	if holder != "" {
		e.opts.Logf("all-apps mode: %s holds the Tailscale ranges; answering names with synthetic addresses only", holder)
	} else {
		e.opts.Logf("all-apps mode: the tunnel holds the Tailscale ranges again; answering real addresses")
	}
	e.changed()
}
