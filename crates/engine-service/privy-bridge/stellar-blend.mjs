// Savings on Stellar: the user's own Stellar wallet lends USDC in Blend's Fixed pool and takes it
// back out. Every transaction here is the user's, signed on their device; the bridge only builds,
// asks for the approval and submits. Fees are paid in the wallet's own XLM, bought with the user's
// cash on the way in. Checked against Stellar mainnet on 2026-12-06.
import {Account, Address, Asset, Contract, Memo, nativeToScVal, Networks, Operation, scValToNative,
  SorobanDataBuilder, StrKey, TransactionBuilder, xdr} from '@stellar/stellar-base';

export const POOL = 'CAJJZSGMMM3PD7N33TAPHGBUGTB43OC73HVIK2L2G6BNGGGYOSSYBXBD';
export const USDC_SAC = 'CCW67TSZV3SSS2HXMBQ5JFGCKJNXKZM7UQUWUZPUTHXSTZLEO7SJMI75';
export const USDC_ISSUER = 'GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN';
export const USDC = new Asset('USDC', USDC_ISSUER);
const RPC = process.env.STELLAR_RPC_URL || 'https://mainnet.sorobanrpc.com';
const HORIZON = process.env.STELLAR_HORIZON_URL || 'https://horizon.stellar.org';
// Blend request types: lend (not as collateral) and take back.
export const SUPPLY = 0;
export const WITHDRAW = 1;
// A withdrawal this large takes the whole position, interest included.
export const EVERYTHING = (1n << 62n);
const TIMEOUT_SECS = 180;
// What a transaction offers to pay to be included (stroops), on top of Soroban's resource fee.
const INCLUSION_FEE = 10_000;
const SCALAR_7 = 10_000_000n;
const SCALAR_12 = 1_000_000_000_000n;
const UNITS = /^[1-9][0-9]{0,18}$/;

export class Refused extends Error {}

async function rpc(method, params) {
  const response = await fetch(RPC, {method: 'POST', headers: {'content-type': 'application/json'},
    body: JSON.stringify({jsonrpc: '2.0', id: 1, method, params}), signal: AbortSignal.timeout(20_000)});
  const body = await response.json();
  if (body.error) throw new Error(`Stellar RPC: ${body.error.message ?? 'refused'}`);
  return body.result;
}

// "12.3456789" → 123456789n: Horizon always gives 7 decimals.
export function stroops(amount) {
  const [whole, frac = ''] = String(amount).split('.');
  return BigInt(whole) * SCALAR_7 + BigInt(frac.padEnd(7, '0').slice(0, 7));
}
// 123456789n → "12.3456789", as Stellar operations take amounts.
export function decimal(units) {
  const s = units.toString().padStart(8, '0');
  return `${s.slice(0, -7)}.${s.slice(-7)}`;
}

/** The wallet as Stellar sees it: whether it exists, its sequence, XLM, USDC and reserve. */
export async function account(address) {
  if (!StrKey.isValidEd25519PublicKey(address)) throw new Refused('not a Stellar account');
  const response = await fetch(`${HORIZON}/accounts/${address}`, {signal: AbortSignal.timeout(15_000)});
  if (response.status === 404) return {exists: false, sequence: '0', xlm: 0n, usdc: 0n, trustline: false, reserve: 0n};
  if (!response.ok) throw new Error(`Horizon ${response.status}`);
  const body = await response.json();
  const native = body.balances.find((b) => b.asset_type === 'native');
  const usdc = body.balances.find((b) => b.asset_code === 'USDC' && b.asset_issuer === USDC_ISSUER);
  const entries = 2n + BigInt(body.subentry_count ?? 0) + BigInt(body.num_sponsoring ?? 0) - BigInt(body.num_sponsored ?? 0);
  return {exists: true, sequence: body.sequence, xlm: stroops(native?.balance ?? '0'), usdc: usdc ? stroops(usdc.balance) : 0n,
    trustline: Boolean(usdc), reserve: entries * 5_000_000n};
}

