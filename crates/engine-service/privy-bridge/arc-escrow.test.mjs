import assert from 'node:assert/strict';
import test from 'node:test';
import {parseTransaction, recoverTransactionAddress} from 'viem';

import {arcPayout, ARC_USDC, CLAIM_GAS, TooCostly} from './arc-escrow.mjs';
import {escrowKey} from './base-authorization.mjs';

const secret = '0x' + '00'.repeat(31) + '07';
const to = '0x2222222222222222222222222222222222222222';
const gwei = 10n ** 9n;

test('a link on Arc pays everything but its gas to the claimer, signed by the escrow', async () => {
  // $1.005 held: $1 gift plus half a cent of claim reserve.
  const native = 1_005_000n * 10n ** 12n;
  const paid = await arcPayout({secret, to, nonce: 0, baseFee: 20n * gwei, tip: 5n * gwei, native, minimum: 1_000_000n});
  // 80k gas at 45 gwei is 0.36 cents: the claimer gets $1.0014.
  assert.equal(paid.amount, (native - CLAIM_GAS * 45n * gwei) / 10n ** 12n);
  assert.equal(paid.amount, 1_001_400n);
  const tx = parseTransaction(paid.raw);
  assert.equal(tx.to, ARC_USDC);
  assert.equal(tx.chainId, 5042);
  assert.ok(tx.data.includes(to.slice(2)));
  assert.equal((await recoverTransactionAddress({serializedTransaction: paid.raw})).toLowerCase(), escrowKey(secret).address);
});

test('a claim that would eat the gift, or a bad secret or wallet, is refused', async () => {
  const native = 1_000_000n * 10n ** 12n;
  await assert.rejects(arcPayout({secret, to, nonce: 0, baseFee: 20n * gwei, tip: gwei, native, minimum: 1_000_000n}), TooCostly);
  await assert.rejects(arcPayout({secret, to, nonce: 0, baseFee: 2_000n * gwei, tip: gwei, native, minimum: 0n}), TooCostly);
  await assert.rejects(arcPayout({secret: '0x12', to, nonce: 0, baseFee: gwei, tip: gwei, native, minimum: 0n}), /secret/);
  await assert.rejects(arcPayout({secret, to: '0x12', nonce: 0, baseFee: gwei, tip: gwei, native, minimum: 0n}), /wallet/);
  // The sender taking it back accepts any amount above nothing.
  const back = await arcPayout({secret, to, nonce: 3, baseFee: gwei, tip: gwei, native: 10n ** 15n, minimum: 0n});
  assert.ok(back.amount > 0n);
});
