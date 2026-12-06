import concurrent.futures, hashlib, tempfile, unittest
from pathlib import Path
from engine import Engine, Blocked, proof_hash, meets
from adapters import SolanaDevnet, DEVNET_GENESIS
class Pause:
    def __init__(self): self.p={'cluster':'devnet','is_paused':False,'epoch':1,'checkpoint_hash':'a'*64,'observed_at':100}
    def state(self): return self.p.copy()
class Fortress:
    def __init__(self): self.f={'service':'phoenix-fortress','status':'READY','ledger_sync':True,'chain_height':1,'tip_hash':'b'*64}; self.events={}; self.drop=False
    def health(self): return self.f.copy()
    def commit(self,event):
        self.events.setdefault(event['id'],event)
        if self.drop: raise OSError('lost response')
        return {'id':event['id'],'accepted':True}
def mine(p):
    for i in range(100000):
        n=f'{i:016x}'
        if meets(proof_hash(p,n),p['difficulty']): return n
    raise AssertionError('no test proof')
class Tests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory(); self.addCleanup(self.tmp.cleanup); self.now=100; self.p=Pause(); self.f=Fortress(); self.db=Path(self.tmp.name)/'proof.db'; self.e=Engine(self.db,self.p,self.f,lambda:self.now)
    def challenge(self):
        p=self.e.issue('alice',4); return p,mine(p)
    def test_hash_vector(self):
        self.assertEqual(proof_hash({'a':1},'0000000000000000'),hashlib.sha256(b'["phoenix-proof/v1",{"a":1},"0000000000000000"]').hexdigest()); self.assertTrue(meets('003f'+'f'*60,10)); self.assertFalse(meets('0040'+'0'*60,10))
    def test_accept_replay_and_owner(self):
        p,n=self.challenge()
        with self.assertRaises(Blocked): self.e.accept('bob',p['id'],n)
        self.e.accept('alice',p['id'],n)
        with self.assertRaises(Blocked): self.e.accept('alice',p['id'],n)
    def test_expiry(self):
        p,n=self.challenge(); self.now=220; self.p.p['observed_at']=220
        with self.assertRaises(Blocked): self.e.accept('alice',p['id'],n)
    def test_pause(self):
        p,n=self.challenge(); self.p.p['is_paused']=True
        with self.assertRaises(Blocked): self.e.accept('alice',p['id'],n)
    def test_stale(self):
        self.now=116
        with self.assertRaises(Blocked): self.e.issue('alice')
    def test_fortress_unready(self):
        self.f.f['status']='FAILED'
        with self.assertRaises(Blocked): self.e.issue('alice')
    def test_epoch_change(self):
        p,n=self.challenge(); self.p.p['epoch']=2
        with self.assertRaises(Blocked): self.e.accept('alice',p['id'],n)
    def test_checkpoint_change(self):
        p,n=self.challenge(); self.p.p['checkpoint_hash']='c'*64
        with self.assertRaises(Blocked): self.e.accept('alice',p['id'],n)
    def test_concurrent(self):
        p,n=self.challenge()
        def attempt(_):
            try: self.e.accept('alice',p['id'],n); return True
            except Blocked: return False
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool: self.assertEqual(sum(pool.map(attempt,range(8))),1)
    def test_retry_and_restart(self):
        p,n=self.challenge(); self.e.accept('alice',p['id'],n); self.f.drop=True
        with self.assertRaises(OSError): self.e.dispatch(p['id'])
        self.f.drop=False; e=Engine(self.db,self.p,self.f,lambda:self.now); self.assertEqual(e.dispatch(p['id']),'sent'); self.assertEqual(e.dispatch(p['id']),'already_sent'); self.assertEqual(len(self.f.events),1)
    def test_dispatch_pause(self):
        p,n=self.challenge(); self.e.accept('alice',p['id'],n); self.p.p['is_paused']=True
        with self.assertRaises(Blocked): self.e.dispatch(p['id'])
        self.assertFalse(self.f.events)
    def test_rate_limit(self):
        for _ in range(5): self.e.issue('alice')
        with self.assertRaises(Blocked): self.e.issue('alice')
    def test_devnet_guard(self):
        def rpc(url,body): return {'result':DEVNET_GENESIS if body['method']=='getGenesisHash' else 42}
        self.assertEqual(SolanaDevnet(rpc).status()['slot'],42)
        with self.assertRaises(Blocked): SolanaDevnet(lambda *a,**k:{'result':'mainnet'}).status()
        with self.assertRaises(Blocked): SolanaDevnet(rpc)._call('sendTransaction',[])
if __name__=='__main__': unittest.main()
