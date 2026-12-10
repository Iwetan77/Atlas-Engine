// Swaps SUI in a user's own Privy Sui wallet into another Sui coin (Cetus, or Aftermath as backup), signed with
// device-approved Privy rawSign: no login token or server key can sign for this wallet.
import {PreparedSales, salePermission} from './prepared-sale.mjs';
import {AggregatorClient, Env} from '@cetusprotocol/aggregator-sdk';
import {toSerializedSignature} from '@mysten/sui/cryptography';
import {SuiGrpcClient} from '@mysten/sui/grpc';
import {Ed25519PublicKey} from '@mysten/sui/keypairs/ed25519';
import {Transaction} from '@mysten/sui/transactions';
import {fromBase58, fromBase64, toHex, normalizeStructTag} from '@mysten/sui/utils';

export const SUI = '0x2::sui::SUI';
const FULLNODE = process.env.SUI_FULLNODE_URL ?? 'https://fullnode.mainnet.sui.io:443';
const SLIPPAGE = 0.01;

const sales = new PreparedSales();
let grpc;
function client() {
  grpc ??= new SuiGrpcClient({network: 'mainnet', baseUrl: FULLNODE});
  return grpc;
}

export async function coinBalance(owner, coinType = SUI) {
  const {balance}=await client().getBalance({owner,coinType});
  if(!/^[0-9]+$/.test(balance?.balance??''))throw new Error('Sui balance unavailable');
  return BigInt(balance.balance);
}
export async function walletBalances(owner) {
  const result=[];let cursor;
  do {
    const page=await client().listBalances({owner,cursor,limit:100});
    result.push(...page.balances.map(b=>({coinType:b.coinType,totalBalance:b.balance})));
    if(!page.hasNextPage)break;
    if(!page.cursor||page.cursor===cursor)throw new Error('Sui balance pagination failed');
    cursor=page.cursor;
  }while(true);
  return result;
}
function sameCoin(a,b){try{return normalizeStructTag(a)===normalizeStructTag(b);}catch{return false;}}
export function executionResult(result){
  const tx=result.Transaction??result.FailedTransaction;
  if(!tx?.digest||typeof tx.status?.success!=='boolean')throw new Error('Sui execution outcome unavailable');
  return {digest:tx.digest,effects:{status:{status:tx.status.success?'success':'failure',error:tx.status.error?.message??'transaction failed'}},
    balanceChanges:(tx.balanceChanges??[]).map(c=>({coinType:c.coinType,owner:{AddressOwner:c.address},amount:c.amount}))};
}
async function submit(txBytes,signature){
  try { return executionResult(await client().executeTransaction({transaction:txBytes,signatures:[signature],include:{balanceChanges:true,effects:true}})); }
  catch(error){error.maybeSent=true;throw error;}
}

// Sui signs blake2b256(intent || transaction bytes); the intent for a transaction is [0, 0, 0].
export function intentMessage(txBytes) {
  const message = new Uint8Array(3 + txBytes.length);
  message.set(txBytes, 3);
  return message;
}

// Privy returns the wallet's ed25519 public key; accept hex, base64 or base58, and prove it's this
// wallet's key by deriving the address.
export function walletPublicKey(value, address) {
  if (typeof value !== 'string' || !value) throw new Error('Sui wallet has no public key');
  const raw = value.startsWith('0x') ? value.slice(2) : value;
  const candidates = [];
  if (/^[0-9a-fA-F]{64,66}$/.test(raw)) candidates.push(Uint8Array.from(Buffer.from(raw, 'hex')));
  try { candidates.push(fromBase64(value)); } catch {}
  try { candidates.push(fromBase58(value)); } catch {}
  for (let bytes of candidates) {
    // A 33-byte key carries the scheme flag first.
    if (bytes.length === 33 && bytes[0] === 0) bytes = bytes.slice(1);
    if (bytes.length !== 32) continue;
    const key = new Ed25519PublicKey(bytes);
    if (key.toSuiAddress() === address) return key;
  }
  throw new Error('Sui wallet public key does not match its address');
}

