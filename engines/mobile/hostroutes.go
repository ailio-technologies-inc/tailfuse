package engine

import (
	"net"
	"net/netip"
	"sort"
)

// maxHostRoutes caps the host routes of one session, per address family.
const maxHostRoutes = 4096

// localAddrs are the addresses on this computer's own interfaces: never given a host route (the
// official Tailscale app's own address, say, when one of the engine's tailnets is the one it is
// signed in to). A variable for tests.
var localAddrs = func() map[netip.Addr]bool {
	out := map[netip.Addr]bool{}
	addrs, err := net.InterfaceAddrs()
	if err != nil {
		return out
	}
	for _, a := range addrs {
		if p, err := netip.ParsePrefix(a.String()); err == nil {
			out[p.Addr().Unmap()] = true
		}
	}
	return out
}

// updateHostRoutes brings allApps.hostRoutes up to date: while another interface holds the
// Tailscale ranges, every address one of the engine's tailnets alone has gets a host route, which
// wins over that interface's /10 (longest prefix), so the tunnel carries it as the Tailscale app
// would carry its own tailnet's. This is what makes a custom domain that ordinary DNS points at a
// tailnet device (npm.example.dev -> 100.99.62.54) and a bare 100.x address work beside the
// official app, not only the names the tunnel answers itself. Reports whether the set changed.
func (e *Engine) updateHostRoutes() bool {
	e.mu.Lock()
	defer e.mu.Unlock()
	if !e.aa.active || e.aa.rangeHolder == "" || e.routes == nil {
		changed := len(e.aa.hostRoutes) > 0
		e.aa.hostRoutes = nil
		return changed
	}
	_, _, ips := e.routes.Extras()
	local := localAddrs()
	if e.aa.hostRoutes == nil {
		e.aa.hostRoutes = map[netip.Addr]bool{}
	}
	count := map[bool]int{}
	for a := range e.aa.hostRoutes {
		count[a.Is4()]++
	}
	changed := false
	for _, s := range ips {
		a, err := netip.ParseAddr(s)
		if err != nil {
			continue
		}
		a = a.Unmap()
		if !IsTailscaleIP(a) || local[a] || e.aa.hostRoutes[a] || count[a.Is4()] >= maxHostRoutes {
			continue
		}
		e.aa.hostRoutes[a] = true
		count[a.Is4()]++
		changed = true
	}
	return changed
}

// hostRouteCIDRsLocked lists the host routes as CIDRs, sorted. Caller holds e.mu.
func (e *Engine) hostRouteCIDRsLocked() []string {
	out := make([]string, 0, len(e.aa.hostRoutes))
	for a := range e.aa.hostRoutes {
		out = append(out, netip.PrefixFrom(a, a.BitLen()).String())
	}
	sort.Strings(out)
	return out
}
