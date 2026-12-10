import assert from 'node:assert/strict';
import {test} from 'node:test';
import {Ed25519Keypair} from '@mysten/sui/keypairs/ed25519';
import {blake2b} from '@noble/hashes/blake2b';
import {readFileSync} from 'node:fs';
import {intentMessage, serializedSignature, walletPublicKey, prepareSuiCashout, saleEffects, executionResult, checkRecoveryQuote, SALE_GAS_UNKNOWN_BELOW} from './sui-swap.mjs';

test('a raw ed25519 signature over blake2b(intent || tx) becomes a Sui signature that verifies', async () => {
  const keypair = new Ed25519Keypair();
  const txBytes = new Uint8Array([1, 2, 3, 4, 5]);
  // What Privy rawSign does with hash_function blake2b256: hash, then sign the 32-byte digest.
  const digest = blake2b(intentMessage(txBytes), {dkLen: 32});
  const raw = await keypair.sign(digest);
  const publicKey = keypair.getPublicKey();
  const signature = serializedSignature(`0x${Buffer.from(raw).toString('hex')}`, publicKey);
  assert.equal(await publicKey.verifyTransaction(txBytes, signature), true);
});

test('the wallet key is accepted in hex, base64 or with a scheme flag, only if it matches the address', () => {
  const keypair = new Ed25519Keypair();
  const key = keypair.getPublicKey();
  const address = key.toSuiAddress();
  const bytes = key.toRawBytes();
  const hex = `0x${Buffer.from(bytes).toString('hex')}`;
  assert.equal(walletPublicKey(hex, address).toSuiAddress(), address);
  assert.equal(walletPublicKey(Buffer.from(bytes).toString('base64'), address).toSuiAddress(), address);
  assert.equal(walletPublicKey(`0x00${hex.slice(2)}`, address).toSuiAddress(), address);
  assert.throws(() => walletPublicKey(hex, new Ed25519Keypair().getPublicKey().toSuiAddress()));
});

