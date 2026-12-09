//go:build darwin

package engine

import (
	"context"
	"net"
	"net/netip"
	"syscall"

	"golang.org/x/net/route"
)

// rtfIfscope is darwin's RTF_IFSCOPE: the route only serves sockets bound
// to its interface (netstat's "I" flag).
const rtfIfscope = 0x1000000

// systemRanges reads the interfaces' addresses and the IPv4 and IPv6
// routing tables.
func systemRanges() ([]rangeIface, []rangeRoute, error) {
	nis, err := net.Interfaces()
	if err != nil {
		return nil, nil, err
	}
	var ifaces []rangeIface
	for _, ni := range nis {
		ri := rangeIface{Name: ni.Name, Index: ni.Index, Loopback: ni.Flags&net.FlagLoopback != 0}
		addrs, _ := ni.Addrs()
		for _, a := range addrs {
			if ipn, ok := a.(*net.IPNet); ok {
				ip, ok := netip.AddrFromSlice(ipn.IP)
				if !ok {
					continue
				}
				ones, _ := ipn.Mask.Size()
				ri.Addrs = append(ri.Addrs, netip.PrefixFrom(ip.Unmap(), ones))
			}
		}
		ifaces = append(ifaces, ri)
	}
	var routes []rangeRoute
	for _, af := range []int{syscall.AF_INET, syscall.AF_INET6} {
		rib, err := route.FetchRIB(af, route.RIBTypeRoute, 0)
		if err != nil {
			return nil, nil, err
		}
		msgs, err := route.ParseRIB(route.RIBTypeRoute, rib)
		if err != nil {
			return nil, nil, err
		}
		for _, msg := range msgs {
			rm, ok := msg.(*route.RouteMessage)
			if !ok {
				continue
			}
			if dst, ok := routeDst(rm); ok {
				routes = append(routes, rangeRoute{Dst: dst, Index: rm.Index, Scoped: rm.Flags&rtfIfscope != 0})
			}
		}
	}
	return ifaces, routes, nil
}

// routeDst is a route message's destination prefix (a host route without a
// netmask is a /32 or /128).
func routeDst(rm *route.RouteMessage) (netip.Prefix, bool) {
	if len(rm.Addrs) <= syscall.RTAX_DST {
		return netip.Prefix{}, false
	}
	var dst netip.Addr
	switch a := rm.Addrs[syscall.RTAX_DST].(type) {
	case *route.Inet4Addr:
		dst = netip.AddrFrom4(a.IP)
	case *route.Inet6Addr:
		dst = netip.AddrFrom16(a.IP)
	default:
		return netip.Prefix{}, false
	}
	bits := dst.BitLen()
	if rm.Flags&syscall.RTF_HOST == 0 && len(rm.Addrs) > syscall.RTAX_NETMASK {
		switch m := rm.Addrs[syscall.RTAX_NETMASK].(type) {
		case *route.Inet4Addr:
			bits, _ = net.IPMask(m.IP[:]).Size()
		case *route.Inet6Addr:
			bits, _ = net.IPMask(m.IP[:]).Size()
		}
	}
	p, err := dst.Prefix(bits)
	return p, err == nil
}

// rangeWatch is the system's source and a channel that fires on every
// routing-table change (a PF_ROUTE socket), closed down with ctx.
func rangeWatch(ctx context.Context) (rangeSource, <-chan struct{}) {
	wake := make(chan struct{}, 1)
	fd, err := syscall.Socket(syscall.AF_ROUTE, syscall.SOCK_RAW, syscall.AF_UNSPEC)
	if err != nil {
		return systemRanges, nil // the tick alone
	}
	go func() {
		<-ctx.Done()
		syscall.Close(fd)
	}()
	go func() {
		buf := make([]byte, 2048)
		for {
			if _, err := syscall.Read(fd, buf); err != nil {
				return
			}
			select {
			case wake <- struct{}{}:
			default:
			}
		}
	}()
	return systemRanges, wake
}
