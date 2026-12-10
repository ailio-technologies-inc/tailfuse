<p align="center"><img src="brand/app-icon.svg" width="96" height="96" alt=""></p>

<h1 align="center">Tailfuse</h1>

<p align="center"><strong>Several Tailscale tailnets, online at once.</strong><br>
No VM, no daemon conflicts, no account switching. macOS, Windows and Linux.</p>

<p align="center">
  <a href="https://tailfuse.com/download"><strong>Download</strong></a> ·
  <a href="https://tailfuse.ailio.dev">tailfuse.ailio.dev</a> ·
  <a href="#use-with-ai-assistants-mcp">MCP server</a> ·
  <a href="https://github.com/ailio-technologies-inc/tailfuse/releases">Releases</a>
</p>

<p align="center"><img src="docs/screenshots/app.png" width="560" alt="The Tailfuse window: three tailnets, two connected, a local port to a database, and a check for where an address goes."></p>

Tailfuse runs one embedded Tailscale node (userspace-mode `tailscaled`) per tailnet and a loopback router that dispatches traffic by hostname suffix. A menu-bar app drives both.

<table>
<tr>
<td width="50%" valign="top"><img src="docs/screenshots/panel.png" alt="The menu-bar panel: each tailnet with its own switch."><br><sub><b>The menu-bar panel.</b> Each tailnet has its own switch; one click opens the window.</sub></td>
<td width="50%" valign="top"><img src="docs/screenshots/settings.png" alt="License and settings: licensed, open at login, the command line, MCP and the system proxy."><br><sub><b>License and settings.</b> Open at login, the <code>tailfuse</code> command, MCP setup and the system proxy.</sub></td>
</tr>
</table>

```
┌────────────────────────── one machine ──────────────────────────┐
│  Browser / curl / ssh / db client                               │
│        │                                                        │
│        ▼                                                        │
│  tailfuse router  127.0.0.1:43100  (SOCKS5 + HTTP CONNECT + PAC)│
│   nas.home-lab.ts.net ──► profile "personal" ──► tailscaled #1  │
│   wiki.work.ts.net    ──► profile "work"     ──► tailscaled #2  │
│   anything else       ──► DIRECT (strict no-fallback)           │
└─────────────────────────────────────────────────────────────────┘
```

## Why not two Tailscale daemons?

Two full daemons fight over routes, `/etc/resolv.conf`, and firewall rules. Tailfuse avoids that by running each tailnet in userspace networking mode, which uses no TUN device and changes no routes or DNS settings. If the official Tailscale client is installed, it keeps the primary tailnet and Tailfuse leaves it alone.

## Install

```sh
brew install --cask ailio-technologies-inc/tap/tailfuse   # macOS: the menu-bar app (signed and notarized)
winget install ailio-technologies-inc.tailfuse      # Windows
# or: cargo install --git https://github.com/ailio-technologies-inc/tailfuse tailfuse-cli
```

