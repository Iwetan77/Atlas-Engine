import assert from 'node:assert/strict';
import test from 'node:test';
import {InvalidAuthTokenError} from '@privy-io/node';
import {PrivyKeys, SignInCheckUnavailable} from './privy-keys.mjs';

const APP = 'app-test';
const b64 = (data) => Buffer.from(data).toString('base64url');

async function keyPair(kid) {
  const pair = await crypto.subtle.generateKey({name: 'ECDSA', namedCurve: 'P-256'}, true, ['sign', 'verify']);
  const jwk = await crypto.subtle.exportKey('jwk', pair.publicKey);
  return {kid, privateKey: pair.privateKey, jwk: {kty: 'EC', crv: 'P-256', alg: 'ES256', use: 'sig', kid, x: jwk.x, y: jwk.y}};
}
async function token(key, {expiresIn = 3600} = {}) {
  const now = Math.floor(Date.now() / 1000);
  const head = b64(JSON.stringify({alg: 'ES256', typ: 'JWT', kid: key.kid}));
  const body = b64(JSON.stringify({iss: 'privy.io', aud: APP, sub: 'did:privy:ada', sid: 's1', iat: now - 60, exp: now + expiresIn}));
  const sig = await crypto.subtle.sign({name: 'ECDSA', hash: 'SHA-256'}, key.privateKey, Buffer.from(`${head}.${body}`));
  return `${head}.${body}.${b64(sig)}`;
}

test('a good sign-in passes, and a really expired one is rejected as expired', async () => {
  const a = await keyPair('a');
  const keys = new PrivyKeys(APP, {load: async () => ({keys: [a.jwk]})});
  assert.equal((await keys.verify(await token(a))).user_id, 'did:privy:ada');
  await assert.rejects(keys.verify(await token(a, {expiresIn: -120})), (e) => e instanceof InvalidAuthTokenError);
});

test('when Privy cannot be reached, a sign-in is unchecked, not called expired', async () => {
  const a = await keyPair('a');
  const keys = new PrivyKeys(APP, {load: async () => { throw new Error('timeout'); }});
  await assert.rejects(keys.verify(await token(a)), (e) => e instanceof SignInCheckUnavailable);
});

test('a key Privy has just started signing with is loaded at once', async () => {
  const [a, b] = await Promise.all([keyPair('a'), keyPair('b')]);
  let published = [a.jwk], clock = 0, loads = 0;
  const keys = new PrivyKeys(APP, {load: async () => { loads++; return {keys: published}; }, now: () => clock});
  await keys.refresh();
  published = [a.jwk, b.jwk];
  // Within seconds of a load, an unknown key doesn't send another (a stream of bad tokens can't flood Privy).
  await assert.rejects(keys.verify(await token(b)));
  assert.equal(loads, 1);
  clock += 6_000;
  assert.equal((await keys.verify(await token(b))).user_id, 'did:privy:ada');
});

test('a token signed with a key Privy never published is rejected, not excused as unavailable', async () => {
  const [a, forged] = await Promise.all([keyPair('a'), keyPair('a')]);
  const keys = new PrivyKeys(APP, {load: async () => ({keys: [a.jwk]})});
  await assert.rejects(keys.verify(await token(forged)), (e) => e instanceof InvalidAuthTokenError && !(e instanceof SignInCheckUnavailable));
  const stranger = await keyPair('z');
  await assert.rejects(keys.verify(await token(stranger)), (e) => !(e instanceof SignInCheckUnavailable));
});

test('a failed refresh keeps the keys already held', async () => {
  const a = await keyPair('a');
  let up = true;
  const keys = new PrivyKeys(APP, {load: async () => { if (!up) throw new Error('down'); return {keys: [a.jwk]}; }});
  await keys.refresh();
  up = false;
  await keys.refresh();
  assert.equal((await keys.verify(await token(a))).user_id, 'did:privy:ada');
});
