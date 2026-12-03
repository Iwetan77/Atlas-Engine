import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {tokenTransfers,nearFailure,wrapActions,prepareCashout,transaction,swapCall,directPools,indexedPool,receivedToken,account,nextNonce,checkCashoutQuote,sentToken,cashDestination,available,wrapFirst,depositActions,GAS_RESERVE,saleRoom,refSwapRoom,REF_SWAP_GAS,STORAGE_GAS,WRAP_GAS,transferGas} from './ref-swap.mjs';
import {PreparedSales} from './prepared-sale.mjs';
const fixture=name=>JSON.parse(readFileSync(new URL('./fixtures/'+name,import.meta.url)));
test('NEAR encoding matches the official near-api-js 7.3.1 vector',()=>{
  const v=fixture('near-transaction.json');
  assert.equal(transaction(v.input).toString('hex'),v.hex);
  assert.throws(()=>transaction({...v.input,nonce:'-1'}));
  assert.throws(()=>transaction({...v.input,receiver:'../another'}));
});
test('captured Ref quotes bind the exact pool, amount and minimum in both directions',()=>{
  const f=fixture('ref-quote.json');
  for(const q of [f.buy,f.sell]){
    const action=swapCall(q),args=action.args,msg=JSON.parse(args.msg);
    assert.equal(args.receiver_id,'v2.ref-finance.near');assert.equal(args.amount,q.amountIn);
    assert.deepEqual(msg.actions,[{pool_id:q.poolId,token_in:q.tokenIn,token_out:q.tokenOut,amount_in:q.amountIn,min_amount_out:q.minimumOut}]);
    assert.equal(action.deposit,'1');
    assert.throws(()=>swapCall({...q,minimumOut:'0'}));
  }
});
test('thin or unrelated Ref pools cannot make an asset tradeable',()=>{
  const p={id:79,pool_kind:'SIMPLE_POOL',token_account_ids:['wrap.near','token.v2.ref-finance.near'],amounts:['1000000000000000000000000000','1']};
  assert.equal(directPools([p],'token.v2.ref-finance.near',3).length,1);
  assert.equal(directPools([p],'token.v2.ref-finance.near',1).length,0);
  assert.equal(directPools([p],'another.near',3).length,0);
  // The same pool as Ref's indexer lists it (shape captured live, 2026-10-04) is found the same way.
  const indexed=indexedPool({id:7,tokenIds:p.token_account_ids,fee:30,shareSupply:'1',pool_kind:'SIMPLE_POOL',
    supplies:Object.fromEntries(p.token_account_ids.map((t,i)=>[t,p.amounts[i]]))});
  assert.equal(directPools([indexed],'token.v2.ref-finance.near',3).length,1);
  assert.equal(indexed.id,7);
  assert.equal(indexedPool(p),p);
  assert.throws(()=>account('bad/token'));
});
test('Ref settlement counts only venue transfers of the output into this wallet',()=>{
  const event=(executor,from,to,amount)=>({outcome:{executor_id:executor,logs:['EVENT_JSON:'+JSON.stringify({standard:'nep141',event:'ft_transfer',data:[{old_owner_id:from,new_owner_id:to,amount}]})],status:{SuccessValue:''}}});
  const receipts=[event('wrap.near','v2.ref-finance.near','alice.near','123'),event('other.near','v2.ref-finance.near','alice.near','999'),event('wrap.near','another.near','alice.near','999')];
  assert.equal(receivedToken({receipts_outcome:receipts},'wrap.near','alice.near'),123n);
});
test('a Ref preparation rejects changes to coin, holding, minimum, owner, token, expiry and replay',()=>{
  const now=1000,scope={userId:'u',walletId:'w',address:'alice.near',quoteId:'q',coinType:'token.v2.ref-finance.near',amount:'10',minimumOut:'9',expiresAtUnixMs:2000};
  const p=new PreparedSales(),id=p.put(scope,'identity-token',{},now);
  for(const change of [{coinType:'other.near'},{amount:'11'},{minimumOut:'8'},{userId:'other'},{expiresAtUnixMs:3000}])assert.throws(()=>p.take(id,{...scope,...change},'identity-token',now));
  assert.throws(()=>p.take(id,scope,'other-token',now));
  assert.throws(()=>p.take(id,scope,'identity-token',2001));
  p.take(id,scope,'identity-token',now);assert.throws(()=>p.take(id,scope,'identity-token',now));
});
test('transactions sent in a row take consecutive nonces even when the node lags',()=>{
  const chain={};
  assert.equal(nextNonce(100,chain),101n);
  // The node still reports 100 after the first went out: the next one must not reuse 101.
  assert.equal(nextNonce(100,chain),102n);
  // The node caught up past what this run used: follow the node.
  assert.equal(nextNonce(150,chain),151n);
  assert.equal(nextNonce(7,{}),8n);
});