async function simulate(tx) {
  const result = await rpc('simulateTransaction', {transaction: tx.toXDR()});
  if (result.error) throw new Refused(`Blend refused: ${String(result.error).split('\n')[0].slice(0, 200)}`);
  return result;
}

// A read of the pool, run as a simulation from any account.
async function read(method, ...args) {
  const source = new Account(USDC_ISSUER, '0');
  const tx = new TransactionBuilder(source, {fee: '100', networkPassphrase: Networks.PUBLIC})
    .addOperation(new Contract(POOL).call(method, ...args)).setTimeout(30).build();
  return scValToNative(xdr.ScVal.fromXDR((await simulate(tx)).results[0].xdr, 'base64'));
}

/** Blend's yearly rate for lenders of a reserve, from its interest model (Blend v2). */
export function supplyApy(reserve, backstopRate) {
  const {config: c, data: d} = reserve;
  const supplied = BigInt(d.b_supply) * BigInt(d.b_rate);
  if (supplied === 0n) return 0;
  const util = Number(BigInt(d.d_supply) * BigInt(d.d_rate) * SCALAR_7 / supplied) / 1e7;
  const [target, irMod] = [c.util / 1e7, Number(d.ir_mod) / 1e7];
  const [base, one, two, three] = [c.r_base, c.r_one, c.r_two, c.r_three].map((r) => r / 1e7);
  let borrow;
  if (util <= target) borrow = (util / target * one + base) * irMod;
  else if (util <= 0.95) borrow = ((util - target) / (0.95 - target) * two + one + base) * irMod;
  else borrow = (util - 0.95) / 0.05 * three + irMod * (two + one + base);
  const apr = borrow * util * (1 - backstopRate / 1e7);
  // Interest compounds as the share price grows.
  return (Math.exp(apr) - 1) * 100;
}

const pool = () => Promise.all([read('get_reserve', new Address(USDC_SAC).toScVal()), read('get_config')]);
const ratesOf = (reserve, config) => ({
  apyPct: supplyApy(reserve, config.bstop_rate),
  // 0-1 active, 2-3 on ice (no new borrowing), 4+ frozen (no lending either).
  status: config.status,
});

/** The pool's rate for lenders now, and whether it takes deposits. */
export async function rate() {
  const [reserve, config] = await pool();
  return {supplied: 0n, ...ratesOf(reserve, config)};
}

/** What `address` has lent in the pool (USDC, 7 decimals), and the pool's rate now. */
export async function position(address) {
  const [[reserve, config], positions] = await Promise.all([
    pool(),
    read('get_positions', new Address(address).toScVal()),
  ]);
  const shares = BigInt(positions.supply?.[reserve.config.index] ?? 0);
  return {supplied: shares * BigInt(reserve.data.b_rate) / SCALAR_12, ...ratesOf(reserve, config)};
}

// XLM bought on Stellar's own exchange when a withdrawal would leave too little for fees.
export const REFUEL = 10_000_000n;

/** The cheapest way to buy REFUEL XLM with USDC now: its cost (7 decimals) and path. */
export async function xlmQuote() {
  const url = `${HORIZON}/paths/strict-receive?source_assets=USDC:${USDC_ISSUER}` +
    `&destination_asset_type=native&destination_amount=${decimal(REFUEL)}`;
  const response = await fetch(url, {signal: AbortSignal.timeout(15_000)});
  if (!response.ok) throw new Error(`Horizon ${response.status}`);
  const best = (await response.json())._embedded.records
    .map((r) => ({cost: stroops(r.source_amount), path: r.path}))
    .sort((a, b) => (a.cost < b.cost ? -1 : 1))[0];
  if (!best) throw new Refused('XLM cannot be bought right now');
  return best;
}

/** Everything the engine needs to plan: the wallet, its savings, and what 1 XLM costs (3% room,
 * left out for a plain balance read). */
export async function state(address, {xlmPrice = true} = {}) {
  const [wallet, savings, xlm] = await Promise.all([account(address), position(address),
    xlmPrice ? xlmQuote().catch(() => null) : null]);
  return {address, ...wallet, ...savings, xlmCost: xlm ? xlm.cost * 103n / 100n + 1n : null};
}