export function serializedSignature(signatureHex, publicKey) {
  const signature = Uint8Array.from(Buffer.from(signatureHex.replace(/^0x/, ''), 'hex'));
  if (signature.length !== 64) throw new Error('unexpected Sui signature length');
  return toSerializedSignature({signature, signatureScheme: 'ED25519', publicKey});
}

// Two routers: Cetus first, Aftermath when Cetus has no route or its price is short of what the buy or
// sale needs. When neither is enough, both are asked once more a moment later (prices tick). A route is
// Cetus's own router object, or {aftermath, amountOut} from Aftermath; swapTransaction builds either.
const AFTERMATH = 'https://aftermath.finance/api/router';
// Aftermath's JSON writes big integers as "123n".
export const aftermathJson = {
  stringify: (value) => JSON.stringify(value, (_, v) => (typeof v === 'bigint' ? `${v}n` : v)),
  parse: (text) => JSON.parse(text, (_, v) => (typeof v === 'string' && /^-?[0-9]+n$/.test(v) ? BigInt(v.slice(0, -1)) : v)),
};
async function aftermathCall(path, body) {
  const response = await fetch(`${AFTERMATH}/${path}`, {method: 'POST', headers: {'content-type': 'application/json'},
    body: aftermathJson.stringify(body), signal: AbortSignal.timeout(15_000)});
  const text = await response.text();
  if (!response.ok) throw new Error(`Aftermath: ${text.slice(0, 120)}`);
  return aftermathJson.parse(text);
}
async function cetusRoute(from, target, amount, sender) {
  const aggregator = new AggregatorClient({signer: sender, client: client(), env: Env.Mainnet});
  const router = await aggregator.findRouters({from, target, amount: String(amount), byAmountIn: true});
  if (!router || router.insufficientLiquidity || router.error || BigInt(router.amountOut ?? 0) <= 0n) throw new Error('no Cetus route');
  return router;
}
export async function aftermathRoute(from, target, amount) {
  const route = await aftermathCall('trade-route', {coinInType: from, coinOutType: target, coinInAmount: BigInt(amount)});
  const out = route?.coinOut?.amount;
  if (typeof out !== 'bigint' || out <= 0n || route.coinIn?.amount !== BigInt(amount) || !sameCoin(route.coinOut.type, target)) {
    throw new Error('no Aftermath route');
  }
  return {aftermath: route, amountOut: out};
}
// The first route that is `enough`, trying each venue in order, twice; otherwise the best seen (the
// caller's own check then says the price changed), or no route at all.
export async function pickRoute(venues, enough = () => true, pause = 1500) {
  let best = null;
  for (let round = 0; round < 2; round++) {
    if (round) await new Promise((done) => setTimeout(done, pause));
    for (const venue of venues) {
      try {
        const route = await venue();
        if (enough(BigInt(route.amountOut))) return route;
        if (!best || BigInt(route.amountOut) > BigInt(best.amountOut)) best = route;
      } catch {}
    }
  }
  if (best) return best;
  throw new Error('no Sui route for this coin');
}
// At least `minimumOut` after the 1% slippage every swap is built with.
const covers = (minimumOut) => (out) => minimumOut === undefined || out * 99n / 100n >= BigInt(minimumOut);
function findRoute(from, target, amount, sender, minimumOut) {
  return pickRoute([() => cetusRoute(from, target, amount, sender), () => aftermathRoute(from, target, amount)], covers(minimumOut));
}
// The unsigned swap for a route, from `sender`'s wallet back to it.
export async function swapTransaction(route, sender) {
  if (route.aftermath) {
    const {txKind} = await aftermathCall('v1/transactions/trade', {walletAddress: sender, completeRoute: route.aftermath, slippage: SLIPPAGE});
    if (typeof txKind !== 'string') throw new Error('Aftermath sent no transaction');
    const txb = Transaction.fromKind(txKind);
    txb.setSender(sender);
    return txb;
  }
  const txb = new Transaction();
  txb.setSender(sender);
  await new AggregatorClient({signer: sender, client: client(), env: Env.Mainnet}).fastRouterSwap({router: route, txb, slippage: SLIPPAGE});
  return txb;
}

