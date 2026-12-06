// An Atlas Link held on Arc pays out with one USDC transfer from its escrow, signed here with the
// link's secret and only ever to the signed-in person's own wallet. Its gas is Arc's own USDC, from
// the escrow itself: the claim reserve the sender added. Whatever the gas doesn't use goes with it.
import {keccak256} from 'viem';
import {privateKeyToAccount} from 'viem/accounts';

import {escrowKey} from './base-authorization.mjs';

export const ARC_CHAIN_ID = 5042;
export const ARC_USDC = '0x3600000000000000000000000000000000000000';
// One USDC transfer costs about 40k gas on Arc.
export const CLAIM_GAS = 80_000n;
// Arc's base fee is about 20 gwei; a fee past this is a node gone wrong.
const MAX_FEE_CAP = 1_000n * 10n ** 9n;
const ADDRESS = /^0x[0-9a-fA-F]{40}$/;

// Can't pay at least `minimum` after gas: the gift stays in the link.
export class TooCostly extends Error {}

// The signed transfer of everything in the escrow (`native`, Arc's 18-decimal USDC balance) less
// its gas, to `to`. Refused when that's less than `minimum` (6 decimals).
export async function arcPayout({secret, to, nonce, baseFee, tip, native, minimum}) {
  const {key, address} = escrowKey(secret);
  if (!ADDRESS.test(to ?? '')) throw new Error('invalid wallet');
  if (typeof nonce !== 'number' || nonce < 0) throw new Error('invalid nonce');
  const maxFee = baseFee * 2n + tip;
  if (maxFee > MAX_FEE_CAP) throw new TooCostly('Arc gas is too high now');
  const gasCost = CLAIM_GAS * maxFee;
  const amount = native > gasCost ? (native - gasCost) / 10n ** 12n : 0n;
  if (amount === 0n || amount < minimum) throw new TooCostly('less than the gift after gas');
  const data = '0xa9059cbb' + to.slice(2).toLowerCase().padStart(64, '0') + amount.toString(16).padStart(64, '0');
  const tx = {type: 'eip1559', chainId: ARC_CHAIN_ID, nonce, to: ARC_USDC, data, value: 0n, gas: CLAIM_GAS,
    maxFeePerGas: maxFee, maxPriorityFeePerGas: tip};
  const raw = await privateKeyToAccount('0x' + Buffer.from(key).toString('hex')).signTransaction(tx);
  return {escrow: address, to: to.toLowerCase(), amount, raw, hash: keccak256(raw)};
}

// What arcPayout needs from Arc for `escrow`: its next nonce, the base fee and tip, its balance.
export async function arcState(escrow, rpc = process.env.ATLAS_ARC_RPC_URL || 'https://rpc.mainnet.arc.io') {
  const call = async (method, params) => {
    const response = await fetch(rpc, {method: 'POST', headers: {'content-type': 'application/json'},
      body: JSON.stringify({jsonrpc: '2.0', id: 1, method, params}), signal: AbortSignal.timeout(8000)});
    const body = await response.json();
    if (body.error || body.result === undefined) throw new Error('Arc unavailable');
    return body.result;
  };
  const [chainId, nonce, block, tip, native] = await Promise.all([
    call('eth_chainId', []),
    call('eth_getTransactionCount', [escrow, 'pending']),
    call('eth_getBlockByNumber', ['latest', false]),
    call('eth_maxPriorityFeePerGas', []),
    call('eth_getBalance', [escrow, 'latest']),
  ]);
  if (Number(chainId) !== ARC_CHAIN_ID) throw new Error('not Arc');
  return {nonce: Number(nonce), baseFee: BigInt(block.baseFeePerGas), tip: BigInt(tip), native: BigInt(native)};
}