test('cashout quote binds the same user wallets and rejects output below the approved minimum', async () => {
  const original = globalThis.fetch;
  let request;
  globalThis.fetch = async (_url, init) => {
    request = JSON.parse(init.body);
    return new Response(JSON.stringify({quote: {
      amountIn: '1000000000', amountOut: '1150000', minAmountOut: '1130000',
      depositAddress: `0x${'3'.repeat(64)}`, depositMemo: null,
    }}), {status: 200});
  };
  try {
    const wallet = {address: `0x${'1'.repeat(64)}`};
    const evmWallet = `0x${'2'.repeat(40)}`;
    const quote = await prepareSuiCashout({wallet, evmWallet, amount: '1000000000', minimumOut: '1120000'});
    assert.equal(request.recipient, evmWallet);
    assert.equal(request.refundTo, wallet.address);
    assert.equal(request.originAsset, 'nep141:sui.omft.near');
    assert.equal(quote.depositAddress, `0x${'3'.repeat(64)}`);
    await assert.rejects(() => prepareSuiCashout({
      wallet, evmWallet, amount: '1000000000', minimumOut: '1140000',
    }));
  } finally {
    globalThis.fetch = original;
  }
});
test('a cashout goes through when SUI ticks down after the quote, never below its minimum', async () => {
  const original = globalThis.fetch;
  // Live, 2026-10-20: the quote promised at least 940241; seconds later 1Click priced the sale at
  // 949453, whose own 1% cushion (939958) was under it.
  const prices = [949739, 949453, 949453];
  const asked = [];
  globalThis.fetch = async (_url, init) => {
    const body = JSON.parse(init.body);
    asked.push(body);
    const out = BigInt(prices[asked.length - 1]);
    return new Response(JSON.stringify({quote: {
      amountIn: body.amount, amountOut: out.toString(),
      minAmountOut: (out * BigInt(10000 - body.slippageTolerance) / 10000n).toString(),
      ...(body.dry ? {} : {depositAddress: `0x${'3'.repeat(64)}`}), depositMemo: null,
    }}), {status: 200});
  };
  try {
    const wallet = {address: `0x${'1'.repeat(64)}`};
    const solanaWallet = '9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM';
    const quote = await prepareSuiCashout({wallet, solanaWallet, amount: '933940000', minimumOut: '940241'});
    assert.equal(quote.depositAddress, `0x${'3'.repeat(64)}`);
    assert.deepEqual(asked.map(a => [a.dry, a.slippageTolerance]), [[true, 100], [false, 100], [false, 97]]);
    // Below the quoted minimum, nothing is prepared.
    prices.splice(0, 3, 930000);
    asked.length = 0;
    await assert.rejects(
      () => prepareSuiCashout({wallet, solanaWallet, amount: '933940000', minimumOut: '940241'}),
      /price moved/,
    );
    assert.equal(asked.length, 1);
  } finally {
    globalThis.fetch = original;
  }
});
test('a Max SUI cash-out asks for a FLEX_INPUT route, so a deposit of everything the fee leaves is swapped', async () => {
  const original = globalThis.fetch;
  const asked = [];
  globalThis.fetch = async (_url, init) => {
    const body = JSON.parse(init.body);
    asked.push(body);
    return new Response(JSON.stringify({quote: {
      amountIn: body.amount, minAmountIn: (BigInt(body.amount) * 99n / 100n).toString(), amountOut: '700000', minAmountOut: '693000',
      ...(body.dry ? {} : {depositAddress: `0x${'3'.repeat(64)}`}), depositMemo: null,
    }}), {status: 200});
  };
  try {
    const wallet = {address: `0x${'1'.repeat(64)}`};
    const quote = await prepareSuiCashout({wallet, solanaWallet: '9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM',
      amount: '663407099', minimumOut: '690000', all: true});
    assert.ok(asked.every(a => a.swapType === 'FLEX_INPUT'));
    assert.equal(quote.minAmountIn, '656773028');
    // Without Max, an exact amount.
    asked.length = 0;
    await prepareSuiCashout({wallet, solanaWallet: '9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM', amount: '663407099', minimumOut: '690000'});
    assert.ok(asked.every(a => a.swapType === 'EXACT_INPUT'));
  } finally {
    globalThis.fetch = original;
  }
});
test('sale effects use only the signed wallet net SUI credit, never the estimated quote',()=>{
  const result={digest:'tx',effects:{status:{status:'success'}},balanceChanges:[
    {coinType:'0x2::sui::SUI',owner:{AddressOwner:'mine'},amount:'999000'},
    {coinType:'0x2::sui::SUI',owner:{AddressOwner:'other'},amount:'1000000'},
    {coinType:'coin',owner:{AddressOwner:'mine'},amount:'-100'}]};
  assert.equal(saleEffects(result,'mine').amountOut,'999000');
  result.effects.status.status='failure';assert.equal(saleEffects(result,'mine').ok,false);
});

test('gRPC execution counts canonical SUI credits and preserves failed outcomes', () => {
  const tx = {digest:'confirmed',status:{success:true,error:null},balanceChanges:[
    {coinType:'0x'+'0'.repeat(63)+'2::sui::SUI',address:'mine',amount:'1257151707'},
    {coinType:'0x2::sui::SUI',address:'other',amount:'9000000000'}
  ]};
  const result = executionResult({Transaction:tx});
  assert.equal(saleEffects(result,'mine').amountOut,'1257151707');
  assert.equal(saleEffects(result,'mine').ok,true);
  tx.status={success:false,error:{message:'out of gas'}};
  const failed=executionResult({FailedTransaction:tx});
  assert.equal(saleEffects(failed,'mine').ok,false);
  assert.equal(failed.effects.status.error,'out of gas');
  assert.throws(()=>executionResult({}),/outcome unavailable/);
  assert.throws(()=>executionResult({Transaction:{digest:'unknown'}}),/outcome unavailable/);
});

