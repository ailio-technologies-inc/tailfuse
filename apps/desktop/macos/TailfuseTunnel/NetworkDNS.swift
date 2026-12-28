// Whether the Mac's own network (Wi-Fi, Ethernet: not a VPN) has DNS servers, so the tunnel can hide
// its own while there are none. See README.md, "Beside the official Tailscale app".

import Foundation
import SystemConfiguration

enum NetworkDNS: Equatable {
  /// No network but tunnels.
  case offline
  /// A network with a router but no DNS servers: not published yet, or it really has none.
  case noServers
  case ready

  /// configd's per-service records: State: is what is up now, Setup: what the user typed in System
  /// Settings (such servers may appear only there).
  static let patterns = [
    "State:/Network/Service/[^/]+/(IPv4|IPv6|DNS)",
    "Setup:/Network/Service/[^/]+/DNS",
  ]

  init(store: [String: Any]) {
    self = .offline
    for (key, value) in store {
      let parts = key.split(separator: "/")  // State:, Network, Service, <id>, IPv4
      guard parts.count == 5, parts[0] == "State:", parts[4] == "IPv4" || parts[4] == "IPv6",
        let ip = value as? [String: Any], ip["Router"] != nil,
        let interface = ip["InterfaceName"] as? String,
        !interface.hasPrefix("utun"), !interface.hasPrefix("ipsec")
      else { continue }
      let hasServers = ["State:", "Setup:"].contains {
        let dns = store["\($0)/Network/Service/\(parts[3])/DNS"] as? [String: Any]
        return (dns?["ServerAddresses"] as? [String])?.isEmpty == false
      }
      if hasServers {
        self = .ready
        return
      }
      self = .noServers
    }
  }

  /// How long to wait before the tunnel shows its DNS servers; nil keeps them hidden. A second lets
  /// configd merge the network's servers first. A network without any gets the tunnel's anyway.
  var showDelay: TimeInterval? {
    switch self {
    case .offline: return nil
    case .noServers: return 5
    case .ready: return 1
    }
  }
}

/// Watches the store and says when the tunnel's DNS servers should be hidden (at once) or shown
/// (after `showDelay`). Use only on `queue`, where `onChange` is also called.
final class NetworkDNSWatcher {
  private let queue: DispatchQueue
  private let onChange: (Bool) -> Void
  private var store: SCDynamicStore!
  private var last: NetworkDNS = .ready
  private var pending: DispatchWorkItem?
  private(set) var visible = true

  /// nil when the store cannot be watched; the tunnel then always shows its servers.
  init?(queue: DispatchQueue, onChange: @escaping (Bool) -> Void) {
    self.queue = queue
    self.onChange = onChange
    var context = SCDynamicStoreContext(
      version: 0, info: Unmanaged.passUnretained(self).toOpaque(), retain: nil, release: nil, copyDescription: nil)
    let changed: SCDynamicStoreCallBack = { _, _, info in
      Unmanaged<NetworkDNSWatcher>.fromOpaque(info!).takeUnretainedValue().update()
    }
    guard let store = SCDynamicStoreCreate(nil, "com.ailio.tailfuse.tunnel" as CFString, changed, &context),
      SCDynamicStoreSetNotificationKeys(store, nil, NetworkDNS.patterns as CFArray)
    else { return nil }
    self.store = store
  }

  /// Sets `visible` for the network as it is now, without calling `onChange`, and starts watching.
  func start() {
    visible = current() != .offline
    SCDynamicStoreSetDispatchQueue(store, queue)
    update()
  }

  func stop() {
    pending?.cancel()
    pending = nil
    SCDynamicStoreSetDispatchQueue(store, nil)
  }

  func current() -> NetworkDNS {
    // An unreadable store must not hide the names for good.
    guard let all = SCDynamicStoreCopyMultiple(store, nil, NetworkDNS.patterns as CFArray) as? [String: Any]
    else { return .ready }
    return NetworkDNS(store: all)
  }

  private func update() { update(to: current()) }

  func update(to now: NetworkDNS) {
    if now == last { return }
    last = now
    pending?.cancel()
    pending = nil
    guard let delay = now.showDelay else { return set(false) }
    if visible { return }  // servers that are only being replaced: nothing to hide from
    let show = DispatchWorkItem { [weak self] in self?.set(true) }
    pending = show
    queue.asyncAfter(deadline: .now() + delay, execute: show)
  }

  private func set(_ show: Bool) {
    if show == visible { return }
    visible = show
    onChange(show)
  }
}