// Captured from 1Click on 2026-10-01: 2,000 SHITZU to Solana USDC (ORIGIN_CHAIN, not funded).
const SHITZU_QUOTE={amountIn:'2000000000000000000000',amountOut:'7792945',minAmountOut:'7715015',
  depositAddress:'7478b3f96ffcaffb848a85a269195600a6201f30658fbf671029a5480da89c7d',depositMemo:null};
test("1Click's deposit quote must take exactly the amount, pay the minimum, to a plain NEAR account",()=>{
  checkCashoutQuote(SHITZU_QUOTE,'2000000000000000000000','7715015');
  assert.throws(()=>checkCashoutQuote(SHITZU_QUOTE,'2000000000000000000001','7715015'),/changed/);
  assert.throws(()=>checkCashoutQuote(SHITZU_QUOTE,'2000000000000000000000','7715016'),/changed/);
  assert.throws(()=>checkCashoutQuote({...SHITZU_QUOTE,depositMemo:'123'},'2000000000000000000000','1'),/changed/);
  assert.throws(()=>checkCashoutQuote({...SHITZU_QUOTE,depositAddress:'evil/../x'},'2000000000000000000000','1'),/changed/);
  checkCashoutQuote({...SHITZU_QUOTE,depositAddress:'deposit-1.intents.near'},'2000000000000000000000','1');
});
test('a sale counts only the token moving from this wallet to the deposit address',()=>{
  const log=(executor,from,to,amount)=>({outcome:{executor_id:executor,status:{SuccessValue:''},logs:['EVENT_JSON:'+
    JSON.stringify({standard:'nep141',event:'ft_transfer',data:[{old_owner_id:from,new_owner_id:to,amount}]})]}});
  const result={receipts_outcome:[log('token.0xshitzu.near','me','dep','5'),log('token.0xshitzu.near','me','other','9'),
    log('other.near','me','dep','9'),{outcome:{executor_id:'token.0xshitzu.near',status:{Failure:{}},logs:[]}}]};
  assert.equal(sentToken(result,'token.0xshitzu.near','me','dep'),5n);
});
test('cash lands in the Solana wallet, else Base, else nowhere',()=>{
  assert.equal(cashDestination('SoLWallet1111111111111111111111111111111111','0x'+'1'.repeat(40)).recipient,'SoLWallet1111111111111111111111111111111111');
  assert.equal(cashDestination(null,'0x'+'1'.repeat(40)).asset.startsWith('nep141:base-'),true);
  assert.throws(()=>cashDestination(null,'nope'));
});
test("NEAR sells from native NEAR beyond the gas reserve, wrapping only what's missing",()=>{
  const one=10n**24n;
  const room=saleRoom({storage_usage:182},{gasPrice:100000000n,perByte:10000000000000000000n,purchasePrice:1000000000n});
  assert.equal(available('wrap.near',0n,one,room),one-room);
  assert.equal(available('wrap.near',2n,room/2n,room),2n);
  assert.equal(available('token.0xshitzu.near',7n,one,room),7n);
  assert.deepEqual(wrapFirst('wrap.near',3n,'10').map(a=>[a.method,a.deposit]),[['near_deposit','7']]);
  assert.deepEqual(wrapFirst('wrap.near',10n,'10'),[]);
  assert.deepEqual(wrapFirst('token.0xshitzu.near',0n,'10'),[]);
});
test("the deposit registers 1Click's address on the token only when it isn't yet, then transfers",async()=>{
  const realFetch=globalThis.fetch;
  const answer=(value)=>new Response(JSON.stringify({result:{result:[...Buffer.from(JSON.stringify(value))]}}));
  try{
    let registered=null;
    globalThis.fetch=async(url,init)=>{
      const body=JSON.parse(init.body),method=body.params.method_name;
      if(method==='storage_balance_of')return answer(registered);
      if(method==='storage_balance_bounds')return answer({min:'1250000000000000000000',max:null});
      throw new Error('unexpected call '+method);
    };
    const fresh=await depositActions('token.0xshitzu.near','7478b3f96ffcaffb848a85a269195600a6201f30658fbf671029a5480da89c7d','2000');
    assert.deepEqual(fresh.map(a=>a.method),['storage_deposit','ft_transfer']);
    assert.equal(fresh[0].deposit,'1250000000000000000000');
    assert.deepEqual(fresh[1].args,{receiver_id:'7478b3f96ffcaffb848a85a269195600a6201f30658fbf671029a5480da89c7d',amount:'2000'});
    assert.equal(fresh[1].deposit,'1');
    registered={total:'1250000000000000000000',available:'0'};
    const again=await depositActions('token.0xshitzu.near','7478b3f96ffcaffb848a85a269195600a6201f30658fbf671029a5480da89c7d','2000');
    assert.deepEqual(again.map(a=>a.method),['ft_transfer']);
  }finally{globalThis.fetch=realFetch;}
});
test('a deposit with its storage registration encodes as one transaction of two actions',()=>{
  const v=fixture('near-transaction.json');
  const actions=[{method:'storage_deposit',args:{account_id:'a.near',registration_only:true},gas:'30000000000000',deposit:'1250000000000000000000'},
    {method:'ft_transfer',args:{receiver_id:'a.near',amount:'1'},gas:'30000000000000',deposit:'1'}];
  const bytes=transaction({...v.input,actions});
  // signer (u32 length + bytes), key type and key, nonce, receiver (u32 length + bytes), block hash.
  const at=4+v.input.signer.length+1+32+8+4+v.input.receiver.length+32;
  assert.equal(bytes.readUInt32LE(at),2);
  // Each action is a FunctionCall (2) naming its method.
  assert.equal(bytes[at+4],2);
  assert.equal(bytes.subarray(at+9,at+9+15).toString(),'storage_deposit');
});