/** Buys REFUEL XLM with at most `sendMax` of the wallet's USDC, for its own fees. */
export function refuelTx(source, sendMax, path = []) {
  return builder(source, INCLUSION_FEE)
    .addOperation(Operation.pathPaymentStrictReceive({sendAsset: USDC, sendMax: decimal(sendMax),
      destination: source.accountId(), destAsset: Asset.native(), destAmount: decimal(REFUEL),
      path: path.map((a) => a.asset_type === 'native' ? Asset.native() : new Asset(a.asset_code, a.asset_issuer))}))
    .setTimeout(TIMEOUT_SECS).build();
}

const builder = (source, fee) => new TransactionBuilder(source, {fee: String(fee), networkPassphrase: Networks.PUBLIC});

/** Lets the wallet hold USDC (its 0.5 XLM reserve stays the user's). */
export function trustTx(address, sequence) {
  return builder(new Account(address, sequence), INCLUSION_FEE)
    .addOperation(Operation.changeTrust({asset: USDC})).setTimeout(TIMEOUT_SECS).build();
}

function request(type, amount) {
  return xdr.ScVal.scvMap([
    new xdr.ScMapEntry({key: xdr.ScVal.scvSymbol('address'), val: new Address(USDC_SAC).toScVal()}),
    new xdr.ScMapEntry({key: xdr.ScVal.scvSymbol('amount'), val: nativeToScVal(amount, {type: 'i128'})}),
    new xdr.ScMapEntry({key: xdr.ScVal.scvSymbol('request_type'), val: nativeToScVal(type, {type: 'u32'})}),
  ]);
}

/** One pool call for the user's own wallet, simulated and ready to sign: lend or take back `amount`. */
export async function submitTx(source, type, amount) {
  const user = new Address(source.accountId()).toScVal();
  const call = new Contract(POOL).call('submit', user, user, user, xdr.ScVal.scvVec([request(type, amount)]));
  const draft = builder(new Account(source.accountId(), source.sequenceNumber()), INCLUSION_FEE)
    .addOperation(call).setTimeout(TIMEOUT_SECS).build();
  const sim = await simulate(draft);
  const auth = (sim.results[0].auth ?? []).map((a) => xdr.SorobanAuthorizationEntry.fromXDR(a, 'base64'));
  // The user is the transaction's source, so its signature authorizes the call: nothing else may.
  if (auth.some((a) => a.credentials().switch().name !== 'sorobanCredentialsSourceAccount')) {
    throw new Refused('Blend asked for an authorization other than the wallet itself');
  }
  // Resource fee with room, as simulation can undercount slightly.
  const resourceFee = BigInt(sim.minResourceFee) * 12n / 10n;
  const op = draft.operations[0];
  return builder(source, BigInt(INCLUSION_FEE) + resourceFee)
    .addOperation(Operation.invokeHostFunction({func: op.func, auth}))
    .setSorobanData(new SorobanDataBuilder(sim.transactionData).setResourceFee(resourceFee).build())
    .setTimeout(TIMEOUT_SECS).build();
}

/** Pays `amount` of USDC to a deposit address, its memo saying whose it is. */
export function paymentTx(source, to, amount, memo) {
  if (!StrKey.isValidEd25519PublicKey(to)) throw new Refused('deposit address is not a Stellar account');
  const b = builder(source, INCLUSION_FEE)
    .addOperation(Operation.payment({destination: to, asset: USDC, amount: decimal(amount)}));
  if (memo) b.addMemo(/^[0-9]{1,19}$/.test(memo) ? Memo.id(memo) : Memo.text(memo));
  return b.setTimeout(TIMEOUT_SECS).build();
}

const units = (value, what) => {
  if (!UNITS.test(String(value))) throw new Refused(`invalid ${what}`);
  return BigInt(value);
};

/**
 * The transactions for one step, in the order they're sent:
 * - trust: let the wallet hold USDC;
 * - supply: lend everything the wallet holds in USDC;
 * - withdraw: take `withdraw` (or everything) back, buy XLM with up to `refuel` of it when the
 *   engine asks (fees), and pay `pay` to 1Click's deposit with its memo.
 */