// Aftermath builds its transaction on its own server, and the device approves the bytes as they are. So
// before anything is signed, a dry run must show it only swaps this wallet's coin for the coin it buys,
// back into this same wallet: nothing paid to anyone else, no other coin touched, no more spent than the
// amount (and the fee), at least the minimum received, no object handed to another owner.
export function checkSwapOutcome({tx, sender, from, to, amountIn, minimumOut, gasBudget}) {
  if (!tx?.status?.success) throw new Error('the swap failed its dry run');
  const net = new Map([[from, 0n], [to, 0n], [SUI, 0n]]);
  for (const c of tx.balanceChanges ?? []) {
    if (c.address !== sender) throw new Error('the swap would pay another wallet');
    const coin = [from, to, SUI].find((t) => sameCoin(t, c.coinType));
    if (!coin) throw new Error('the swap would move another coin');
    net.set(coin, net.get(coin) + BigInt(c.amount));
  }
  for (const o of tx.effects?.changedObjects ?? []) {
    const owner = o.outputOwner;
    if (owner && owner.$kind !== 'Shared' && !(owner.$kind === 'AddressOwner' && owner.AddressOwner === sender)) {
      throw new Error('the swap would hand an object to another owner');
    }
  }
  const fee = BigInt(gasBudget);
  // The network fee comes out of SUI: on a buy from what's spent, on a sale from what arrives.
  const spent = -net.get(from), got = net.get(to);
  if (spent > BigInt(amountIn) + (sameCoin(from, SUI) ? fee : 0n)) throw new Error('the swap would spend more than the amount');
  if (got + (sameCoin(to, SUI) ? fee : 0n) < BigInt(minimumOut)) throw new Error('the swap would pay less than its minimum');
}
async function checkSwap(txBytes, route, sender) {
  if (!route.aftermath) return;
  const simulated = await client().simulateTransaction({transaction: txBytes, include: {balanceChanges: true, effects: true}});
  checkSwapOutcome({tx: simulated.Transaction ?? simulated.FailedTransaction, sender,
    from: route.aftermath.coinIn.type, to: route.aftermath.coinOut.type, amountIn: route.aftermath.coinIn.amount,
    minimumOut: route.amountOut * 99n / 100n, gasBudget: Transaction.from(txBytes).getData().gasData.budget});
}

// What `amount` MIST of SUI buys of `coinType` right now.
export async function quoteSwap(coinType, amount, sender, minimumOut) {
  return findRoute(SUI, coinType, amount, sender, minimumOut);
}

export async function quoteSale(coinType, amount, sender, minimumOut) {
  if (!/^0x[0-9a-fA-F]{1,64}::[A-Za-z_][A-Za-z0-9_]*::[A-Za-z_][A-Za-z0-9_]*$/.test(coinType) ||
      coinType === SUI || BigInt(amount) <= 0n) throw new Error('invalid sale');
  try { return await findRoute(coinType, SUI, amount, sender, minimumOut); }
  catch { throw new Error('no sale route'); }
}

// The gas budget this sale's swap will get when it's built to sign (MIST), or null when the wallet
// hasn't the SUI to pay for it, so its gas has to come first. Built the way buildSaleTransaction builds
// it, without choosing SUI coins to pay with (an empty payment): the SDK sizes the budget by simulating
// first, so this is the same number (checked against normal builds of real holdings: 0.0002 to 0.0236
// SUI, mainnet, 2026-12-03). Nothing is signed or sent. A wallet short of SUI makes the node refuse the
// simulation; a direct simulation that gets past that under-counts storage (0.0002 for a swap that
// needs 0.0155), so it isn't used.
export const SALE_GAS_UNKNOWN_BELOW = 50_000_000n;
export async function saleGasBudget(router, sender) {
  const txb=await swapTransaction(router,sender);
  txb.setGasPayment([]);
  try {
    await txb.build({client:client()});
  } catch (error) {
    // Short of SUI (under the most any sale has needed, with room): its gas comes first, whatever it is.
    if(await suiBalance(sender)<SALE_GAS_UNKNOWN_BELOW)return null;
    throw error;
  }
  const budget=BigInt(txb.getData().gasData.budget??0);
  if(budget<=0n)throw new Error('Sui gas estimate unavailable');
  return budget;
}