test('device NEAR batch builds consecutive nonces from one chain read and verifies every signature before sending',async()=>{
  const {buildNearCalls,finishNearCalls}=await import('./ref-swap.mjs');
  const {ed25519}=await import('@noble/curves/ed25519');
  const {sha256}=await import('@noble/hashes/sha256');
  const {toBase58}=await import('@mysten/sui/utils');
  const key=new Uint8Array(32).fill(7),pub=ed25519.getPublicKey(key);
  const wallet={id:'w',address:Buffer.from(pub).toString('hex'),public_key:'ed25519:'+toBase58(pub)};
  const original=globalThis.fetch;let reads=0,broadcasts=0;
  try{
    globalThis.fetch=async(_url,init)=>{
      const body=JSON.parse(init.body);
      if(body.method==='query'){reads++;return new Response(JSON.stringify({result:{nonce:100,block_hash:'11111111111111111111111111111111'}}));}
      broadcasts++;
      if(broadcasts===2)throw new Error('connection dropped');
      return new Response(JSON.stringify({result:{status:{SuccessValue:''},transaction:{hash:'landed-1'},receipts_outcome:[]}}));
    };
    const action={method:'near_deposit',args:{},gas:'30000000000000',deposit:'1'};
    const calls=await buildNearCalls(wallet,[{receiver:'wrap.near',actions:[action]},{receiver:'wrap.near',actions:[action]}]);
    assert.equal(reads,1);
    const offset=4+wallet.address.length+1+32;
    assert.equal(calls[0].bytes.readBigUInt64LE(offset),101n);
    assert.equal(calls[1].bytes.readBigUInt64LE(offset),102n);
    const signatures=calls.map(c=>'0x'+Buffer.from(ed25519.sign(sha256(c.bytes),key)).toString('hex'));
    await assert.rejects(()=>finishNearCalls({wallet,built:{calls},signatures:[signatures[0],'0x'+'00'.repeat(64)]}),/signature did not verify/);
    assert.equal(broadcasts,0);
    await assert.rejects(()=>finishNearCalls({wallet,built:{calls},signatures}),error=>{
      assert.deepEqual(error.sent,['landed-1']);assert.equal(error.maybeSent,true);
      assert.match(error.message,/Step 2/);return true;
    });
  }finally{globalThis.fetch=original;}
});

