# The Mac tunnel: all-apps mode

Settings > **Every app** makes Tailfuse on the Mac work the way the Tailscale app does, for every
tailnet at once: ssh, database tools, Node, curl and browsers reach each tailnet by name and by
address, with no proxy settings.

Off (the default), the app runs one userspace `tailscaled` per tailnet behind its router and the
system PAC, so only proxy-aware programs reach the tailnets. On, those stand down and a
NetworkExtension packet tunnel runs the phones' Go engine instead (`engines/mobile`, design in
`engines/mobile/packets/DESIGN.md`). It claims `100.64.0.0/10`, `fd7a:115c:a1e0::/48` and
Tailfuse's own `198.18.0.0/15`, and answers the tailnets' names from a DNS server inside the tunnel
(split DNS, the names each tailnet owns only).

| Piece | Where |
| --- | --- |
| The system extension (`com.ailio.tailfuse.tunnel`) | `TailfuseTunnel/`: `PacketTunnelProvider.swift`, ported from the iPhone's `apps/mobile/targets/tunnel` |
| Installing, starting and messaging it, from inside the app | `TunnelControl/TunnelControl.swift`, a static library `src-tauri/build.rs` compiles and links |
| Its Rust face | `src-tauri/src/tunnel.rs` |
| The mode: the switch, the hand-over, the window's state | `src-tauri/src/allapps.rs` |
| Building it into Tailfuse.app and signing | `build-tunnel.sh` |

It is on by default: the first launch of a build that carries the tunnel turns it on
(`allapps::undecided`), and a try that fails (the extension not approved within ten minutes, say)
leaves the choice open, so the next launch tries again. Switching it off in Settings is kept.

Turning it on carries the setup over with the link a phone scans (`sync::link`, engine
`import_setup`): every tailnet, its domains and its local ports. Each tailnet's login goes with it:
the app hands the tunnel its own `profiles/<name>/tailscaled.state` (engine `import_setup`'s
`states`), with the app's nodes already stopped, so the tunnel's node carries on as the same device,
at the same addresses, with no new sign-in. Only a tailnet the app had no login for signs in, in the
browser. A tailnet already signed in inside the tunnel keeps its own login.

## Building

```sh
engines/mobile/scripts/build-engine.sh macos      # the engine framework (git-ignored)
export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID1234)"
export APPLE_TEAM_ID=TEAMID1234
cd apps/desktop && npm run tauri build -- --bundles app   # Tauri signs with APPLE_SIGNING_IDENTITY
TF_APP_PROFILE=~/…/Tailfuse_Developer_ID.provisionprofile \
TF_TUNNEL_PROFILE=~/…/Tailfuse_Tunnel_Developer_ID.provisionprofile \
  macos/build-tunnel.sh src-tauri/target/release/bundle/macos/Tailfuse.app --notarize
```

The repo carries no Apple account details. The entitlements and the extension's `Info.plist` say
`__TEAM_ID__`, and `build-tunnel.sh` fills in `APPLE_TEAM_ID` when it signs. With `--assemble-only`
it leaves the placeholder for the release's notarize step, which reads the team ID from the
app's provisioning profile.

macOS loads the extension only when Tailfuse.app is in `/Applications`, signed with the profiles,
and notarized. The first time, it asks the person to allow the extension (System Settings > Login
Items & Extensions) and to allow a VPN configuration.

## What the Apple account needs

- `com.ailio.tailfuse`: Network Extensions (on) and **System Extension** (to turn on).
- `com.ailio.tailfuse.tunnel`: Network Extensions (on).
- A **Developer ID** provisioning profile for each, with the Developer ID Application certificate.

The App Store Connect key on the owner's laptop can read the account but not change it (403), so
these are made by hand at developer.apple.com, or with a key that has the Admin role.

## In a release

Releases ship the tunnel. The release build on the Mac mini (infra `tailfuse-release-macos`) runs
`build-engine.sh macos` and `build-tunnel.sh --assemble-only`, which puts the extension in the
bundle unsigned. The cluster's `tailfuse-notarize` (rcodesign, on Linux) then fills in
`__TEAM_ID__` from the app's provisioning profile, embeds the two
Developer ID profiles from its secret store (infra `bake-host/signing-secrets.json`), signs the
extension with `TailfuseTunnel/TailfuseTunnel.entitlements` and the app with
`Tailfuse.entitlements`, and notarizes and staples. Both profiles expire in 2044. A build
without the extension hides the switch (`allapps::available`).