export async function prepareSale({intentId,wallet,userId,userJwt,accessToken}) {
  const scope = await salePermission({intentId,wallet,userId,accessToken});
  const held = await coinBalance(wallet.address,scope.coinType);
  if (BigInt(scope.amount) <= 0n || BigInt(scope.amount) > held) {
    throw new Error('the sell amount exceeds your holding');
  }
  const router = await quoteSale(scope.coinType,scope.amount,wallet.address,scope.minimumOut);
  if (BigInt(router.amountOut)*99n/100n < BigInt(scope.minimumOut)) throw new Error('sale price changed');
  return {saleId:sales.put(scope,userJwt,router),scope};
}

// Scope is loaded from the confirmed engine intent and consumed once before signing.
export async function commitSale({saleId,scope,wallet,userId,userJwt,rawSign}) {
  if (scope.userId !== userId || scope.walletId !== wallet.id || scope.address !== wallet.address) {
    throw new Error('sale wallet changed');
  }
  const {scope:approved,data:router} = sales.take(saleId,scope,userJwt);
  const held = await coinBalance(wallet.address,approved.coinType);
  if (held < BigInt(approved.amount)) throw new Error('holding changed');
  const publicKey = walletPublicKey(wallet.public_key,wallet.address);
  const txb = await swapTransaction(router,wallet.address);
  const txBytes = await txb.build({client:client()});
  await checkSwap(txBytes,router,wallet.address);
  if (Date.now() >= approved.expiresAtUnixMs) throw new Error('sale expired');
  const signature = serializedSignature(await rawSign(`0x${toHex(intentMessage(txBytes))}`),publicKey);
  if (!(await publicKey.verifyTransaction(txBytes,signature))) throw new Error('signature did not verify');
  const result = await submit(txBytes,signature);
  return saleEffects(result,wallet.address);
}

