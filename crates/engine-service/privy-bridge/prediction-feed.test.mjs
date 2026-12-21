import test from 'node:test';
import assert from 'node:assert/strict';
import {rank,region,topicOf} from './prediction-feed.mjs';
import {eventView} from './polymarket.mjs';

const tag = (...labels) => labels.map((label) => ({label}));
const nfl = {id: 1, title: 'Chiefs vs. Rams', volume24hr: 3_300_000, tags: tag('Sports', 'NFL', 'Games')};
const naija = {id: 2, title: 'Nigerian Presidential Election Winner', volume24hr: 18_000, tags: tag('africa', 'Nigeria', 'Politics')};
const gambia = {id: 3, title: 'Gambia Presidential Election Winner', volume24hr: 2_500, tags: tag('Gambia', 'africa', 'Politics')};
const epl = {id: 4, title: 'Tottenham Hotspur FC vs. Arsenal FC', volume24hr: 44_000, tags: tag('Sports', 'Soccer', 'Premier League')};
const fed = {id: 5, title: 'Fed Decision in December?', volume24hr: 5_400_000, tags: tag('Fed', 'Trump', 'Economy')};
const order = (events, country) => rank(events, country).map(({event}) => event.id);

test('topics come from the tags, Africa first and a Fed decision before US politics', () => {
  assert.equal(topicOf(naija), 'africa');
  assert.equal(topicOf(epl), 'football');
  assert.equal(topicOf(nfl), 'us');
  assert.equal(topicOf(fed), 'economy');
  assert.equal(topicOf({title: 'Will the naira hit 2,000?', tags: tag('Economy')}), 'africa');
});
test('countries fall into their region, unknown ones anywhere', () => {
  assert.deepEqual([region('NG'), region('gb'), region('US'), region('BR'), region(null)], ['africa', 'europe', 'americas', 'anywhere', 'anywhere']);
});
test('in Nigeria the home election and football lead, American football falls to the end', () => {
  const ng = order([nfl, gambia, epl, naija, fed], 'NG');
  assert.equal(ng[0], 2);
  assert.ok(ng.indexOf(4) < ng.indexOf(1));
  assert.ok(ng.indexOf(2) < ng.indexOf(3));
  assert.equal(ng.at(-1), 1);
});
test('in the US the same list puts the NFL game above the Nigerian election', () => {
  const us = order([nfl, gambia, epl, naija, fed], 'US');
  assert.ok(us.indexOf(1) < us.indexOf(2));
});
test('nothing is dropped: ranking only orders', () => {
  assert.equal(rank([nfl, gambia, epl, naija, fed], 'NG').length, 5);
});
test('one topic does not take the whole top', () => {
  const btc = [1, 2, 3, 4].map((i) => ({id: 'b' + i, title: 'Bitcoin ' + i, volume24hr: 1_000_000, tags: tag('Crypto', 'Bitcoin')}));
  const top = order([...btc, epl], 'NG').slice(0, 3);
  assert.ok(top.includes(4));
});
test('an event keeps its tradeable main markets and drops spreads, totals and More Markets pages', () => {
  const market = (id, question, extra = {}) => ({id, question, groupItemTitle: question, conditionId: '0x' + String(id).padStart(64, '0'),
    outcomes: '["Yes","No"]', outcomePrices: '["0.4","0.6"]', clobTokenIds: `["${id}1","${id}2"]`, active: true, closed: false, acceptingOrders: true, ...extra});
  const view = eventView({id: 9, title: 'Chiefs vs. Rams', volume24hr: 10, markets: [market(1, 'Chiefs'), market(2, 'Spread: Chiefs (-2.5)'),
    market(3, 'Chiefs vs. Rams: O/U 46.5'), market(4, 'Rams', {closed: true})]}, 'us');
  assert.deepEqual(view.markets.map((m) => m.label), ['Chiefs']);
  assert.equal(eventView({id: 8, title: 'Chelsea vs Liverpool - More Markets', markets: [market(5, 'x')]}, 'football'), null);
});
test('a market knows its sport from the tags: soccer is football, Polymarket\'s football is American', async () => {
  const {sportOf} = await import('./prediction-feed.mjs');
  assert.equal(sportOf([{slug: 'nba', label: 'NBA'}, {slug: 'sports'}]), 'basketball');
  assert.equal(sportOf(tag('WNBA', 'Basketball')), 'basketball');
  assert.equal(sportOf(epl.tags), 'football');
  assert.equal(sportOf([{slug: 'soccer'}, {slug: 'EPL'}]), 'football');
  assert.equal(sportOf(nfl.tags), 'american-football');
  assert.equal(sportOf([{slug: 'football', label: 'football'}, {slug: 'super-bowl'}]), 'american-football');
  assert.equal(sportOf(naija.tags), null);
  assert.equal(sportOf(undefined), null);
  const event = {id: 9, title: 'Knicks vs. Cavaliers', tags: [{slug: 'nba'}], markets: [{id: '7', conditionId: '0x' + '1'.repeat(64), question: 'Knicks?',
    outcomes: '["Yes","No"]', outcomePrices: '["0.6","0.4"]', clobTokenIds: '["1","2"]', active: true, closed: false, acceptingOrders: true}]};
  assert.equal(eventView(event, 'us').markets[0].sport, 'basketball');
});