test('a NEAR cash-out goes through when the price ticks down after the quote, never below its minimum',async()=>{
  const original=globalThis.fetch;
  // The SUI sale's live numbers (#33), here for wNEAR: the quote promised at least 940241; seconds later
  // 1Click's price was 949453, whose own 1% cushion (939958) was under it.
  const prices=[949739,949453,949453],asked=[];
  globalThis.fetch=async(url,init)=>{
    const body=JSON.parse(init.body);
    if(!String(url).includes('1click')){
      const result=body.method==='gas_price'?{gas_price:'100000000'}:body.method==='EXPERIMENTAL_protocol_config'?{runtime_config:{storage_amount_per_byte:'10000000000000000000',min_gas_purchase_price:'1000000000'}}
        :body.params.request_type==='view_account'?{amount:'50000000000000000000000',storage_usage:182}
        :{result:[...Buffer.from(JSON.stringify('2000000000000000000000000'))]};
      return new Response(JSON.stringify({result}),{status:200});
    }
    asked.push(body);
    const out=BigInt(prices[asked.length-1]);
    return new Response(JSON.stringify({quote:{amountIn:body.amount,amountOut:out.toString(),
      minAmountOut:(out*BigInt(10000-body.slippageTolerance)/10000n).toString(),
      ...(body.dry?{}:{depositAddress:'deposit-1.intents.near'}),depositMemo:null}}),{status:200});
  };
  try{
    const wallet={id:'w-1',address:'a'.repeat(64)};
    const args={wallet,userId:'u-1',userJwt:'jwt',solanaWallet:'9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM',
      amount:'1000000000000000000000000',minimumOut:'940241'};
    const prepared=await prepareCashout(args);
    assert.equal(prepared.depositAddress,'deposit-1.intents.near');
    assert.deepEqual(asked.map(a=>[a.dry,a.slippageTolerance]),[[true,100],[false,100],[false,97]]);
    // Below the quoted minimum, nothing is prepared.
    prices.splice(0,3,930000);asked.length=0;
    await assert.rejects(()=>prepareCashout(args),/price moved/);
    assert.equal(asked.length,1);
  }finally{globalThis.fetch=original;}
});

test('a Max NEAR sale keeps what NEAR holds back before running it, so NEAR accepts it', () => {
  // NEAR's own rule (nearcore fees.rs calculate_tx_cost): send fees at the gas price, plus prepaid gas and
  // execution fees at max(gas price, min_gas_purchase_price), plus deposits, must fit the balance; after
  // it the account must still hold its storage.
  const prices={gasPrice:100000000n,perByte:10000000000000000000n,purchasePrice:1000000000n};
  const T=1000000000000n, storage=182n*prices.perByte, registrations=2n*125n*prices.perByte;
  const cost=(prepaid,amount)=>9n*T/10n*prices.gasPrice+(prepaid+33n*T/10n)*prices.purchasePrice+amount+registrations+1n;
  // Live failure, 2026-10-23: 0.452112466879… NEAR, the old room, 100 Tgas prepaid: NotEnoughBalance.
  const balance=452112466879251254768118n;
  const oldRoom=(182n+250n)*prices.perByte+110n*T*prices.gasPrice+1n;
  assert.ok(cost(100n*T,balance-oldRoom)>balance);
  // The room now, with each call's lean prepaid gas: NEAR accepts it and the storage stays.
  const prepaid=STORAGE_GAS+WRAP_GAS+STORAGE_GAS+transferGas('wrap.near');
  assert.equal(prepaid,14n*T);
  const room=saleRoom({storage_usage:182},prices);
  assert.ok(balance-cost(prepaid,balance-room)>=storage);
  // A coin other than wNEAR prepays at most the same (one registration, a 10 Tgas transfer).
  assert.ok(STORAGE_GAS+transferGas('token.0xshitzu.near')<=prepaid);
  assert.throws(()=>saleRoom({},prices),/unavailable/);
});

