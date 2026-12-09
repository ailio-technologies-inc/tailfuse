package engine

import (
	"context"
	"net/netip"
	"testing"
)

// In all-apps mode a remembered host is the tunnel's own name, so the system
// resolver's answer for it is the tunnel's: in synthetic-only mode a pool
// address. The re-check maps it back and keeps the host; it used to forget
// it, and the name then went to public DNS and the other client
// (admin.clinicly.ailio.dev on 2026-12-09, after the tunnel restarted).
func TestRecheckKeepsAHostAnsweredSynthetic(t *testing.T) {
	cfg := NewConfig()
	cfg.Profiles["ailio"] = &Profile{Suffixes: []string{".tail8e2dc7.ts.net"}}
	res := &fakeResolver{}
	res.set("admin.clinicly.ailio.dev", "100.99.62.54")
	rt := NewRouteTable("", res)
	rt.SetConfig(cfg)
	rt.SetLearned("ailio", []netip.Addr{netip.MustParseAddr("100.99.62.54")}, nil)
	if got := rt.ResolveOwner(context.Background(), "admin.clinicly.ailio.dev"); got != "ailio" {
		t.Fatalf("learning: %q", got)
	}

	// Now the system asks the tunnel, which answers from the pool.
	synth, real := netip.MustParseAddr("198.18.1.8"), netip.MustParseAddr("100.99.62.54")
	res.set("admin.clinicly.ailio.dev", synth.String())
	rt.SetUnmap(func(a netip.Addr) (netip.Addr, bool) {
		if a == synth {
			return real, true
		}
		return netip.Addr{}, false
	})
	if rt.RecheckHosts(context.Background()) {
		t.Fatal("the re-check forgot a host the tunnel answered with a synthetic address")
	}
	if got := rt.Owner("admin.clinicly.ailio.dev"); got != "ailio" {
		t.Fatalf("after re-check: %q", got)
	}

	// Without the pool (the old behaviour) the same answer forgets it.
	rt.SetUnmap(nil)
	if !rt.RecheckHosts(context.Background()) || rt.Owner("admin.clinicly.ailio.dev") != "" {
		t.Fatal("expected the unmapped synthetic answer to forget the host")
	}

	// A synthetic address that maps to a device the tailnet does not have is
	// no reason to keep a host.
	rt.SetUnmap(func(a netip.Addr) (netip.Addr, bool) {
		if a == synth {
			return netip.MustParseAddr("100.70.0.1"), true
		}
		return netip.Addr{}, false
	})
	res.set("admin.clinicly.ailio.dev", "100.99.62.54")
	rt.ResolveOwner(context.Background(), "admin.clinicly.ailio.dev")
	res.set("admin.clinicly.ailio.dev", synth.String())
	if !rt.RecheckHosts(context.Background()) {
		t.Fatal("kept a host whose synthetic answer maps to another device")
	}
}
