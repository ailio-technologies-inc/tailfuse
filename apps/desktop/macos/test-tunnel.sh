#!/usr/bin/env bash
# Tests the parts of the Mac tunnel that need neither the engine nor NetworkExtension.
# Needs only Xcode's command line tools.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
xcrun swiftc -module-name TailfuseTunnelTests -target "$(uname -m)-apple-macos13.0" -o "$work/tests" \
	"$here/TailfuseTunnel/NetworkDNS.swift" "$here/TailfuseTunnelTests/main.swift"
"$work/tests"