test("a wallet's first NEAR sale registers it on wNEAR before wrapping, so the transfer isn't short", async () => {
  const original=globalThis.fetch;
  let registered=false;
  globalThis.fetch=async(_url,init)=>{
    const p=JSON.parse(init.body).params;
    const args=JSON.parse(Buffer.from(p.args_base64??'','base64').toString()||'{}');
    const value=p.method_name==='storage_balance_of'?(registered?{total:'1250000000000000000000',available:'0'}:null)
      :p.method_name==='storage_balance_bounds'?{min:'1250000000000000000000',max:'1250000000000000000000'}:args;
    return new Response(JSON.stringify({result:{result:[...Buffer.from(JSON.stringify(value))]}}),{status:200});
  };
  try{
    const first=await wrapActions('wrap.near',0n,'442112000000000000000000','a'.repeat(64));
    assert.deepEqual(first.map(a=>[a.method,a.deposit]),[['storage_deposit','1250000000000000000000'],['near_deposit','442112000000000000000000']]);
    registered=true;
    const later=await wrapActions('wrap.near',0n,'442112000000000000000000','a'.repeat(64));
    assert.deepEqual(later.map(a=>a.method),['near_deposit']);
    assert.deepEqual(await wrapActions('wrap.near',10n,'10','a'.repeat(64)),[]);
  }finally{globalThis.fetch=original;}
});
test("a NEAR broadcast error says NEAR's reason, and a refused transaction counts as not sent", () => {
  const refused = nearFailure({error: {name: 'HANDLER_ERROR', cause: {name: 'INVALID_TRANSACTION', info: {}},
    data: {TxExecutionError: {InvalidTxError: {LackBalanceForState: {amount: '70000000000000000000'}}}}}}, 0, []);
  assert.match(refused.message, /NEAR refused step 1 .*LackBalanceForState/);
  assert.equal(refused.maybeSent, false);
  const timeout = nearFailure({error: {name: 'HANDLER_ERROR', cause: {name: 'TIMEOUT_ERROR'}}}, 1, ['tx1']);
  assert.match(timeout.message, /Step 2 could not be verified .*1 earlier transaction\(s\) sent: tx1/);
  assert.equal(timeout.maybeSent, true);
  const failed = nearFailure({result: {status: {Failure: {ActionError: {}}}, transaction: {hash: 'tx2'}}}, 0, []);
  assert.match(failed.message, /failed on NEAR .*coins didn't move/);
  assert.deepEqual(failed.sent, ['tx2']);
  assert.equal(nearFailure({result: {status: {SuccessValue: ''}, transaction: {hash: 'ok'}}}, 0, []), null);
});

test('a NEAR sale that went through is recognised from wNEAR\'s plain transfer log', () => {
  // Live 2026-10-23: the sale sent 0.429692… wNEAR to 1Click (which paid out 2.097164 USDC), but wrap.near logs
  // only "Transfer … from … to …", so the event-only check read 0 and called it failed.
  const result = fixture('near-sale-wnear-logs.json');
  const user = 'bc7683e9ad63f5d0aeab1128c4ca86acb68baeec08d2b2f79c91e5bdc57254b8';
  const deposit = '0c25a6daa5dd44691a6ecf3ffc9596f4ca3dcfaf50b6f4adcbe9cb2f90274003';
  assert.equal(sentToken(result, 'wrap.near', user, deposit), 429692466879251254768117n);
  // Events still count, and once: a receipt with events ignores its plain lines.
  const both = {receipts_outcome: [{outcome: {executor_id: 'tok.near', status: {SuccessValue: ''}, logs: [
    'Transfer 5 from a.near to b.near',
    'EVENT_JSON:{"standard":"nep141","version":"1.0.0","event":"ft_transfer","data":[{"old_owner_id":"a.near","new_owner_id":"b.near","amount":"5"}]}']}}]};
  assert.equal(sentToken(both, 'tok.near', 'a.near', 'b.near'), 5n);
  assert.deepEqual(tokenTransfers({receipts_outcome: [{outcome: {executor_id: 'tok.near', status: {Failure: {}}, logs: ['Transfer 5 from a.near to b.near']}}]}, 'tok.near'), []);
});
test('a Ref swap prepays enough for the heaviest swap seen, and the wallet must hold what NEAR holds back for it',()=>{
  const T=1000000000000n,prices={gasPrice:100000000n,perByte:10000000000000000000n,purchasePrice:1000000000n};
  // Mainnet 2026-12-03: the token's share (42, meta-pool.near) + Ref's burn (9.7) + its reserved steps (50).
  assert.ok(REF_SWAP_GAS>=102n*T+40n*T);
  assert.equal(swapCall(fixture('ref-quote.json').sell).gas,String(REF_SWAP_GAS));
  // A registered wallet with 182 bytes: storage, then 152 Tgas held at 0.001 NEAR per Tgas, then sending.
  const room=refSwapRoom({storage_usage:182},prices,0n);
  assert.equal(room,1820000000000000000000n+152n*T*1000000000n+T*100000000n+1n);
  // The old 0.03 NEAR top-up couldn't cover it, nor the old 180 Tgas swap even 0.05.
  assert.ok(room>30000000000000000000000n&&180n*T*1000000000n>50000000000000000000000n);
  // A first sale also pays wNEAR's registration before the swap.
  assert.equal(refSwapRoom({storage_usage:182},prices,1250000000000000000000n),room+1250000000000000000000n);
  assert.throws(()=>refSwapRoom({},prices,0n),/unavailable/);
});
