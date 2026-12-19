// Privy's signing keys, kept here. Privy's library fetches them itself and keeps them an hour, and
// when that fetch is slow or misses a key Privy has just started signing with, it fails the check
// exactly as if the person's sign-in had expired. Here the keys load at start, refresh in the
// background, load again the moment a token names one we don't hold, and a check that can't reach
// Privy says so instead of calling a good sign-in expired.
import {verifyAccessToken} from '@privy-io/node';

const REFRESH_MS = 30 * 60_000;
const RELOAD_GAP_MS = 5_000;
const FETCH_TIMEOUT_MS = 8_000;

export class SignInCheckUnavailable extends Error {}

async function fetchKeys(appId) {
  const response = await fetch(`https://api.privy.io/v1/apps/${encodeURIComponent(appId)}/jwks.json`, {
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  if (!response.ok) throw new Error(`Privy keys answered ${response.status}`);
  return response.json();
}

async function importKeys(jwks) {
  const keys = new Map();
  for (const k of Array.isArray(jwks?.keys) ? jwks.keys : []) {
    if (k?.kty !== 'EC' || k.crv !== 'P-256' || typeof k.kid !== 'string' || !k.x || !k.y) continue;
    keys.set(k.kid, await crypto.subtle.importKey('jwk', {kty: 'EC', crv: 'P-256', x: k.x, y: k.y},
      {name: 'ECDSA', namedCurve: 'P-256'}, false, ['verify']));
  }
  return keys;
}

export class PrivyKeys {
  constructor(appId, {load = fetchKeys, now = Date.now} = {}) {
    this.appId = appId;
    this.load = load;
    this.now = now;
    this.keys = new Map();
    this.lastTry = -Infinity;
    this.failed = false;
    this.loading = null;
  }

  // One load at a time; a failed load keeps the keys already held.
  refresh() {
    if (this.loading) return this.loading;
    this.lastTry = this.now();
    this.loading = (async () => {
      try {
        const keys = await importKeys(await this.load(this.appId));
        if (!keys.size) throw new Error('Privy sent no signing keys');
        this.keys = keys;
        this.failed = false;
      } catch {
        this.failed = true;
      } finally {
        this.loading = null;
      }
    })();
    return this.loading;
  }

  start() {
    void this.refresh();
    setInterval(() => void this.refresh(), REFRESH_MS).unref();
    return this;
  }

  async keyFor(kid) {
    if (typeof kid === 'string' && !this.keys.has(kid) && this.now() - this.lastTry >= RELOAD_GAP_MS) {
      await this.refresh();
    } else if (this.loading) {
      await this.loading;
    }
    return typeof kid === 'string' ? this.keys.get(kid) : undefined;
  }

  // The token's claims, or InvalidAuthTokenError for a sign-in that is really expired or wrong, or
  // SignInCheckUnavailable when Privy's keys couldn't be reached to check it.
  async verify(accessToken) {
    let unreachable = false;
    const key = async (header) => {
      const found = await this.keyFor(header?.kid);
      if (found) return found;
      unreachable = this.failed || !this.keys.size;
      throw new Error('no Privy key for this token');
    };
    try {
      return await verifyAccessToken({access_token: accessToken, app_id: this.appId, verification_key: key});
    } catch (error) {
      if (unreachable) throw new SignInCheckUnavailable('Privy sign-in keys unavailable');
      throw error;
    }
  }
}