test('recovery requires a live quote and enforces minimum after swap slippage',()=>{
 const good={minimumOut:'970',output:'1000',expiresAtUnixMs:Date.now()+30000};
 assert.doesNotThrow(()=>checkRecoveryQuote(good));
 assert.doesNotThrow(()=>checkRecoveryQuote({...good,output:'980'}));
 assert.throws(()=>checkRecoveryQuote({...good,output:'970'}),/nothing was signed/);
 assert.throws(()=>checkRecoveryQuote({...good,output:'969'}),/nothing was signed/);
 assert.throws(()=>checkRecoveryQuote({...good,expiresAtUnixMs:Date.now()-1}));
 assert.throws(()=>checkRecoveryQuote({...good,minimumOut:undefined}));
 assert.throws(()=>checkRecoveryQuote({...good,minimumOut:'0'}));
});

test("the request the device approves is byte for byte the one Privy's SDK sends for raw_sign", async () => {
  const {createRequire} = await import('node:module');
  const require = createRequire(import.meta.url);
  const {generateKeyPairSync} = await import('node:crypto');
  const auth = require(new URL('./node_modules/@privy-io/node/lib/authorization.js', import.meta.url).pathname);
  const {rawSignRequest} = await import('./sui-swap.mjs');
  const key = generateKeyPairSync('ec', {namedCurve: 'P-256'}).privateKey
    .export({format: 'der', type: 'pkcs8'}).toString('base64');
  const requestExpiry = Date.now() + 180000;
  const {params, request} = rawSignRequest({appId: 'app-123', walletId: 'w-1', message: '0xabcd', requestExpiry});
  // What the SDK signs when the bridge calls privy.wallets().rawSign(...) with these params.
  const {headers} = await auth.prepareRequest(null, 'app-123', {
    authorizationContext: {authorization_private_keys: [key]}, requestExpiry,
    method: 'POST', url: 'https://api.privy.io/v1/wallets/w-1/raw_sign', body: {params},
  });
  // What the device signs: the request the engine hands it.
  const device = auth.generateAuthorizationSignature({authorizationPrivateKey: key,
    input: auth.formatRequestForAuthorizationSignature(structuredClone(request))});
  assert.equal(device, headers['privy-authorization-signature']);
  assert.equal(headers['privy-request-expiry'], String(requestExpiry));
});


test('a sale needs its actual unsigned gas budget; the later cashout still reserves 0.02 SUI',async()=>{
  const {checkSaleGas}=await import('./sui-swap.mjs');
  assert.doesNotThrow(()=>checkSaleGas('1000000',18221624n));
  assert.throws(()=>checkSaleGas('20000000',18221624n));
  assert.throws(()=>checkSaleGas(undefined,18221624n));
  assert.throws(()=>checkSaleGas('0',18221624n));
});

test('a wallet too short of SUI to measure its sale needs what the engine buys for it first',()=>{
  // Below this the bridge doesn't measure a sale's gas, and the engine buys SUI_SALE_GAS_UNKNOWN first.
  const engine=readFileSync(new URL('../src/near_intents.rs',import.meta.url),'utf8');
  const constant=engine.match(/const SUI_SALE_GAS_UNKNOWN: u128 = ([0-9_]+);/);
  assert.ok(constant);
  assert.equal(BigInt(constant[1].replaceAll('_','')),SALE_GAS_UNKNOWN_BELOW);
  // More than the costliest Cetus sale measured (0.02364 SUI, 2026-12-03).
  assert.ok(SALE_GAS_UNKNOWN_BELOW>23_640_000n);
});

test('Aftermath JSON keeps big amounts exact both ways', async () => {
  const {aftermathJson} = await import('./sui-swap.mjs');
  assert.equal(aftermathJson.stringify({coinInAmount: 18446744073709551615n, slippage: 0.01}), '{"coinInAmount":"18446744073709551615n","slippage":0.01}');
  assert.deepEqual(aftermathJson.parse('{"coinOut":{"amount":"58839935n","type":"0x2::sui::SUI"},"note":"12 n"}'),
    {coinOut: {amount: 58839935n, type: '0x2::sui::SUI'}, note: '12 n'});
});

