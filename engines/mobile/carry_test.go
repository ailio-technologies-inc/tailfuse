package engine

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func importWith(t *testing.T, e *Engine, link string, states map[string][]byte) SyncResult {
	t.Helper()
	var r SyncResult
	if err := json.Unmarshal(mustOK(t, e, "import_setup", map[string]any{"link": link, "states": states}), &r); err != nil {
		t.Fatal(err)
	}
	return r
}

// Turning on all-apps mode carries the computer's own logins into the tunnel: the node starts
// with the app's tailscaled.state and needs no sign-in, so nothing is lost on the way.
func TestImportCarriesTheComputersLogins(t *testing.T) {
	dir := t.TempDir()
	fn := newFakeNet(t)
	e, _ := newTestEngine(t, fn, dir)
	if err := e.Start(dir); err != nil {
		t.Fatal(err)
	}
	defer e.Stop()
	mustOK(t, e, "set_unlocked", map[string]any{"on": true})

	state := []byte(`{"_machinekey":"bWs=","_current-profile":"cA=="}`)
	link := linkFor(map[string]any{"v": 1, "from": "Mac", "profiles": []map[string]any{
		{"name": "work", "suffixes": []string{".work.ts.net"}},
		{"name": "home", "suffixes": []string{".home.ts.net"}},
		{"name": "odd", "suffixes": []string{".odd.ts.net"}},
	}})
	r := importWith(t, e, link, map[string][]byte{"work": state, "odd": []byte(`not a state`)})
	if len(r.Carried) != 1 || r.Carried[0] != "work" {
		t.Fatalf("carried %v", r.Carried)
	}
	if len(r.Skipped) != 1 || r.Skipped[0].Name != "odd" {
		t.Fatalf("skipped %+v", r.Skipped)
	}
	got, err := os.ReadFile(filepath.Join(dir, "nodes", "work", "tailscaled.state"))
	if err != nil || !bytes.Equal(got, state) {
		t.Fatalf("state file %q %v", got, err)
	}
	c := readConfig(t, dir)
	if c.Profiles["work"].SignedOut || !c.Profiles["home"].SignedOut || !c.Profiles["odd"].SignedOut {
		t.Fatalf("signed out: work %v home %v odd %v", c.Profiles["work"].SignedOut, c.Profiles["home"].SignedOut, c.Profiles["odd"].SignedOut)
	}
	if n := fn.node("work"); n == nil || n.isClosed() {
		t.Fatal("work's node did not start with the carried login")
	}
	if fn.node("home") != nil {
		t.Fatal("home started without a login")
	}

	// Again, as when all-apps mode is switched on a second time: home, still signed out, takes the
	// login now; work, carried and running, is not replaced.
	work := fn.node("work")
	work.signIn(fakeState{Suffix: "work.ts.net", Account: "a@b"})
	other := []byte(`{"_machinekey":"b3RoZXI="}`)
	r = importWith(t, e, link, map[string][]byte{"work": other, "home": state})
	if len(r.Carried) != 1 || r.Carried[0] != "home" {
		t.Fatalf("second import carried %v", r.Carried)
	}
	if got, _ := os.ReadFile(filepath.Join(dir, "nodes", "work", "tailscaled.state")); !bytes.Equal(got, state) {
		t.Fatalf("a signed-in tailnet's state was replaced: %q", got)
	}
	if fn.node("work") != work || work.isClosed() {
		t.Fatal("work's signed-in node was restarted")
	}
	if n := fn.node("home"); n == nil || n.isClosed() {
		t.Fatal("home did not start with its carried login")
	}
}