// Build the exact sell before device approval; consume its confirmed scope once.
export async function buildSale({saleId,scope,wallet,userId,userJwt}) {
  if(scope.userId!==userId || scope.walletId!==wallet.id || scope.address!==wallet.address)throw new Error('sale wallet changed');
  const {scope:approved,data:router}=sales.take(saleId,scope,userJwt);
  return buildSaleTransaction({wallet,approved,router});
}
export async function buildSaleTransaction({wallet,approved,router}) {
  if(approved.address!==wallet.address || BigInt(router.amountOut)*99n/100n<BigInt(approved.minimumOut))throw new Error('sale changed');
  if(await coinBalance(wallet.address,approved.coinType)<BigInt(approved.amount))throw new Error('holding changed');
  const txb=await swapTransaction(router,wallet.address);
  const txBytes=await txb.build({client:client()});
  await checkSwap(txBytes,router,wallet.address);
  checkSaleGas(txb.getData().gasData.budget,await suiBalance(wallet.address));
  return {txBytes,message:`0x${toHex(intentMessage(txBytes))}`,scope:approved};
}
export async function finishSale({wallet,built,signatureHex}) {
  const result=await finishSuiSwap({wallet,coinType:SUI,txBytes:built.txBytes,input:BigInt(built.scope.amount),signatureHex});
  return result;
}
export async function buildSuiTransfer({wallet,recipient,amount,reserve}) {
  const input=BigInt(amount);
  if(input<=0n || await suiBalance(wallet.address)<input+BigInt(reserve))throw new Error('not enough SUI to send and pay gas');
  const txb=new Transaction();txb.setSender(wallet.address);
  const [coin]=txb.splitCoins(txb.gas,[input]);txb.transferObjects([coin],recipient);
  const txBytes=await txb.build({client:client()});
  return {txBytes,input,message:`0x${toHex(intentMessage(txBytes))}`,recipient};
}
// Max on SUI: every SUI coin pays for the transaction as one gas coin, and that whole coin (whatever the
// fee leaves of it) goes to `recipient`, so no SUI stays behind and none is kept for gas. What's left
// after the largest possible fee (the gas budget) must still reach the route's `minimumIn`.
export async function buildSuiTransferAll({wallet,recipient,minimumIn}) {
  const coins=[];let cursor=null;
  do {
    const page=await client().listCoins({owner:wallet.address,coinType:SUI,cursor,limit:100});
    coins.push(...page.objects);
    if(!page.hasNextPage)break;
    if(!page.cursor||page.cursor===cursor)throw new Error('Sui coin listing failed');
    cursor=page.cursor;
  }while(coins.length<256);
  // A transaction pays with at most 256 coins.
  const paying=coins.slice(0,256);
  if(!paying.length)throw new Error('no SUI to sell');
  const total=paying.reduce((sum,c)=>sum+BigInt(c.balance),0n);
  const txb=new Transaction();txb.setSender(wallet.address);
  txb.setGasPayment(paying.map(({objectId,version,digest})=>({objectId,version,digest})));
  txb.transferObjects([txb.gas],recipient);
  const txBytes=await txb.build({client:client()});
  const budget=BigInt(Transaction.from(txBytes).getData().gasData.budget);
  if(total-budget<BigInt(minimumIn))throw new Error('not enough SUI to sell after the network fee');
  return {txBytes,input:total-budget,message:`0x${toHex(intentMessage(txBytes))}`,recipient,all:true};
}
export async function finishSuiTransfer({wallet,built,signatureHex}) {
  const key=walletPublicKey(wallet.public_key,wallet.address);
  const signature=serializedSignature(signatureHex,key);
  if(!await key.verifyTransaction(built.txBytes,signature))throw new Error('signature did not verify');
  const result=await submit(built.txBytes,signature);
  // Max: what actually reached the deposit address (everything the fee left).
  const landed=built.all?(result.balanceChanges??[]).filter(c=>sameCoin(c.coinType,SUI)&&c.owner?.AddressOwner===built.recipient)
    .reduce((sum,c)=>sum+BigInt(c.amount),0n):built.input;
  return {ok:result.effects.status.status==='success',digest:result.digest,amountIn:(landed>0n?landed:built.input).toString()};
}

// The wallet's net SUI credit includes gas. Never send an estimated output to 1Click.
export function saleEffects(result, owner) {
  const ok = result?.effects?.status?.status === 'success';
  const out = (result?.balanceChanges ?? []).filter(c => sameCoin(c.coinType,SUI) && c.owner?.AddressOwner === owner)
    .reduce((sum,c) => sum + BigInt(c.amount),0n);
  return {ok,digest:result?.digest,amountOut:out > 0n ? out.toString() : '0',error:ok ? null : 'sale did not settle'};
}

export async function suiBalance(address) {
  return coinBalance(address,SUI);
}

export function checkRecoveryQuote({minimumOut,expiresAtUnixMs,output}) {
  if(minimumOut===undefined && expiresAtUnixMs===undefined)return;
  if(!/^[1-9][0-9]*$/.test(String(minimumOut??'')) ||
     !Number.isSafeInteger(expiresAtUnixMs) || expiresAtUnixMs<=Date.now() ||
     BigInt(output)*99n/100n<BigInt(minimumOut)) {
    throw new Error('Recovery quote changed or expired; nothing was signed');
  }
}

