"""Explicitly configured remote contracts; no production fallback."""
import json, urllib.request, urllib.parse
from engine import Blocked
DEVNET_RPC='https://api.devnet.solana.com'
DEVNET_GENESIS='EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG'
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self,*args,**kwargs): return None

def request(url, token=None, body=None):
    u=urllib.parse.urlsplit(url)
    if u.username or u.password or u.fragment or not (u.scheme=='https' or (u.scheme=='http' and u.hostname in ('127.0.0.1','localhost','::1'))): raise Blocked('invalid endpoint')
    headers={'Accept':'application/json'}
    if token: headers['Authorization']='Bearer '+token
    if body is not None: headers['Content-Type']='application/json'
    req=urllib.request.Request(url,headers=headers,data=None if body is None else json.dumps(body).encode())
    with urllib.request.build_opener(NoRedirect()).open(req,timeout=5) as r:
        raw=r.read(65537)
        if len(raw)>65536: raise Blocked('oversized reply')
        def unique(pairs):
            d={}
            for k,v in pairs:
                if k in d: raise ValueError('duplicate JSON key')
                d[k]=v
            return d
        return json.loads(raw,object_pairs_hook=unique,parse_constant=lambda _: (_ for _ in ()).throw(ValueError('invalid JSON constant')))

class PauseAdapter:
    def __init__(self,url,token):
        if not token: raise Blocked('missing pause token')
        self.url,self.token=url,token
    def state(self): return request(self.url,self.token)

class FortressAdapter:
    def __init__(self,health_url,commit_url,token):
        if not token: raise Blocked('missing fortress token')
        self.health_url,self.commit_url,self.token=health_url,commit_url,token
    def health(self): return request(self.health_url,self.token)
    def commit(self,event): return request(self.commit_url,self.token,event)

class SolanaDevnet:
    def __init__(self,rpc=request): self.rpc=rpc
    def _call(self,method,params):
        if method not in ('getGenesisHash','getSlot','getVersion'): raise Blocked('read-only RPC method required')
        result=self.rpc(DEVNET_RPC,body={'jsonrpc':'2.0','id':1,'method':method,'params':params})
        if 'error' in result or 'result' not in result: raise Blocked('RPC failure')
        return result['result']
    def status(self):
        # Solana genesis hashes can be represented by an RPC-specific full hash;
        # require exact known devnet genesis, never fall back to another network.
        if self._call('getGenesisHash',[]) != DEVNET_GENESIS: raise Blocked('not verified devnet')
        return {'cluster':'devnet','slot':self._call('getSlot',[{'commitment':'finalized'}])}
