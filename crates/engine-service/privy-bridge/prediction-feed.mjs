// Predictions "For you": whole events (a match, Bitcoin's December price) in the order someone in a
// given country would find most interesting. Busy events today rank higher, and so do topics people
// there care about: football and Nigerian politics before American football in Lagos. This only sets
// the order. Search and the topic chips still reach every market.

// An event's topic, from Polymarket's own tags, first match wins: a Nigerian election is Africa before
// it's politics, a Fed decision is the economy before it's US politics.
const TOPICS = [
  ['africa', /^(africa|nigeria|ghana|kenya|south africa|egypt|ethiopia|gambia|senegal|cameroon|afcon|uganda|tanzania|rwanda|zambia|morocco)$/i],
  ['football', /^(soccer|epl|premier league|ucl|champions league|uel|europa league|la liga|serie a|bundesliga|ligue 1|fifa world cup|world cup|mls)$/i],
  ['crypto', /^(crypto|bitcoin|ethereum|solana|xrp|crypto prices|memecoins?|crypto culture)$/i],
  ['economy', /^(fed|fomc|fed rates|economy|cpi release|inflation|stocks|recession)$/i],
  ['esports', /^(esports|dota 2|counter strike 2|valorant|league of legends)$/i],
  ['us', /^(nfl|nba|nhl|mlb|ncaa|cfb|hockey|basketball|baseball|united states|us election|2028 election|primaries|trump|trump cabinet|congress|senate|us politics)$/i],
  ['tech', /^(ai|tech|nvidia|openai|apple|tesla|science|space)$/i],
  ['culture', /^(culture|music|movies|awards|celebrities|tweet markets|pop culture)$/i],
  ['world', /^(geopolitics|politics|elections|global elections|world|world affairs|middle east|foreign policy)$/i],
];
const AFRICAN_WORDS = /\b(nigeria|nigerian|naira|tinubu|lagos|abuja|super eagles|afcon|ghana|kenya|south africa)\b/i;
export function topicOf(event) {
  const tags = (event.tags ?? []).map((t) => String(t?.label ?? '').trim());
  if (AFRICAN_WORDS.test(event.title ?? '')) return 'africa';
  for (const [topic, pattern] of TOPICS) if (tags.some((t) => pattern.test(t))) return topic;
  return 'other';
}

// The sport a market is played in, from Polymarket's own tags, for the slide to buy (a ball, a court):
// "basketball", "football" (soccer) or "american-football"; null for anything else. Polymarket's own
// "football" tag is the American game; the world's football is tagged "soccer".
const SPORTS = [
  ['football', /^(soccer|epl|premier[- ]league|ucl|champions[- ]league|uel|europa[- ]league|la[- ]liga|serie[- ]a|bundesliga|ligue[- ]1|mls|fifa[- ]world[- ]cup|world[- ]cup|afcon)$/i],
  ['american-football', /^(nfl|cfb|ncaaf|football|american[- ]football|college[- ]football|super[- ]bowl)$/i],
  ['basketball', /^(basketball|nba|wnba|ncaab|euroleague|college[- ]basketball)$/i],
];
export function sportOf(tags) {
  const names = (Array.isArray(tags) ? tags : []).flatMap((t) => typeof t === 'string' ? [t] : [t?.slug, t?.label])
    .filter((t) => typeof t === 'string').map((t) => t.trim());
  for (const [sport, pattern] of SPORTS) if (names.some((t) => pattern.test(t))) return sport;
  return null;
}

// How much a country's people care about each topic, 1 being neutral.
const AFRICA = { africa: 2.4, football: 2.2, crypto: 1.8, tech: 1.3, culture: 1.1, world: 1, economy: 0.8, other: 0.8, esports: 0.5, us: 0.35 };
const EUROPE = { football: 2, crypto: 1.4, tech: 1.2, world: 1.2, economy: 1.1, culture: 1, other: 0.9, us: 0.8, africa: 0.7, esports: 0.6 };
const AMERICAS = { us: 1.6, economy: 1.3, crypto: 1.3, tech: 1.2, world: 1, culture: 1, football: 0.9, other: 0.9, africa: 0.6, esports: 0.6 };
const ANYWHERE = { football: 1.3, crypto: 1.3, tech: 1.1, world: 1, economy: 1, culture: 1, africa: 0.9, other: 0.9, us: 0.8, esports: 0.6 };
const AFRICAN = new Set(('DZ AO BJ BW BF BI CV CM CF TD KM CG CD CI DJ EG GQ ER SZ ET GA GM GH GN GW KE LS LR LY MG MW ML MR MU MA MZ ' +
  'NA NE NG RW ST SN SC SL SO ZA SS SD TZ TG TN UG ZM ZW').split(' '));
const EUROPEAN = new Set(('AD AL AT BA BE BG BY CH CY CZ DE DK EE ES FI FR GB GR HR HU IE IS IT LI LT LU LV MC MD ME MK MT NL NO PL PT ' +
  'RO RS RU SE SI SK SM UA VA XK').split(' '));
const NORTH_AMERICAN = new Set(['US', 'CA', 'PR']);
export function region(country) {
  const c = String(country ?? '').toUpperCase();
  return AFRICAN.has(c) ? 'africa' : EUROPEAN.has(c) ? 'europe' : NORTH_AMERICAN.has(c) ? 'americas' : 'anywhere';
}
const WEIGHTS = { africa: AFRICA, europe: EUROPE, americas: AMERICAS, anywhere: ANYWHERE };
// Topics worth fetching on their own for a region, so they appear even on a day the global list misses them.
export const LOCAL_TAGS = { africa: ['soccer', 'epl', 'africa', 'crypto'], europe: ['soccer', 'epl', 'crypto'], americas: [], anywhere: ['soccer', 'crypto'] };

// The user's own country by name, which counts extra (Nigeria's election in Lagos, more than Gambia's).
const HOME = {
  NG: /\b(nigeria|nigerian|naira|tinubu|lagos|super eagles)\b/i, GH: /\b(ghana|ghanaian|black stars)\b/i,
  KE: /\b(kenya|kenyan|ruto)\b/i, ZA: /\b(south africa|bafana)\b/i, GB: /\b(uk|britain|british|england|starmer)\b/i,
};
const home = (event, country) => {
  const words = HOME[String(country ?? '').toUpperCase()];
  return Boolean(words && (words.test(event.title ?? '') || (event.tags ?? []).some((t) => words.test(String(t?.label ?? '')))));
};

// Today's trading, on a log scale so a $3M NFL game doesn't drown a $20K Nigerian election.
export function score(event, weights, country = null) {
  const volume = Number(event.volume24hr ?? 0);
  return (weights[topicOf(event)] ?? 1) * (home(event, country) ? 1.4 : 1)
    * Math.log10(1 + (Number.isFinite(volume) && volume > 0 ? volume : 0));
}

// Best first, with variety: each further event from a topic already picked counts a little less, so the
// top isn't ten Bitcoin prices.
export function rank(events, country) {
  const weights = WEIGHTS[region(country)];
  const left = events.map((e) => ({ e, s: score(e, weights, country), t: topicOf(e) }));
  const seen = {}, out = [];
  while (left.length) {
    let best = 0;
    for (let i = 1; i < left.length; i++) {
      if (left[i].s * 0.8 ** (seen[left[i].t] ?? 0) > left[best].s * 0.8 ** (seen[left[best].t] ?? 0)) best = i;
    }
    const [pick] = left.splice(best, 1);
    seen[pick.t] = (seen[pick.t] ?? 0) + 1;
    out.push({ event: pick.e, topic: pick.t });
  }
  return out;
}
