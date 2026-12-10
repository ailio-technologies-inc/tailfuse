package engine

import (
	"context"
	"net/netip"
	"slices"
	"sync"
	"testing"

	"github.com/ailio-technologies-inc/tailfuse/engines/mobile/packets"
)

// Beside the official Tailscale app, the tunnel routes each address its tailnets alone have as a
// host route, so a public name pointed at a tailnet device (npm.ailio.dev -> 100.99.62.54) gets
// there, not to the app's tailnet. The app's own address is never taken; routes stay while the
// app holds the ranges and go when it lets them go.
func TestHostRoutesBesideTheTailscaleApp(t *testing.T) {
	e, fn, _ := allAppsEngine(t, false)
	old := localAddrs
	localAddrs = func() map[netip.Addr]bool {
		return map[netip.Addr]bool{netip.MustParseAddr("100.76.182.28"): true}
	}
	defer func() { localAddrs = old }()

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
	learn := func(ips ...string) {
		var as []netip.Addr
		for _, s := range ips {
			as = append(as, netip.MustParseAddr(s))
		}
		// The node reports them too, so the engine's own learning rounds agree.
		n := fn.node("work")
		n.mu.Lock()
		n.learnIPs = append(n.learnIPs, as...)
		all := append([]netip.Addr{}, n.learnIPs...)
		n.mu.Unlock()
		e.routes.SetLearned("work", all, nil)
		e.updateHostRoutes()
		e.changed()
	}
	tunnelRoutes := func() []string { return getState(t, e).Tunnel.Routes }
	base := tunnelSettings().Routes

	if err := e.StartPackets(packets.NewMemDevice(16)); err != nil {
		t.Fatal(err)
	}
	eventually(t, "active", func() bool { return getState(t, e).AllAppsActive })
	learn("100.99.62.54", "fd7a:115c:a1e0::1", "100.76.182.28")
	if got := tunnelRoutes(); !slices.Equal(got, base) {
		t.Fatalf("alone, the /10 covers it: routes %v", got)
	}

	set(ifacesTailscaleApp, routesTailscaleApp)
	want := append(append([]string{}, base...), "100.99.62.54/32", "fd7a:115c:a1e0::1/128")
	eventually(t, "host routes", func() bool { return slices.Equal(tunnelRoutes(), want) })

	// A new device adds its route; one going offline keeps its own (no re-apply for it).
	learn("100.101.1.2")
	n := fn.node("work")
	n.mu.Lock()
	n.learnIPs = n.learnIPs[len(n.learnIPs)-1:]
	n.mu.Unlock()
	e.routes.SetLearned("work", []netip.Addr{netip.MustParseAddr("100.101.1.2")}, nil)
	e.updateHostRoutes()
	want2 := append(append([]string{}, base...), "100.101.1.2/32", "100.99.62.54/32", "fd7a:115c:a1e0::1/128")
	if got := tunnelRoutes(); !slices.Equal(got, want2) {
		t.Fatalf("after a new device: %v", got)
	}

	set(ifacesAlone, routesAlone)
	eventually(t, "host routes gone", func() bool { return slices.Equal(tunnelRoutes(), base) })
	e.StopPackets() // before localAddrs is put back: the watcher reads it
}