// Swaps up to `amount` MIST (never touching the last `reserve`, kept for gas) into `coinType`.
// `rawSign(hexMessage)` signs with the user's authorization and returns the signature hex.
// Builds the swap of up to `amount` MIST (never touching the last `reserve`, kept for gas) into
// `coinType`, ready to sign. Nothing here can move money, so every failure says nothing was sent.
export async function buildSuiSwap({wallet, coinType, amount, reserve, minimumOut, expiresAtUnixMs}) {
  try {
    const balance = await suiBalance(wallet.address);
    const spendable = balance > BigInt(reserve) ? balance - BigInt(reserve) : 0n;
    const input = BigInt(amount) < spendable ? BigInt(amount) : spendable;
    if (input <= 0n) throw new Error('no SUI to swap yet');
    const router = await quoteSwap(coinType, input, wallet.address, minimumOut);
    checkRecoveryQuote({minimumOut,expiresAtUnixMs,output:router.amountOut.toString()});
    const txb = await swapTransaction(router, wallet.address);
    const txBytes = await txb.build({client: client()});
    await checkSwap(txBytes, router, wallet.address);
    return {txBytes, input, message: `0x${toHex(intentMessage(txBytes))}`};
  } catch (error) {
    const reason = String(error?.message ?? error);
    throw new Error(reason.includes('nothing was signed') ? reason : `${reason}; nothing was signed`);
  }
}

// Sends a built swap once its signature is in, and reads what arrived. Only a failure while
// submitting may have reached the network.
export async function finishSuiSwap({wallet, coinType, txBytes, input, signatureHex}) {
  const publicKey = walletPublicKey(wallet.public_key, wallet.address);
  const signature = serializedSignature(signatureHex, publicKey);
  if (!(await publicKey.verifyTransaction(txBytes, signature))) {
    throw new Error('Sui signature did not verify; nothing was signed');
  }
  let result;
  try {
    result = await submit(txBytes,signature);
  } catch (error) {
    error.maybeSent = true;
    throw error;
  }
  const ok = result?.effects?.status?.status === 'success';
  const received = (result?.balanceChanges ?? [])
    .filter((c) => sameCoin(c.coinType,coinType) && c.owner?.AddressOwner === wallet.address)
    .reduce((sum, c) => sum + BigInt(c.amount), 0n);
  return {digest: result?.digest, ok, error: ok ? null : result?.effects?.status?.error ?? 'swap failed',
    amountIn: input.toString(), amountOut: received.toString()};
}

// Swaps up to `amount` MIST into `coinType`. `rawSign(hexMessage)` signs with the user's authorization
// and returns the signature hex.
export async function swapFromSui({wallet, coinType, amount, reserve, rawSign, minimumOut, expiresAtUnixMs}) {
  const {txBytes, input, message} = await buildSuiSwap({wallet, coinType, amount, reserve, minimumOut, expiresAtUnixMs});
  const signatureHex = await rawSign(message);
  return finishSuiSwap({wallet, coinType, txBytes, input, signatureHex});
}

// The exact Privy raw_sign request for `message`, as Privy's server SDK sends it: the user's device
// signs this with their own authorization key, and the bridge passes that signature along.
export function rawSignRequest({appId, walletId, message, requestExpiry, baseUrl = 'https://api.privy.io'}) {
  const params = {bytes: message, encoding: 'hex', hash_function: 'blake2b256'};
  return {
    params,
    request: {
      version: 1,
      method: 'POST',
      url: `${baseUrl}/v1/wallets/${walletId}/raw_sign`,
      body: {params},
      headers: {'privy-app-id': appId, 'privy-request-expiry': String(requestExpiry)},
    },
  };
}

