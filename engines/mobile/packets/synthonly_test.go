package packets

import (
	"net/netip"
	"testing"

	"golang.org/x/net/dns/dnsmessage"
)

// Another interface holds the Tailscale ranges (the official Tailscale app on
// a Mac): in synthetic-only mode a uniquely owned name is answered from the
// pool, the pool maps it back to (tailnet, real address), and traffic to it
// reaches that tailnet's device. Switching back answers the real address.
func TestSyntheticOnlyAnswersFromThePool(t *testing.T) {
	r, work, home := twoTailnets(t, rigOpts{})
	serveEcho(t, home, "100.100.1.5:445", "home-nas ")
	serveEcho(t, work, "[fd7a:115c:a1e0::2]:22", "work-db6 ")
	serveEcho(t, home, "100.64.0.2:22", "home-pi ")
	real := netip.MustParseAddr("100.100.1.5")

	if got := resolve(t, r, "nas.home.example", dnsmessage.TypeA); got != real {
		t.Fatalf("owning the ranges: nas answered %v, want %v", got, real)
	}

	r.m.SetSyntheticOnly(true)
	if !r.m.SyntheticOnly() {
		t.Fatal("SyntheticOnly() is false after SetSyntheticOnly(true)")
	}
	m := r.query("nas.home.example", dnsmessage.TypeA)
	as := answerAddrs(m)
	if len(as) != 1 || !SyntheticV4.Contains(as[0]) {
		t.Fatalf("synthetic-only: nas answered %v, want a %v address", as, SyntheticV4)
	}
	if ttl := m.Answers[0].Header.TTL; ttl != 60 {
		t.Fatalf("synthetic stand-in TTL %d, want the 60 s real-address cap so clients move back", ttl)
	}
	tn, back, ok := r.m.Pool().Lookup(as[0])
	if !ok || tn != "home" || back != real {
		t.Fatalf("pool maps %v to (%q, %v, %v), want (home, %v)", as[0], tn, back, ok, real)
	}
	roundTrip(t, r, netip.AddrPortFrom(as[0], 445), "home-nas ")

	// IPv6 too: from the v6 pool, and through to the device.
	db6 := resolve(t, r, "db.work.example", dnsmessage.TypeAAAA)
	if !SyntheticV6.Contains(db6) {
		t.Fatalf("synthetic-only AAAA: %v, want a %v address", db6, SyntheticV6)
	}
	roundTrip(t, r, netip.AddrPortFrom(db6, 22), "work-db6 ")

	// A shared address was synthetic already, and stays its stable one.
	pi := resolve(t, r, "pi.home.example", dnsmessage.TypeA)
	if !SyntheticV4.Contains(pi) {
		t.Fatalf("pi answered %v", pi)
	}
	roundTrip(t, r, netip.AddrPortFrom(pi, 22), "home-pi ")

	r.m.SetSyntheticOnly(false)
	if got := resolve(t, r, "nas.home.example", dnsmessage.TypeA); got != real {
		t.Fatalf("ranges back: nas answered %v, want %v", got, real)
	}
	if got := resolve(t, r, "db.work.example", dnsmessage.TypeAAAA); got != netip.MustParseAddr("fd7a:115c:a1e0::2") {
		t.Fatalf("ranges back: db AAAA answered %v", got)
	}
}

// A name two tailnets claim is still refused in synthetic-only mode.
func TestSyntheticOnlyKeepsRefusingConflicts(t *testing.T) {
	r := dnsRig(t, nil, nil)
	r.m.SetSyntheticOnly(true)
	if m := r.query("x.shared.example", dnsmessage.TypeA); m.RCode != dnsmessage.RCodeRefused {
		t.Fatalf("conflict: %v, want REFUSED", m.RCode)
	}
	as := answerAddrs(r.query("solo.work.example", dnsmessage.TypeA))
	if len(as) != 1 || !SyntheticV4.Contains(as[0]) {
		t.Fatalf("solo: %v", as)
	}
}
