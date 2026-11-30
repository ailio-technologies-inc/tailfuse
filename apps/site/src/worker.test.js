// node --test src/worker.test.js (moon run site:test). The host routing: pages move to tailfuse.ailio.dev, the
// machine paths stay on tailfuse.com.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import worker, { isMachinePath, siteOrigin } from './worker.js';

const ASSET = 'asset';
const env = {
  ASSETS: { fetch: async (req) => new Response(ASSET, { headers: { 'x-asset-url': req.url } }) },
};
const ctx = { waitUntil() {} };
const call = (url, init) => worker.fetch(new Request(url, init), env, ctx);

const PAGES = ['/', '/privacy', '/terms', '/llms.txt', '/sitemap.xml', '/robots.txt', '/og.png', '/no-such-page'];

for (const host of ['tailfuse.com', 'www.tailfuse.com']) {
  for (const path of PAGES) {
    test(`GET ${host}${path} is a 301 to tailfuse.ailio.dev`, async () => {
      const res = await call(`https://${host}${path}?a=1&b=two`);
      assert.equal(res.status, 301);
      assert.equal(res.headers.get('location'), `https://tailfuse.ailio.dev${path}?a=1&b=two`);
    });
  }
  test(`HEAD ${host}/privacy is a 301 too`, async () => {
    const res = await call(`https://${host}/privacy`, { method: 'HEAD' });
    assert.equal(res.status, 301);
    assert.equal(res.headers.get('location'), 'https://tailfuse.ailio.dev/privacy');
  });
}

test('the Stripe return URL keeps its session_id through the redirect', async () => {
  const res = await call('https://tailfuse.com/?session_id=cs_test_abcdefghijkl');
  assert.equal(res.headers.get('location'), 'https://tailfuse.ailio.dev/?session_id=cs_test_abcdefghijkl');
});

test('tailfuse.ailio.dev serves the pages', async () => {
  for (const path of PAGES) {
    const res = await call(`https://tailfuse.ailio.dev${path}`);
    assert.equal(res.status, 200, path);
    assert.equal(await res.text(), ASSET);
    assert.ok(res.headers.get('content-security-policy'));
    // Cloudflare Web Analytics' injected beacon may load and report (the owner, 2026-11-29).
    assert.match(res.headers.get('content-security-policy'), /script-src [^;]*https:\/\/static\.cloudflareinsights\.com/);
    assert.match(res.headers.get('content-security-policy'), /connect-src [^;]*https:\/\/cloudflareinsights\.com/);
  }
});

test('isMachinePath', () => {
  for (const p of ['/update/latest.json', '/download', '/download/app/macos', '/download/cli/linux-arm64', '/api/status', '/api/license', '/api/redeem', '/api/stripe-webhook', '/data/consent']) {
    assert.equal(isMachinePath(p), true, p);
  }
  for (const p of ['/', '/privacy', '/downloads', '/api', '/data/consentx', '/llms.txt']) assert.equal(isMachinePath(p), false, p);
});

// Machine paths on tailfuse.com are handled by the Worker as before, never sent to tailfuse.ailio.dev.
const notMoved = (res) => !String(res.headers.get('location') ?? '').startsWith('https://tailfuse.ailio.dev');

test('tailfuse.com machine paths are not redirected', async () => {
  const cases = [
    ['/api/status', {}],
    ['/api/license?session_id=bad', {}],
    ['/api/license', { method: 'POST', body: '{}' }],
    ['/api/redeem', { method: 'POST', body: '{}' }],
    ['/api/stripe-webhook', { method: 'POST', body: '{}' }],
    ['/api/nope', {}],
    ['/data/consent', {}],
    ['/data/consent', { method: 'POST', body: '{"choice":"granted"}' }],
  ];
  for (const [path, init] of cases) {
    const res = await call(`https://tailfuse.com${path}`, init);
    assert.ok(notMoved(res), `${init.method ?? 'GET'} ${path}`);
    assert.notEqual(res.status, 302, `${init.method ?? 'GET'} ${path}`);
    assert.match(res.headers.get('content-type') ?? '', /json/, `${init.method ?? 'GET'} ${path}`);
  }
  const status = await (await call('https://tailfuse.com/api/status')).json();
  assert.deepEqual(status, { licenses: false, donations: false });
});

test('tailfuse.com /download and /update go to GitHub, not tailfuse.ailio.dev', async () => {
  // No network: the releases feed fetch fails, so every download falls back to the releases page.
  const realFetch = globalThis.fetch;
  const realCaches = globalThis.caches;
  globalThis.fetch = async () => new Response('', { status: 503 });
  globalThis.caches = { default: { match: async () => undefined, put: async () => {} } };
  try {
    for (const path of ['/download', '/download/app/macos', '/download/app/windows', '/download/cli/linux-amd64']) {
      const res = await call(`https://tailfuse.com${path}`);
      assert.equal(res.status, 302, path);
      assert.match(res.headers.get('location'), /^https:\/\/github\.com\//, path);
    }
    const feed = await call('https://tailfuse.com/update/latest.json');
    assert.equal(feed.status, 404);
    assert.ok(notMoved(feed));
  } finally {
    globalThis.fetch = realFetch;
    globalThis.caches = realCaches;
  }
});

test('www.tailfuse.com machine paths still go to tailfuse.com, as before', async () => {
  for (const path of ['/update/latest.json', '/download/app/macos', '/api/status', '/data/consent']) {
    const res = await call(`https://www.tailfuse.com${path}`);
    assert.equal(res.status, 301, path);
    assert.equal(res.headers.get('location'), `https://tailfuse.com${path}`);
  }
  const post = await call('https://www.tailfuse.com/privacy', { method: 'POST' });
  assert.equal(post.status, 301);
  assert.equal(post.headers.get('location'), 'https://tailfuse.com/privacy');
});

test('a POST to a tailfuse.com page is served as before, not redirected', async () => {
  const res = await call('https://tailfuse.com/', { method: 'POST' });
  assert.equal(await res.text(), ASSET);
});

test('Stripe returns the donor to tailfuse.ailio.dev from any production host', () => {
  for (const host of ['tailfuse.com', 'www.tailfuse.com', 'tailfuse.ailio.dev']) {
    assert.equal(siteOrigin({}, new URL(`https://${host}/api/license`)), 'https://tailfuse.ailio.dev');
  }
  assert.equal(siteOrigin({ SITE_ORIGIN: 'http://localhost:8787/' }, new URL('https://tailfuse.com/')), 'http://localhost:8787');
  assert.equal(siteOrigin({}, new URL('https://preview.example/api/license')), 'https://preview.example');
});
