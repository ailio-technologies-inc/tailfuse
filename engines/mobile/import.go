package engine

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

// SyncVersion is the setup-code format this engine reads.
const SyncVersion = 1

const maxSyncLink = 64 << 10

var (
	errNotSyncCode = errors.New("that is not a tailfuse sync code")
	errNewerCode   = errors.New("that code is from a newer tailfuse")
)

type syncProfile struct {
	Name     string   `json:"name"`
	Account  string   `json:"account"`
	Suffixes []string `json:"suffixes"`
	// accept_routes and exit_node are in the format too; the engine has no
	// such settings yet, so they are ignored.
	// TailscaleLogs: the tailnet requires Tailscale's logging and the person
	// allowed it on the computer the link came from (API.md, "Tailscale's
	// logging"). Kept for the tailnet here, new or already present.
	TailscaleLogs bool `json:"tailscale_logs,omitempty"`
}

type syncSetup struct {
	V        int           `json:"v"`
	From     string        `json:"from"`
	Profiles []syncProfile `json:"profiles"`
	Tunnels  []Tunnel      `json:"tunnels"`
}

// SyncSkip is one thing an import left out, and why.
type SyncSkip struct {
	Name   string `json:"name"`
	Reason string `json:"reason"`
}

// SyncResult is the import_setup result. Names are the ones in the code
// (the computer's); an added tailnet may be saved under another name when
// the computer's is taken or not valid here.
type SyncResult struct {
	From         string     `json:"from"`
	Added        []string   `json:"added"`
	Already      []string   `json:"already"`
	NeedsUnlock  []string   `json:"needs_unlock"`
	TunnelsAdded []string   `json:"tunnels_added"`
	Skipped      []SyncSkip `json:"skipped"`
	// Carried: tailnets that came with the computer's own login (ImportSetupWith's states), so
	// they need no sign-in here.
	Carried []string `json:"carried,omitempty"`
}

// maxNodeState caps one carried tailscaled.state; a real one is a few KiB.
const maxNodeState = 1 << 20

// validNodeState reports whether b looks like a Tailscale state file (ipn/store's FileStore: a
// JSON object of key -> base64 bytes) that holds a node's machine key.
func validNodeState(b []byte) bool {
	if len(b) == 0 || len(b) > maxNodeState {
		return false
	}
	var m map[string][]byte
	if json.Unmarshal(b, &m) != nil {
		return false
	}
	_, ok := m["_machinekey"]
	return ok
}

// ParseSyncLink decodes a tailfuse://sync link.
func ParseSyncLink(link string) (*syncSetup, error) {
	link = strings.TrimSpace(link)
	if len(link) > maxSyncLink {
		return nil, errNotSyncCode
	}
	u, err := url.Parse(link)
	if err != nil || !strings.EqualFold(u.Scheme, "tailfuse") || !strings.EqualFold(u.Host, "sync") {
		return nil, errNotSyncCode
	}
	q := u.Query()
	if v := q.Get("v"); v != "" && v != "1" {
		if n, err := strconv.Atoi(v); err == nil && n > SyncVersion {
			return nil, errNewerCode
		}
		return nil, errNotSyncCode
	}
	d := strings.TrimRight(q.Get("d"), "=")
	if d == "" {
		return nil, errNotSyncCode
	}
	raw, err := base64.RawURLEncoding.DecodeString(d)
	if err != nil {
		return nil, errNotSyncCode
	}
	var s syncSetup
	if err := json.Unmarshal(raw, &s); err != nil {
		return nil, errNotSyncCode
	}
	switch {
	case s.V > SyncVersion:
		return nil, errNewerCode
	case s.V != SyncVersion:
		return nil, errNotSyncCode
	}
	return &s, nil
}

// ImportSetup sets this phone up like the computer that made the code:
// new tailnets are added signed out, ports are added where they can be.
// With dryRun it reports and changes nothing. Works while off.
func (e *Engine) ImportSetup(link string, dryRun bool) (*SyncResult, error) {
	return e.ImportSetupWith(link, dryRun, nil)
}