export async function build(address, input) {
  const wallet = await account(address);
  if (!wallet.exists) throw new Refused('Your Stellar wallet is not set up yet');
  const source = new Account(address, wallet.sequence);
  const spare = wallet.xlm - wallet.reserve;
  if (input.step === 'trust') {
    if (wallet.trustline) throw new Refused('already holds USDC');
    if (spare < 5_000_000n + BigInt(INCLUSION_FEE)) throw new Refused('not enough XLM to hold USDC');
    return {step: 'trust', txs: [trustTx(address, wallet.sequence)]};
  }
  if (input.step === 'supply') {
    const amount = wallet.usdc;
    if (amount === 0n) throw new Refused('no USDC to put in savings');
    if (input.minimum !== undefined && amount < units(input.minimum, 'minimum')) throw new Refused('the USDC has not all arrived');
    const tx = await submitTx(source, SUPPLY, amount);
    if (spare < BigInt(tx.fee)) throw new Refused('not enough XLM for the fee');
    return {step: 'supply', amount: amount.toString(), txs: [tx]};
  }
  if (input.step === 'withdraw') {
    const {supplied} = await position(address);
    const all = input.withdraw === 'all';
    const amount = all ? EVERYTHING : units(input.withdraw, 'amount');
    const pay = units(input.pay, 'payment');
    const refuel = input.refuel ? units(input.refuel, 'refuel') : 0n;
    // What reaches the wallet: the amount asked, or the whole position; the XLM and the payment
    // never spend more than that plus what the wallet already holds.
    if (pay + refuel > (all ? supplied : amount) + wallet.usdc) throw new Refused('more than your savings');
    if (!all && amount > supplied) throw new Refused('more than your savings');
    const txs = [await submitTx(source, WITHDRAW, amount)];
    if (refuel > 0n) txs.push(refuelTx(source, refuel, (await xlmQuote()).path));
    txs.push(paymentTx(source, input.payTo, pay, input.memo));
    if (spare < txs.reduce((sum, tx) => sum + BigInt(tx.fee), 0n)) throw new Refused('not enough XLM for the fee');
    return {step: 'withdraw', amount: pay.toString(), txs};
  }
  throw new Refused('unknown step');
}

/** The hash each transaction's signature covers, as the device approves it. */
export const hashes = (txs) => txs.map((tx) => '0x' + tx.hash().toString('hex'));

/** Adds the wallet's signature (hex from Privy) to each transaction, checked against the wallet. */
export function attach(address, txs, signatures) {
  return txs.map((tx, i) => {
    tx.addSignature(address, Buffer.from(signatures[i].replace(/^0x/, ''), 'hex').toString('base64'));
    return tx;
  });
}

async function landed(hash) {
  for (let i = 0; i < 30; i++) {
    const result = await rpc('getTransaction', {hash});
    if (result.status === 'SUCCESS') return;
    if (result.status === 'FAILED') throw Object.assign(new Error('Stellar refused the transaction'), {maybeSent: false});
    await new Promise((r) => setTimeout(r, 2_000));
  }
  throw Object.assign(new Error('Stellar has not confirmed it yet'), {maybeSent: true});
}

/** Sends each signed transaction once the one before it has landed. */
export async function submit(txs) {
  const sent = [];
  for (const tx of txs) {
    const result = await rpc('sendTransaction', {transaction: tx.toXDR()});
    if (result.status === 'ERROR') {
      throw Object.assign(new Error('Stellar refused the transaction'), {sent, maybeSent: sent.length > 0});
    }
    sent.push(result.hash);
    try {
      await landed(result.hash);
    } catch (error) {
      error.sent = sent;
      error.maybeSent ||= sent.length > 1;
      throw error;
    }
  }
  return sent;
}

/** Rebuilds transactions kept between prepare and commit. */
export const restore = (envelopes) => envelopes.map((e) => TransactionBuilder.fromXDR(e, Networks.PUBLIC));
