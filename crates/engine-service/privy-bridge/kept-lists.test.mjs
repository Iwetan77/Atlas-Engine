import test from 'node:test';
import assert from 'node:assert/strict';
import {keptList, markets, slimEvent} from './polymarket.mjs';

const market = (id, extra = {}) => ({id: String(id), conditionId: '0x' + 'ab'.repeat(32), question: 'Arsenal to win?', description: 'Long rules '.repeat(500),
  outcomes: '["Yes","No"]', outcomePrices: '["0.6","0.4"]', clobTokenIds: '["1","2"]', active: true, closed: false, acceptingOrders: true, ...extra});
const event = (id, title, markets) => ({id, title, tags: [{label: 'Soccer', slug: 'soccer'}], volume24hr: 1000, description: 'More rules', markets});

test('a kept list holds what a card shows: no More Markets pages, side bets, closed markets or rules text', () => {
  assert.equal(slimEvent(event(1, 'Arsenal vs. Chelsea - More Markets', [market(1)])), null);
  const slim = slimEvent(event(2, 'Arsenal vs. Chelsea', [market(2), market(3, {question: 'Spread: Arsenal (-1.5)'}), market(4, {closed: true})]));
  assert.deepEqual(slim.markets.map((m) => m.id), ['2']);
  assert.equal(slim.markets[0].description, undefined);
  assert.equal(slim.description, undefined);
  assert.equal(slimEvent(event(3, 'All closed', [market(5, {acceptingOrders: false})])), null);
});

test('Football opens from the kept list at once, and an old copy is refreshed behind it', async () => {
  const realFetch = globalThis.fetch, realNow = Date.now;
  let now = 1_000_000, calls = 0, release;
  Date.now = () => now;
  globalThis.fetch = async (url) => {
    calls++;
    assert.match(String(url), /tag_slug=soccer/);
    if (calls > 1) await new Promise((resolve) => { release = resolve; });
    return new Response(JSON.stringify([event(9, 'Arsenal vs. Chelsea', [market(9)])]), {status: 200});
  };
  try {
    const first = await markets({topic: 'soccer', country: 'NG'});
    assert.deepEqual(first.events.map((e) => e.title), ['Arsenal vs. Chelsea']);
    now += 20 * 60_000;
    // Polymarket is slow now: the kept copy answers without waiting for it.
    const again = await keptList('soccer');
    assert.equal(again.length, 1);
    assert.equal(calls, 2, 'one refresh started behind it');
    await keptList('soccer');
    assert.equal(calls, 2, 'and only one');
    release();
  } finally {
    globalThis.fetch = realFetch;
    Date.now = realNow;
  }
});

test('All opens from the kept list too, never from Polymarket live', async () => {
  const realFetch = globalThis.fetch;
  const asked = [];
  globalThis.fetch = async (url) => {
    asked.push(String(url));
    return new Response(JSON.stringify(Array.from({length: 40}, (_, i) => event(100 + i, 'Event ' + i, [market(100 + i)]))), {status: 200});
  };
  try {
    await keptList('');
    assert.equal(asked.length, 1);
    assert.equal((await markets({country: 'KE'})).events.length, 30);
    assert.equal(asked.length, 1, 'nothing more was asked');
  } finally {
    globalThis.fetch = realFetch;
  }
});