Or download the app for your platform from [tailfuse.com/download](https://tailfuse.com/download). The desktop app includes Tailscale's `tailscale` and `tailscaled` binaries, so neither the Tailscale app nor a separate Tailscale installation is needed. A CLI installed from source still uses a system Tailscale installation unless `TAILSCALED_PATH` and `TAILSCALE_PATH` are set.

To set it up with an AI assistant, use the *Set up with AI* button on [tailfuse.ailio.dev](https://tailfuse.ailio.dev). It copies a prompt for Claude, ChatGPT or Cursor that installs Tailfuse, writes your config and signs you in to each tailnet. The full reference for assistants is at [tailfuse.com/llms.txt](https://tailfuse.com/llms.txt).

## Quick start

```sh
tailfuse init                                   # starter config
$EDITOR ~/.config/tailfuse/config.yaml          # one profile per tailnet
tailfuse profile login personal                 # browser auth, once per tailnet
tailfuse profile login work
tailfuse up                                     # router + system PAC
```

Then use the hostnames directly: `https://nas.home-lab.ts.net` and `https://wiki.work.ts.net` load in adjacent tabs, each on its own tailnet. `Ctrl-C` removes the PAC.

```yaml
# ~/.config/tailfuse/config.yaml
version: 1
router:
  listen: 127.0.0.1:43100
profiles:
  personal:
    suffixes: [.home-lab.ts.net]
  work:
    suffixes: [.work.ts.net, .internal.example]
    accept_routes: true          # behind a subnet router
    exit_node: exit-us           # optional per-tailnet exit node
    auth_key: tskey-auth-...     # optional unattended login
    serve:                       # optional: publish a local service on this tailnet
      - { port: 443, target: "http://localhost:3000" }   # funnel: true for the public internet
tunnels:
  - name: prod-db
    profile: work
    listen: 127.0.0.1:5432
    target: db.work.ts.net:5432  # `psql -h 127.0.0.1 -p 5432`
```

A profile also takes Tailscale's own node settings: `hostname`, `advertise_routes`, `advertise_exit_node`, `exit_node_allow_lan_access`, `ssh` (Linux only), `shields_up`, `advertise_tags` and `ephemeral`. `tailfuse profile add` has a flag for each.

Suffix ownership is strict. Each suffix belongs to exactly one profile, and validation rejects overlapping suffixes. A hostname no profile owns is refused instead of being routed elsewhere, and that refusal is what keeps the tailnets isolated from each other.

## Usage

| Command | What it does |
|---|---|
| `tailfuse up [--no-pac]` | Start everything; sets the system PAC (macOS `networksetup` / Windows registry), clears it on exit |
| `tailfuse down` | Clear the system PAC |
| `tailfuse status` | Per-profile state, hostname, Tailscale IPs |
| `tailfuse test <host>` | Show which profile owns a hostname |
| `tailfuse profile add/remove/list/login <name>` | Manage profiles; `login` signs one in through the browser |
| `tailfuse profile import <name>` | Add the tailnet the official Tailscale app is signed in to, and sign it in |
| `tailfuse ssh user@host.work.ts.net` | SSH through the owning profile (system `ssh` + ProxyCommand) |
| `tailfuse run curl http://wiki.work.ts.net` | Run any command with proxy env (`socks5h`, remote DNS) |
| `tailfuse env` | Print the proxy env for your shell |
| `tailfuse tunnel add prod-db --listen 127.0.0.1:5432 --target db.work.ts.net:5432 --profile work` | Pin a local port to a tailnet service |
| `tailfuse ts work netcheck` | Run any `tailscale` subcommand against one profile's node |
| `tailfuse file work cp ./a.txt host:` / `file work get .` | Taildrop: send or receive files |
| `tailfuse cert work this-mac.work.ts.net` | Get a Let's Encrypt certificate for the node's MagicDNS name |
| `tailfuse lock work status` | Tailnet lock |
| `tailfuse ping work host` / `tailfuse whois work 100.x.y.z` | Ping a device (direct or relayed), or see who is behind an IP |
| `tailfuse phone` | Show a QR code that sets up the same tailnets in the phone app (setup only, no keys) |
| `tailfuse serve-pac` | Just the PAC URL, for manual browser configuration |

## How it works

- **Profiles:** one `tailscaled --tun=userspace-networking` subprocess per tailnet, with its own state dir, socket, and dedicated local SOCKS5 port. Nothing touches the kernel routing table.
- **Router:** a single loopback listener accepts both SOCKS5 and HTTP CONNECT, matches the destination hostname against suffix ownership (longest match wins), and forwards to that profile's SOCKS5. A name no profile owns is refused, with no fallback.
- **Names a tailnet serves:** beyond your suffixes, each tailnet's own split-DNS domains route to it automatically, and so does a custom domain pointed at one of its devices (like `ailio.dev` resolving to a `100.x` address). Tailfuse finds such a name the first time it resolves it, remembers that exact host, and re-checks it every 30 seconds. An address or domain two tailnets both claim is refused, never guessed.
- **PAC:** a generated proxy auto-config sends owned suffixes through the router and everything else direct. A name it does not list is resolved once, and goes through the router only if it resolves into Tailscale's range (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`). Each route is named both `SOCKS5` and `SOCKS`, because Safari and other apps on the system proxy only understand the second. The PAC is served live at `/tailfuse.pac` and applied to the OS on `up`.
- **HTTPS-only hosts:** when a tailnet host refuses port 80, the router answers an `http://` request with a redirect to `https://` instead of a reset.
- **Isolation:** profiles share no state, sockets, or routes, and config validation rejects overlapping suffixes.

## Desktop app

A Tauri menu-bar app (`apps/desktop/`) wraps the same core and bundles its own pinned Tailscale runtime. On macOS it is an accessory app: no Dock icon, a menu-bar panel with a switch per tailnet, and a window for everything else. Signing in opens Tailscale's browser flow, and the tailnet's name and account fill themselves in. Credentials sit in the macOS Keychain or Windows Credential Manager, never in the config file. By default it runs entirely as your user, with no root helper and no kernel extension; the one system setting it touches is the PAC URL. It asks once before setting it, and never overwrites a PAC URL it did not set.

Each tailnet has an Options window for its Tailscale settings (exit node, subnet routes, LAN access, shields-up, tags, Serve and Funnel), Taildrop (send with the file picker, receive to Downloads), an HTTPS certificate and tailnet lock. There is also a box for running any `tailscale` command against one tailnet.

**Every app (macOS).** The proxy reaches only programs that honor the system proxy. Every app mode, on by default (Settings > Every app switches it off), runs a NetworkExtension packet tunnel with the phone apps' engine, so every program (ssh, database tools, Node, curl) reaches every tailnet by name and by `100.x` address, the way the Tailscale app does for one. Turning it on hands each tailnet's login to the tunnel, so nothing signs in again. macOS asks you to allow the system extension and a VPN configuration the first time. Releases ship it signed and notarized, and an app update also replaces the running extension and reconnects it. A build without the extension (a local `tauri dev`, say) hides the switch. While the official Tailscale app (or another VPN on the `100.64.0.0/10` range) is connected, macOS gives it the Tailscale ranges, so the tunnel switches to synthetic-only mode: every tailnet name is answered with one of Tailfuse's own `198.18.x.x` addresses, and each device of Tailfuse's tailnets gets its own host route, more specific than the other client's, so bare `100.x` addresses and public names that point at a tailnet device reach it too. The window and `tailfuse status` say when this is on. See [apps/desktop/macos/README.md](apps/desktop/macos/README.md).

To set up the phone app, open Settings and choose Set up your phone (or run `tailfuse phone`). The code carries your tailnets, their suffixes and local ports; it never carries passwords, auth keys or the license, so you sign in to each tailnet once on the phone.

The app updates itself. It checks the latest GitHub release's `latest.json` a minute after launch and every six hours, installs a newer version in the background, and relaunches into it once Tailfuse is off, so a session is never cut. Every update is signed with the Tailfuse updater key and verified against the public key built into the app; there is no update server beyond GitHub Releases.

```sh
moon run desktop:dev    # develop (npm ci, build the bundled Tailscale sidecars, then tauri dev)
scripts/screenshots.sh  # re-take docs/screenshots and the site's hero shots
```

Releasing is one command; see [docs/RELEASING.md](docs/RELEASING.md).

## Use with AI assistants (MCP)

`tailfuse mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server on stdio. It lets Claude, Cursor and other MCP clients see your tailnets and reach their services through Tailfuse, under the same rule as everything else: only hostnames a tailnet owns are reachable.

```sh
claude mcp add tailfuse -- tailfuse mcp        # Claude Code
```

Or in any client's MCP config: `{"command": "tailfuse", "args": ["mcp"]}`.

| Tool | What it does |
|---|---|
| `tailfuse_status` | Each tailnet's state, account, suffixes, this computer's name and IPs |
| `tailfuse_list_devices` | Devices on a tailnet: name, DNS name, IPs, OS, online (filter by tailnet, text, online) |
| `tailfuse_which_tailnet` | Which tailnet a hostname or URL goes to |
| `tailfuse_http_request` | An HTTP(S) request to a tailnet service (status, headers, up to 64 KB of body) |
| `tailfuse_check_port` | Whether a TCP port on a tailnet host accepts connections |
| `tailfuse_set_connected` | Connect or disconnect one tailnet |

It works against the running Tailfuse (the app, or `tailfuse up`).

## Repo layout

| Path | What |
|---|---|
| `crates/tailfuse-core` | Config, per-tailnet daemon management, loopback router, PAC, tunnels, system proxy, licensing |
| `crates/tailfuse-cli` | The `tailfuse` binary (also used by the app's SSH path) |
| `crates/licgen` | Vendor-only license key signer (not distributed) |
| `apps/desktop/` | Tauri menu-bar app (Rust + vanilla frontend), with automatic updates |
| `apps/desktop/macos/` | The macOS Every app tunnel: a NetworkExtension system extension and its Swift control library |
| `apps/site/` | tailfuse.ailio.dev (tailfuse.com keeps the download, update and API paths): a Cloudflare Worker with static assets (downloads, license keys, Stripe receipts) |
| `apps/mobile/` | The iOS and Android app: an Expo interface plus native VPN shells (not yet released) |
| `engines/mobile/` | The Go engine behind the phone apps and the macOS tunnel, with the gomobile bindings (`scripts/build-engine.sh`) |
| `brand/` | The icon and mark sources; `scripts/gen-icons.sh` renders every app icon from them |
| `scripts/` | `release.sh` (cut a release), `screenshots.sh`, `gen-icons.sh`, `notarize-macos.sh` (manual fallback) |
| `docs/` | `RELEASING.md` and the screenshots |

## Working in the repo

Tool versions (Rust, Go, Node, moon) are pinned in `mise.toml`; [moon](https://moonrepo.dev) runs the tasks, using those tools from your PATH. Tasks are defined in each project's `moon.yml`.

```sh
mise install                  # once: installs the pinned tools
moon query projects           # the projects: desktop, site, core, cli, licgen, mobile, mobile-engine
moon run core:test            # one task in one project
moon run :test                # a task in every project that has it
moon run core:clippy cli:clippy licgen:clippy desktop:check
moon run site:check           # bundles the Worker without deploying (wrangler --dry-run)
moon ci                       # the tasks affected by your changes (GitHub CI calls explicit moon run targets)
```

Cargo is one workspace with one `target/` at the root; moon does not cache it, cargo does. `cargo` commands work as usual inside the pinned toolchain.

## Phone apps

There are iOS and Android apps in `apps/mobile`: an Expo (React Native) interface over a Go engine in `engines/mobile` that runs one embedded Tailscale node per tailnet, with the same hostname-suffix routing as the desktop core. Two tailnets are free; more are a one-time in-app purchase. By default every app on the phone reaches every tailnet, by name and by raw `100.x` address, the way the Tailscale app does for one: the engine routes Tailscale's ranges into the VPN and hands each packet to the owning tailnet's WireGuard engine, giving devices that two tailnets number alike their own stable `198.18.x.x` address. A switch in Settings drops back to proxy mode, where only browsers and other proxy-aware apps do. Each tailnet has its own Tailscale options (exit node, shared subnets, shields-up) and Taildrop for sending and receiving files. They are not released yet: proxy mode has run on an iPhone, all-apps mode not yet on a device.

```sh
cd apps/mobile && npm ci && npx expo start --web    # preview the interface in a browser, with a mock engine
engines/mobile/scripts/build-engine.sh ios          # build the engine bindings (or: android, macos, all)
moon run mobile-engine:test mobile:typecheck mobile:test
```

The interface needs a development build (`expo prebuild` or EAS) to run the real engine, not Expo Go. See `apps/mobile/README.md` and `engines/mobile/README.md`.

## Pricing

Tailfuse is free forever for up to 2 tailnet profiles. More profiles need a license key, which is by optional donation: get one at [tailfuse.ailio.dev](https://tailfuse.ailio.dev/#pricing) for any amount from $0 up, and it includes every future update. Keys are signed and verified offline, so there is no phone-home, no account and no telemetry.

```sh
tailfuse license activate tailfuse_eyJ...__...
```

## License

MIT; see [LICENSE](LICENSE). `tailscaled`/`tailscale` are separate Tailscale binaries, subject to the Tailscale terms. Tailfuse is an independent tool, not affiliated with or endorsed by Tailscale Inc.