## Beside the official Tailscale app

The Tailscale app, connected to any tailnet, holds `100.64.0.0/10` and `fd7a:115c:a1e0::/48`
first. macOS then installs the tunnel's routes to those ranges scoped to the tunnel's interface
(`netstat -rn` shows them with the `I` flag), so only sockets bound to it use them: the kernel sends
a real `100.x` address to the Tailscale app, which does not know that device, and the connection
times out. Tailfuse's own `198.18.0.0/15` and `fd5e:9b07:4a1c::/48` stay the tunnel's alone.

The engine watches for this (`engines/mobile/ranges.go`): when the tunnel starts and on every
change to the routing table, it looks for another interface with an unscoped route inside the
Tailscale ranges (or the tunnel's own route to them left scoped). While it finds one, the tunnel
is in **synthetic-only mode**: its DNS answers every name a tailnet owns with a synthetic address
(`198.18.x.x`, and its v6 range) mapped to that device, never the real `100.x` one, so names reach
the right tailnet in every app. Those answers have the short 60-second TTL of real ones, and the
real addresses come back when the other client lets go of the ranges. A name two tailnets claim is
still refused.

The routes do the rest, as they do for the Tailscale app: in this mode every address one of the
tunnel's tailnets alone has (its online devices, learned each round) also gets a host route into the
tunnel, `/32` or `/128` (`engines/mobile/hostroutes.go`). A host route is more specific than the
other client's `/10`, so it is the tunnel's, unscoped. So a bare `100.x` address of a tailnet
device works, and so does a public DNS name that points at one (`npm.ailio.dev` and
`admin.clinicly.ailio.dev`, CNAMEs of `tailnet-gateway.ailio.dev` at `100.99.62.54`), without the
tunnel ever answering that name. An address two tailnets have, or one on this Mac's own interfaces
(the Tailscale app's own), gets no route and stays the other client's. A route, once added, stays
while the other client holds the ranges, even after its device goes offline, so a device coming and
going does not re-apply the tunnel's settings; they all go when the ranges come back. Remembered
names are re-checked every learning round through the tunnel's own answers (`RouteTable.SetUnmap`),
so synthetic answers do not make the tunnel forget them. The window says so (Settings > Every app: "Synthetic-only mode: utun6 holds the Tailscale
range…"), the engine's state has it as `all_apps_range_holder`, and `tailfuse status` prints it from
what the app last heard (`all-apps-status.json` beside the config). A device that has not been
seen online since the tunnel started has no route yet: its name still works, its bare address once
it is learned (within the 30-second learning round).

The Tailscale app, when it handles the Mac's DNS, reads the Mac's own servers on each network change
to forward other names to them. While the network has none (Wi-Fi reconnecting), the tunnel's servers
are the only ones left, and the app takes those, though they are only for the tailnets' domains. The
tunnel refuses other names, and the app sends its queries out of the physical interface anyway, so
every lookup on the Mac fails until the app reads again. So the tunnel hides its DNS servers while no
physical network is up and shows them a second after the network's own are back
(`TailfuseTunnel/NetworkDNS.swift`, tested by `test-tunnel.sh`). Tailnet names do not resolve in
between; the routes stay.

## The window in all-apps mode

The window, the tray and the menu-bar icon read the tunnel's engine. Signing in, switching a
tailnet on or off and signing in to a new tailnet go to it directly; adding or removing a tailnet,
a domain or a local port, and a tailnet's exit node or subnet routes, are saved to the app's
config as before and sent to the tunnel at once (`allapps::plan`, one request per difference), so
switching all-apps mode off later finds the same setup.

## Open work

- A tailnet first signed in from the tunnel exists only in the tunnel's engine; switching all-apps
  mode off does not bring it to the app's own nodes.
- Windows and Linux: not started (a WinTun / TUN equivalent of the same engine).
