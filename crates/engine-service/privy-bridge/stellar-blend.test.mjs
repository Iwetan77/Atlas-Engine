import assert from 'node:assert/strict';
import test from 'node:test';
import {Account, Keypair, Networks, TransactionBuilder} from '@stellar/stellar-base';

import {attach, decimal, hashes, paymentTx, REFUEL, refuelTx, restore, stroops, supplyApy, trustTx, USDC_ISSUER} from './stellar-blend.mjs';

// Blend's Fixed pool USDC reserve as read on 2026-12-06 (pool "on ice", backstop takes 20%).
const reserve = {
  config: {util: 8000000, r_base: 300000, r_one: 400000, r_two: 1200000, r_three: 50000000, index: 1},
  data: {b_rate: '1162788673814', b_supply: '327002769587118', d_rate: '1261643331541', d_supply: '120155949386958', ir_mod: '12068720'},
};

test('the lenders rate follows Blend v2: borrow rate times use, less the backstop', () => {
  const apy = supplyApy(reserve, 2000000);
  assert.ok(Math.abs(apy - 1.9406) < 0.001, `got ${apy}`);
  assert.equal(supplyApy({...reserve, data: {...reserve.data, b_supply: '0'}}, 2000000), 0);
});

test('amounts keep Stellars seven decimals exactly', () => {
  assert.equal(stroops('12.3456789'), 123456789n);
  assert.equal(stroops('0.5'), 5000000n);
  assert.equal(decimal(123456789n), '12.3456789');
  assert.equal(decimal(5n), '0.0000005');
});

test('a payout to 1Click carries its memo and the exact amount', () => {
  const me = Keypair.random().publicKey();
  const deposit = Keypair.random().publicKey();
  const source = new Account(me, '41');
  const text = paymentTx(source, deposit, 12_500_000n, 'abc-123');
  assert.equal(text.sequence, '42');
  assert.equal(text.memo.type, 'text');
  assert.equal(text.operations[0].amount, '1.2500000');
  assert.equal(text.operations[0].asset.issuer, USDC_ISSUER);
  assert.equal(paymentTx(source, deposit, 1n, '98765').memo.type, 'id');
  assert.throws(() => paymentTx(source, 'GBAD', 1n, ''), /not a Stellar account/);
});

test('only the wallets own signature attaches, and transactions survive the round trip', () => {
  const wallet = Keypair.random();
  const [tx] = restore([trustTx(wallet.publicKey(), '7').toXDR()]);
  assert.equal(tx.operations[0].type, 'changeTrust');
  const [hash] = hashes([tx]);
  const signature = '0x' + wallet.sign(Buffer.from(hash.slice(2), 'hex')).toString('hex');
  const [signed] = attach(wallet.publicKey(), [tx], [signature]);
  assert.equal(signed.signatures.length, 1);
  assert.ok(TransactionBuilder.fromXDR(signed.toXDR(), Networks.PUBLIC).signatures.length === 1);
  const stranger = '0x' + Keypair.random().sign(Buffer.from(hash.slice(2), 'hex')).toString('hex');
  const [again] = restore([trustTx(wallet.publicKey(), '7').toXDR()]);
  assert.throws(() => attach(wallet.publicKey(), [again], [stranger]));
});

test('a refuel buys one XLM for the wallet itself, spending no more USDC than allowed', () => {
  const me = Keypair.random().publicKey();
  const tx = refuelTx(new Account(me, '9'), 1_220_000n);
  const op = tx.operations[0];
  assert.equal(op.type, 'pathPaymentStrictReceive');
  assert.equal(op.destination, me);
  assert.equal(op.destAsset.isNative(), true);
  assert.equal(op.destAmount, decimal(REFUEL));
  assert.equal(op.sendMax, '0.1220000');
  assert.equal(op.sendAsset.issuer, USDC_ISSUER);
});
