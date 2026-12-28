// Tests for TailfuseTunnel/NetworkDNS.swift. Run with apps/desktop/macos/test-tunnel.sh.

import Foundation

private var failures = 0

private func expect<T: Equatable>(_ got: T, _ want: T, _ what: String) {
  if got == want { return print("ok    \(what)") }
  failures += 1
  print("FAIL  \(what): got \(got), want \(want)")
}

private func v4(_ interface: String, router: String? = "192.168.1.1") -> [String: Any] {
  var out: [String: Any] = ["InterfaceName": interface, "Addresses": ["192.168.1.20"]]
  if let router { out["Router"] = router }
  return out
}

private func dns(_ servers: String...) -> [String: Any] { ["ServerAddresses": servers] }

/// The two tunnels as configd publishes them: each has a router and DNS servers of its own.
private let tunnels: [String: Any] = [
  "State:/Network/Service/TS/IPv4": v4("utun2", router: "100.64.0.5"),
  "State:/Network/Service/TS/DNS": dns("100.100.100.100"),
  "State:/Network/Service/TF/IPv4": v4("utun8", router: "198.18.0.1"),
  "State:/Network/Service/TF/DNS": dns("198.18.0.2", "fd5e:9b07:4a1c::2"),
]

private func state(_ physical: [String: Any]) -> NetworkDNS {
  NetworkDNS(store: tunnels.merging(physical) { $1 })
}

expect(state([:]), .offline, "only tunnels: offline")
expect(
  state(["State:/Network/Service/W/IPv4": v4("en0"), "State:/Network/Service/W/DNS": dns("192.168.1.1")]),
  .ready, "Wi-Fi with DHCP DNS: ready")
expect(
  state(["State:/Network/Service/W/IPv4": v4("en0")]), .noServers, "Wi-Fi up, DNS not published yet: no servers")
expect(
  state(["State:/Network/Service/W/IPv4": v4("en0"), "State:/Network/Service/W/DNS": dns()]),
  .noServers, "an empty server list is no servers")
expect(
  state(["State:/Network/Service/W/IPv4": v4("en0"), "Setup:/Network/Service/W/DNS": dns("1.1.1.1")]),
  .ready, "DNS set by hand in System Settings: ready")
expect(
  state(["Setup:/Network/Service/W/DNS": dns("1.1.1.1")]), .offline, "DNS set by hand on a network that is down: offline")
expect(
  state(["State:/Network/Service/W/IPv4": v4("en0"), "State:/Network/Service/E/DNS": dns("192.168.1.1")]),
  .noServers, "another service's servers do not count")
expect(
  state([
    "State:/Network/Service/W/IPv6": ["InterfaceName": "en0", "Router": "fe80::1"],
    "State:/Network/Service/W/DNS": dns("2606:4700:4700::1111"),
  ]), .ready, "IPv6-only network: ready")
expect(
  state(["State:/Network/Service/A/IPv6": ["InterfaceName": "awdl0", "Addresses": ["fe80::2"]]]),
  .offline, "link-local only: offline")

expect(NetworkDNS.offline.showDelay, nil, "offline: DNS stays hidden")
expect(NetworkDNS.ready.showDelay, 1, "ready: shown after configd has settled")
expect(NetworkDNS.noServers.showDelay, 5, "a network without DNS: shown anyway, later")

// Hiding and showing. The waits leave room for the timers' leeway (10%). Not started, so this Mac's real network does not interfere.
let queue = DispatchQueue(label: "test")
var calls: [Bool] = []
if let watcher = NetworkDNSWatcher(queue: queue, onChange: { calls.append($0) }) {
  print("this Mac now: \(watcher.current())")
  func after(_ seconds: TimeInterval, _ change: NetworkDNS? = nil) -> [Bool] {
    if let change { queue.sync { watcher.update(to: change) } }
    Thread.sleep(forTimeInterval: seconds)
    return queue.sync { calls }
  }
  expect(after(0, .ready), [], "already shown: nothing to do")
  expect(after(0, .offline), [false], "network lost: hidden at once")
  expect(after(0.3, .noServers), [false], "network up without servers yet: still hidden")
  expect(after(0.5, .ready), [false], "servers back: not shown yet")
  expect(after(0, .offline), [false], "lost again before showing")
  expect(after(1.2), [false], "the cancelled show never happens")
  expect(after(1.3, .ready), [false, true], "back for good: shown once")
  expect(after(0, .noServers), [false, true], "servers replaced while up: not hidden")
  expect(after(0, .offline), [false, true, false], "lost again: hidden")
  expect(after(6, .noServers), [false, true, false, true], "a network that never gets servers: shown anyway")
} else {
  failures += 1
  print("FAIL  the store cannot be watched")
}

print(failures == 0 ? "all passed" : "\(failures) failed")
exit(failures == 0 ? 0 : 1)