export async function transferSui({wallet, recipient, amount, reserve, rawSign}) {
  if (!/^0x[0-9a-fA-F]{64}$/.test(recipient)) throw new Error('invalid Sui recipient');
  const input = BigInt(amount);
  if (input <= 0n) throw new Error('invalid SUI transfer amount');
  const balance = await suiBalance(wallet.address);
  if (balance < input + BigInt(reserve)) throw new Error('not enough SUI to send and pay gas');
  const publicKey = walletPublicKey(wallet.public_key, wallet.address);
  const txb = new Transaction();
  txb.setSender(wallet.address);
  const [coin] = txb.splitCoins(txb.gas, [input]);
  txb.transferObjects([coin], recipient);
  const txBytes = await txb.build({client: client()});
  const signatureHex = await rawSign(`0x${toHex(intentMessage(txBytes))}`);
  const signature = serializedSignature(signatureHex, publicKey);
  if (!(await publicKey.verifyTransaction(txBytes, signature))) throw new Error('Sui signature did not verify');
  const result = await submit(txBytes,signature);
  const ok = result?.effects?.status?.status === 'success';
  return {digest: result?.digest, ok, error: ok ? null : result?.effects?.status?.error ?? 'transfer failed',
    amountIn: input.toString(), recipient};
}
// A prepare step obtains the only allowed destination from 1Click for this same user's Base
// wallet. The engine persists this address before the commit step signs any Sui transaction.
// The route must still pay at least the minimum the user was quoted. A fresh quote's own 1% cushion
// sits under its own price, so it fell below the first quote's minimum whenever SUI ticked down in
// between, failing about every other sale (live, 2026-10-20). The price is read first, and the
// cushion then ends at the quoted minimum (never wider than 1%).
// Max (`all`) asks 1Click for a FLEX_INPUT route: the deposit is everything the transaction's fee leaves,
// a little over `amount`, which FLEX_INPUT swaps (any deposit at or above its minAmountIn), where an
// exact-input deposit that differs would be refunded.
export async function prepareSuiCashout({wallet, evmWallet, solanaWallet, amount, minimumOut, all = false}) {
  if (!solanaWallet && !/^0x[0-9a-fA-F]{40}$/.test(evmWallet)) throw new Error('invalid cash wallet');
  const input = BigInt(amount), least = BigInt(minimumOut);
  if (input <= 0n || least <= 0n) throw new Error('invalid cashout amount');
  const route = async (dry, slippageTolerance) => {
    const quoteRequest = {
      dry, swapType: all ? 'FLEX_INPUT' : 'EXACT_INPUT', slippageTolerance,
      originAsset: 'nep141:sui.omft.near', depositType: 'ORIGIN_CHAIN',
      destinationAsset: solanaWallet ? 'nep141:sol-5ce3bf3a31af18be40ba30f721101b4341690186.omft.near'
        : 'nep141:base-0x833589fcd6edb6e08f4c7c32d4f71b54bda02913.omft.near',
      amount: input.toString(), recipient: solanaWallet ?? evmWallet, recipientType: 'DESTINATION_CHAIN',
      refundTo: wallet.address, refundType: 'ORIGIN_CHAIN',
      deadline: new Date(Date.now() + 240_000).toISOString(),
    };
    const key = process.env.NEAR_INTENTS_API_KEY;
    const response = await fetch('https://1click.chaindefuser.com/v0/quote', {
      method: 'POST',
      headers: {'content-type': 'application/json', ...(key ? {'X-API-Key': key} : {})},
      body: JSON.stringify(quoteRequest),
      signal: AbortSignal.timeout(20_000),
    });
    if (!response.ok) throw new Error('cashout route unavailable');
    const quote = (await response.json()).quote;
    if (quote?.amountIn !== input.toString()) throw new Error('invalid cashout deposit route');
    return quote;
  };
  const moved = () => new Error('The price moved since your quote');
  let price = BigInt((await route(true, 100)).amountOut ?? 0);
  for (let tries = 2; ; tries--) {
    if (price < least) throw moved();
    const quote = await route(false, Number(min(100n, (price - least) * 10000n / price)));
    if (!/^0x[0-9a-fA-F]{64}$/.test(quote.depositAddress ?? '') || quote.depositMemo != null) {
      throw new Error('invalid cashout deposit route');
    }
    if (BigInt(quote.minAmountOut ?? quote.amountOut ?? 0) >= least) {
      return {depositAddress: quote.depositAddress, amountOut: quote.amountOut, minAmountIn: quote.minAmountIn ?? quote.amountIn};
    }
    // SUI ticked down between the two reads: once more at the newer price.
    if (tries === 1) throw moved();
    price = BigInt(quote.amountOut ?? 0);
  }
}
const min = (a, b) => (a < b ? a : b);
// The sale produces SUI; its cash-out keeps 0.02 SUI. Before approving the swap, existing SUI must cover its real budget.
export function checkSaleGas(budget,held) {
  if(!/^[1-9][0-9]*$/.test(String(budget??'')) || BigInt(held)<BigInt(budget))throw new Error('not enough for the transaction gas budget');
}