test('Cetus first; Aftermath when Cetus fails or is short; once more a moment later; else the best seen', async () => {
  const {pickRoute} = await import('./sui-swap.mjs');
  const calls = [];
  const venue = (name, ...outs) => async () => {
    calls.push(name);
    const out = outs.shift();
    if (out === undefined) throw new Error(`${name} down`);
    return {name, amountOut: out};
  };
  const enough = (out) => out >= 100n;
  assert.equal((await pickRoute([venue('cetus', 120n), venue('aftermath', 150n)], enough, 0)).name, 'cetus');
  assert.deepEqual(calls.splice(0), ['cetus']);
  assert.equal((await pickRoute([venue('cetus'), venue('aftermath', 110n)], enough, 0)).name, 'aftermath');
  assert.equal((await pickRoute([venue('cetus', 90n), venue('aftermath', 105n)], enough, 0)).name, 'aftermath');
  calls.splice(0);
  // Both short, then Cetus catches up on the second look.
  assert.equal((await pickRoute([venue('cetus', 90n, 101n), venue('aftermath', 95n, 95n)], enough, 0)).amountOut, 101n);
  assert.deepEqual(calls.splice(0), ['cetus', 'aftermath', 'cetus']);
  // Still short: the best price seen, so the caller says the price changed.
  assert.equal((await pickRoute([venue('cetus', 90n, 80n), venue('aftermath', 95n, 70n)], enough, 0)).amountOut, 95n);
  await assert.rejects(pickRoute([venue('cetus'), venue('aftermath')], enough, 0), /no Sui route/);
});

test('an Aftermath swap is refused unless it only swaps this wallet coin for the bought coin, back into it', async () => {
  const {checkSwapOutcome} = await import('./sui-swap.mjs');
  const me = '0x' + 'a'.repeat(64), them = '0x' + 'b'.repeat(64);
  const SUI = '0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI', DEEP = '0xdeeb::deep::DEEP';
  const buy = (balanceChanges, changedObjects = [], success = true) => ({tx: {status: {success}, balanceChanges, effects: {changedObjects}},
    sender: me, from: SUI, to: DEEP, amountIn: 1_000n, minimumOut: 500n, gasBudget: 50n});
  const mine = {$kind: 'AddressOwner', AddressOwner: me};
  checkSwapOutcome(buy([{address: me, coinType: SUI, amount: '-1040'}, {address: me, coinType: DEEP, amount: '520'}],
    [{outputOwner: {$kind: 'Shared'}}, {outputOwner: mine}, {outputOwner: undefined}]));
  // A sale: the fee comes out of the SUI that arrives.
  checkSwapOutcome({tx: {status: {success: true}, balanceChanges: [{address: me, coinType: DEEP, amount: '-1000'}, {address: me, coinType: '0x2::sui::SUI', amount: '470'}]},
    sender: me, from: DEEP, to: SUI, amountIn: 1_000n, minimumOut: 500n, gasBudget: 50n});
  const refused = (input, why) => assert.throws(() => checkSwapOutcome(input), why);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: me, coinType: DEEP, amount: '520'}], [], false), /dry run/);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: them, coinType: DEEP, amount: '520'}]), /another wallet/);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: me, coinType: DEEP, amount: '520'}, {address: me, coinType: '0xc::usdc::USDC', amount: '-9'}]), /another coin/);
  refused(buy([{address: me, coinType: SUI, amount: '-1100'}, {address: me, coinType: DEEP, amount: '520'}]), /more than the amount/);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: me, coinType: DEEP, amount: '499'}]), /less than its minimum/);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: me, coinType: DEEP, amount: '520'}], [{outputOwner: {$kind: 'AddressOwner', AddressOwner: them}}]), /another owner/);
  refused(buy([{address: me, coinType: SUI, amount: '-1000'}, {address: me, coinType: DEEP, amount: '520'}], [{outputOwner: {$kind: 'ObjectOwner', ObjectOwner: them}}]), /another owner/);
});