// ImportSetupWith is ImportSetup that also takes the computer's own Tailscale state for some of
// the link's tailnets (states, by the link's names: each one's tailscaled.state). On the same
// computer, turning on all-apps mode, the tunnel's node then carries on as the app's node did:
// same device, same addresses, no new sign-in. A state goes to a tailnet the import adds, or to
// one already here that is not signed in (SignedOut, or its node waiting for a login); a
// signed-in tailnet keeps its own. One that is not a state file is skipped, and that tailnet is
// added signed out as before.
func (e *Engine) ImportSetupWith(link string, dryRun bool, states map[string][]byte) (*SyncResult, error) {
	setup, err := ParseSyncLink(link)
	if err != nil {
		return nil, err
	}
	e.opMu.Lock()
	defer e.opMu.Unlock()
	if err := e.reloadLocked(); err != nil {
		return nil, err
	}
	cfg := e.cfg.Clone()
	res := &SyncResult{From: setup.From, Added: []string{}, Already: []string{}, NeedsUnlock: []string{}, TunnelsAdded: []string{}, Skipped: []SyncSkip{}, Carried: []string{}}
	carry := map[string][]byte{} // local name -> state to write
	restart := map[string]bool{} // existing tailnets whose node is replaced
	stateFor := func(linkName string) []byte {
		b, ok := states[linkName]
		if !ok {
			return nil
		}
		if !validNodeState(b) {
			res.Skipped = append(res.Skipped, SyncSkip{linkName, "its login is not a Tailscale state file, so it needs a sign-in"})
			return nil
		}
		return b
	}

	// link profile name -> name on this phone, for the profiles that exist after the import
	logsAllowed := false // an existing tailnet's logging, newly allowed by the link
	local := map[string]string{}
	locked := map[string]bool{}
	seenLink := map[string]bool{}
	owners := func() map[string]string {
		m := map[string]string{}
		for n, p := range cfg.Profiles {
			for _, s := range p.Suffixes {
				m[NormalizeSuffix(s)] = n
			}
		}
		return m
	}
	for _, sp := range setup.Profiles {
		label := sp.Name
		if seenLink[sp.Name] && sp.Name != "" {
			res.Skipped = append(res.Skipped, SyncSkip{label, "it is in the code twice"})
			continue
		}
		seenLink[sp.Name] = true
		var suffixes []string
		valid := true
		for _, raw := range sp.Suffixes {
			s := NormalizeSuffix(raw)
			if len(s) < 2 || !strings.HasPrefix(s, ".") || strings.ContainsAny(s, " /:@") {
				valid = false
				break
			}
			dup := false
			for _, x := range suffixes {
				dup = dup || x == s
			}
			if !dup {
				suffixes = append(suffixes, s)
			}
		}
		if !valid || len(suffixes) == 0 {
			res.Skipped = append(res.Skipped, SyncSkip{label, "its addresses are not valid"})
			continue
		}
		own, existing := owners(), ""
		for _, s := range suffixes {
			if n, ok := own[s]; ok {
				existing = n
				break
			}
		}
		if existing != "" {
			// One imported before the link carried the flag sits refused ("requires Tailscale's
			// logging"); the person's own computer says they allowed it, so it is, without a re-add.
			if sp.TailscaleLogs && cfg.Profiles[existing] != nil && !cfg.Profiles[existing].TailscaleLogs {
				cfg.Profiles[existing].TailscaleLogs = true
				logsAllowed = true
			}
			res.Already = append(res.Already, label)
			local[sp.Name] = existing
			if b := stateFor(sp.Name); b != nil && e.needsLoginLocked(existing, cfg.Profiles[existing]) {
				cfg.Profiles[existing].SignedOut = false
				carry[existing], restart[existing] = b, true
				res.Carried = append(res.Carried, label)
			}
			continue
		}
		if len(cfg.Profiles) >= FreeProfiles && !cfg.Unlocked {
			res.NeedsUnlock = append(res.NeedsUnlock, label)
			locked[sp.Name] = true
			continue
		}
		name := sp.Name
		if !ValidProfileName(name) || cfg.Profiles[name] != nil {
			name = NameForTailnet(func(n string) bool { return cfg.Profiles[n] != nil }, SignedIn{
				Suffix: strings.TrimPrefix(suffixes[0], "."), Account: strings.TrimSpace(sp.Account),
			})
		}
		cfg.Profiles[name] = &Profile{Suffixes: suffixes, SignedOut: true, TailscaleLogs: sp.TailscaleLogs}
		local[sp.Name] = name
		res.Added = append(res.Added, label)
		if b := stateFor(sp.Name); b != nil {
			cfg.Profiles[name].SignedOut = false
			carry[name] = b
			res.Carried = append(res.Carried, label)
		}
	}

	taken := map[string]bool{}
	listens := map[string]bool{}
	for _, t := range cfg.Tunnels {
		taken[t.Name] = true
		if l, err := normalizeTunnelListen(t.Listen); err == nil {
			listens[l] = true
		}
	}
	own := e.opts.Listen
	e.mu.RLock()
	if e.router != nil {
		own = e.router.Addr()
	}
	e.mu.RUnlock()
	for _, t := range setup.Tunnels {
		skip := func(reason string) { res.Skipped = append(res.Skipped, SyncSkip{t.Name, reason}) }
		t.Name, t.Target = strings.TrimSpace(t.Name), strings.TrimSpace(t.Target)
		prof, ok := local[t.Profile]
		switch {
		case t.Name == "":
			skip("it has no name")
			continue
		case locked[t.Profile]:
			skip("its tailnet needs the unlock")
			continue
		case !ok:
			skip("its tailnet is not on this phone")
			continue
		case taken[t.Name]:
			skip("a local port with that name already exists")
			continue
		}
		listen, err := normalizeTunnelListen(t.Listen)
		if err != nil {
			skip("its port is not valid here")
			continue
		}
		if listen == own || listen == e.opts.Listen {
			skip("that port is Tailfuse's own")
			continue
		}
		if listens[listen] {
			skip("that port is already used by another local port")
			continue
		}
		if _, _, err := splitTarget(t.Target); err != nil {
			skip("its service is not valid")
			continue
		}
		taken[t.Name], listens[listen] = true, true
		cfg.Tunnels = append(cfg.Tunnels, Tunnel{Name: t.Name, Listen: listen, Target: t.Target, Profile: prof})
		res.TunnelsAdded = append(res.TunnelsAdded, t.Name)
	}

	if err := cfg.Validate(); err != nil {
		return nil, err
	}
	// logsAllowed alone is a change to save: an import that adds nothing still lets an existing
	// tailnet's logging through (TestSyncCarriesTailscaleLogs).
	if dryRun || (len(res.Added) == 0 && len(res.TunnelsAdded) == 0 && !logsAllowed && len(carry) == 0) {
		return res, nil
	}
	// A node replaced by a carried login stops first, so it cannot write its own state over it.
	for name := range restart {
		e.stopNodeLocked(name)
	}
	for name, b := range carry {
		if err := writeNodeState(e.nodeDir(name), b); err != nil {
			return nil, fmt.Errorf("could not save the login for %s: %w", name, err)
		}
	}
	if err := e.commitLocked(cfg); err != nil {
		return nil, err
	}
	if e.Running() {
		e.tunnels.sync(cfg.Tunnels)
		for name := range carry {
			if shouldRun(cfg.Profiles[name]) {
				e.stopNodeLocked(name)
				e.startNodeLocked(name)
			}
		}
		e.reconcileLogsLocked()
	}
	return res, nil
}

// needsLoginLocked: an existing tailnet that a carried login may replace. One signed in (or
// paused, its state kept for later) keeps its own.
func (e *Engine) needsLoginLocked(name string, p *Profile) bool {
	if p == nil || p.Paused {
		return false
	}
	if p.SignedOut {
		return true
	}
	if _, err := os.Stat(filepath.Join(e.nodeDir(name), "tailscaled.state")); errors.Is(err, os.ErrNotExist) {
		return true
	}
	e.mu.RLock()
	ne := e.nodes[name]
	e.mu.RUnlock()
	if ne == nil || ne.node == nil {
		return false
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	s, err := ne.node.Status(ctx)
	return err == nil && (s.State == StateNeedsLogin || s.AuthURL != "")
}

// writeNodeState puts a carried tailscaled.state where the node's tsnet.Server reads it
// (tsnet: Dir/tailscaled.state), replacing what a never-signed-in node left there.
func writeNodeState(dir string, b []byte) error {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	tmp := filepath.Join(dir, "tailscaled.state.carried")
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, filepath.Join(dir, "tailscaled.state"))
}
