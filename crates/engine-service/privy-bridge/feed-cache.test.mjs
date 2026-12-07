import test from 'node:test';
import assert from 'node:assert/strict';
import {feed} from './polymarket.mjs';

// For you answers from its last copy and refreshes it in the background, one refresh at a time.
test('the feed is served from its copy while one background refresh runs', async () => {
  const realFetch = globalThis.fetch, realNow = Date.now;
  let calls = 0, now = 1_000_000;
  Date.now = () => now;
  globalThis.fetch = async () => { calls++; return new Response('[]', {status: 200}); };
  try {
    const first = await feed({country: 'NG'});
    const built = calls;
    assert.ok(built > 0);
    assert.equal(await feed({country: 'NG'}), first);
    assert.equal(calls, built, 'a fresh copy makes no request');
    now += 2 * 60_000;
    assert.equal(await feed({country: 'NG'}), first, 'an old copy is served at once');
    assert.equal(await feed({country: 'NG'}), first);
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.equal(calls, built * 2, 'two readers, one refresh');
  } finally {
    globalThis.fetch = realFetch;
    Date.now = realNow;
  }
});
