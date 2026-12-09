package engine

import (
	"context"
	"net/netip"
	"sync"
	"testing"

	"github.com/ailio-technologies-inc/tailfuse/engines/mobile/packets"
)

func pfx(s string) netip.Prefix { return netip.MustParsePrefix(s) }

// This Mac on 2026-12-09, `netstat -rn`: the official Tailscale app on utun6
// (index 38) holds both ranges unscoped; Tailfuse's tunnel, utun7 (39), got
// them scoped ("I"), and its synthetic ranges unscoped.
var (
	ifacesTailscaleApp = []rangeIface{
		{Name: "lo0", Index: 1, Loopback: true, Addrs: []netip.Prefix{pfx("127.0.0.1/8")}},
		{Name: "en0", Index: 14, Addrs: []netip.Prefix{pfx("192.168.1.20/24")}},
		{Name: "utun6", Index: 38, Addrs: []netip.Prefix{pfx("100.76.182.28/32"), pfx("fd7a:115c:a1e0::7736:b61d/128")}},
		{Name: "utun7", Index: 39, Addrs: []netip.Prefix{pfx("198.18.0.1/32"), pfx("fd5e:9b07:4a1c::1/128")}},
	}
	routesTailscaleApp = []rangeRoute{
		{Dst: pfx("0.0.0.0/0"), Index: 14},
		{Dst: pfx("100.64.0.0/10"), Index: 38},
		{Dst: pfx("100.64.0.0/10"), Index: 39, Scoped: true},
		{Dst: pfx("100.100.100.100/32"), Index: 38},
		{Dst: pfx("198.18.0.0/15"), Index: 39},
		{Dst: pfx("fd5e:9b07:4a1c::/48"), Index: 39},
		{Dst: pfx("fd7a:115c:a1e0::/48"), Index: 39, Scoped: true},
		{Dst: pfx("fd7a:115c:a1e0::53/128"), Index: 38},
		{Dst: pfx("fd7a:115c:a1e0::7736:b61d/128"), Index: 1}, // utun6's own address, on lo0
		{Dst: pfx("::/0"), Index: 38, Scoped: true},
	}
	ifacesAlone = []rangeIface{
		{Name: "en0", Index: 14, Addrs: []netip.Prefix{pfx("192.168.1.20/24")}},
		{Name: "utun7", Index: 39, Addrs: []netip.Prefix{pfx("198.18.0.1/32"), pfx("fd5e:9b07:4a1c::1/128")}},
	}
	routesAlone = []rangeRoute{
		{Dst: pfx("0.0.0.0/0"), Index: 14},
		{Dst: pfx("100.64.0.0/10"), Index: 39},
		{Dst: pfx("198.18.0.0/15"), Index: 39},
		{Dst: pfx("fd7a:115c:a1e0::/48"), Index: 39},
	}
)

func TestRangeHolder(t *testing.T) {
	for _, c := range []struct {
		name   string
		ifaces []rangeIface
		routes []rangeRoute
		want   string
	}{
		{"the Tailscale app holds them", ifacesTailscaleApp, routesTailscaleApp, "utun6 (the Tailscale app)"},
		{"the tunnel holds them", ifacesAlone, routesAlone, ""},
		{"another VPN on the CGNAT range", append(ifacesAlone[:2:2],
			rangeIface{Name: "utun3", Index: 20, Addrs: []netip.Prefix{pfx("100.96.0.7/32")}}),
			append(routesAlone[:1:1], rangeRoute{Dst: pfx("100.96.0.0/11"), Index: 20},
				rangeRoute{Dst: pfx("100.64.0.0/10"), Index: 39, Scoped: true}), "utun3"},
		{"a scoped route elsewhere is no claim", ifacesAlone,
			append(append([]rangeRoute{}, routesAlone...), rangeRoute{Dst: pfx("100.64.0.0/10"), Index: 14, Scoped: true}), ""},
		{"the other client left, ours stayed scoped", ifacesAlone, []rangeRoute{
			{Dst: pfx("100.64.0.0/10"), Index: 39, Scoped: true}, {Dst: pfx("198.18.0.0/15"), Index: 39}},
			"no one (utun7's route to 100.64.0.0/10 is scoped to it)"},
		{"no route table: by address", ifacesTailscaleApp, nil, "utun6 (the Tailscale app)"},
		{"no route table, nobody else", ifacesAlone, nil, ""},
	} {
		if got := rangeHolder(c.ifaces, c.routes); got != c.want {
			t.Errorf("%s: %q, want %q", c.name, got, c.want)
		}
	}
}

// The watcher follows the routing table: the Tailscale app connecting puts
// the DNS responder in synthetic-only mode and State names the holder; it
// leaving puts real addresses back.
func TestRangesWatcherFollowsTheRoutingTable(t *testing.T) {
	e, _, _ := allAppsEngine(t, false)
	var mu sync.Mutex
	ifaces, routes := ifacesAlone, routesAlone
	wake := make(chan struct{}, 1)
	e.rangeHook = func(context.Context) (rangeSource, <-chan struct{}) {
		return func() ([]rangeIface, []rangeRoute, error) {
			mu.Lock()
			defer mu.Unlock()
			return ifaces, routes, nil
		}, wake
	}
	set := func(i []rangeIface, r []rangeRoute) {
		mu.Lock()
		ifaces, routes = i, r
		mu.Unlock()
		wake <- struct{}{}
	}
	mux := func() *packets.Mux { e.mu.RLock(); defer e.mu.RUnlock(); return e.aa.mux }

	if err := e.StartPackets(packets.NewMemDevice(16)); err != nil {
		t.Fatal(err)
	}
	eventually(t, "checked at start", func() bool { return getState(t, e).AllAppsActive })
	if h := getState(t, e).AllAppsRangeHolder; h != "" || mux().SyntheticOnly() {
		t.Fatalf("alone: holder %q synthetic-only %v", h, mux().SyntheticOnly())
	}

	set(ifacesTailscaleApp, routesTailscaleApp)
	eventually(t, "holder named", func() bool { return getState(t, e).AllAppsRangeHolder == "utun6 (the Tailscale app)" })
	if !mux().SyntheticOnly() {
		t.Fatal("the Tailscale app holds the ranges but DNS is not synthetic-only")
	}

	set(ifacesAlone, routesAlone)
	eventually(t, "holder cleared", func() bool { return getState(t, e).AllAppsRangeHolder == "" })
	if mux().SyntheticOnly() {
		t.Fatal("the ranges are back but DNS is still synthetic-only")
	}

	// Detaching the tun forgets the holder.
	set(ifacesTailscaleApp, routesTailscaleApp)
	eventually(t, "holder named again", func() bool { return getState(t, e).AllAppsRangeHolder != "" })
	e.StopPackets()
	if h := getState(t, e).AllAppsRangeHolder; h != "" || mux().SyntheticOnly() {
		t.Fatalf("after stop: holder %q synthetic-only %v", h, mux().SyntheticOnly())
	}
}

// On this machine, the real source reads without error (darwin only; the
// others have none).
func TestSystemRangesReads(t *testing.T) {
	src, _ := rangeWatch(t.Context())
	if src == nil {
		t.Skip("no ranges source on this platform")
	}
	ifaces, routes, err := src()
	if err != nil || len(ifaces) == 0 || len(routes) == 0 {
		t.Fatalf("%d interfaces, %d routes, %v", len(ifaces), len(routes), err)
	}
	t.Logf("holder here: %q", rangeHolder(ifaces, routes))
}
