"""Dev-only proof engine. No signing or transaction submission."""
import hashlib, json, re, secrets, sqlite3, time
from contextlib import contextmanager

HEX = re.compile(r'[0-9a-f]{64}\Z')
NONCE = re.compile(r'[0-9a-f]{16,128}\Z')

def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=True).encode()

def proof_hash(challenge, nonce):
    if not isinstance(nonce, str) or not NONCE.fullmatch(nonce) or len(nonce) % 2:
        raise ValueError('invalid nonce')
    return hashlib.sha256(canonical(['phoenix-proof/v1', challenge, nonce])).hexdigest()

def meets(digest, difficulty):
    return bool(isinstance(digest, str) and HEX.fullmatch(digest) and type(difficulty) is int
                and 1 <= difficulty <= 24 and int(digest, 16) < 1 << (256-difficulty))

class Blocked(RuntimeError): pass

class Engine:
    def __init__(self, db, pause, fortress, clock=time.time):
        self.db, self.pause, self.fortress, self.clock = db, pause, fortress, clock
        with self.tx() as c:
            c.execute('CREATE TABLE IF NOT EXISTS challenges (id TEXT PRIMARY KEY, owner TEXT NOT NULL, payload TEXT NOT NULL, used INTEGER NOT NULL DEFAULT 0)')
            c.execute('CREATE TABLE IF NOT EXISTS outbox (id TEXT PRIMARY KEY, payload TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0)')
    @contextmanager
    def tx(self):
        c = sqlite3.connect(self.db, timeout=15, isolation_level=None)
        try:
            c.execute('BEGIN IMMEDIATE')
            yield c
            c.commit()
        except BaseException:
            c.rollback(); raise
        finally: c.close()
    def gate(self):
        try:
            f = self.fortress.health()
            p = self.pause.state()
            now = self.clock()
            if not (f['service']=='phoenix-fortress' and f['status']=='READY' and f['ledger_sync'] is True
                    and type(f['chain_height']) is int and f['chain_height'] >= 0 and HEX.fullmatch(f['tip_hash'])):
                raise ValueError('fortress not ready')
            if not (p['cluster']=='devnet' and p['is_paused'] is False and type(p['epoch']) is int
                    and p['epoch'] >= 0 and HEX.fullmatch(p['checkpoint_hash'])
                    and type(p['observed_at']) in (int,float) and 0 <= now-p['observed_at'] <= 15):
                raise ValueError('pause state unavailable, stale or paused')
            return p['epoch'], p['checkpoint_hash']
        except Exception as e:
            raise Blocked('integration gate unavailable or closed') from e
    def issue(self, owner, difficulty=10, ttl=120):
        if not isinstance(owner,str) or not re.fullmatch(r'[A-Za-z0-9_.:-]{1,128}',owner): raise ValueError('invalid owner')
        if type(difficulty) is not int or not 1<=difficulty<=24 or type(ttl) is not int or not 1<=ttl<=300: raise ValueError('invalid limits')
        with self.tx() as c:
            epoch, checkpoint = self.gate()
            now=int(self.clock())
            active=c.execute('SELECT payload FROM challenges WHERE owner=? AND used=0',(owner,)).fetchall()
            if sum(json.loads(row[0])['expires_at']>now for row in active)>=5: raise Blocked('active challenge limit')
            p={'id':secrets.token_hex(32),'owner':owner,'epoch':epoch,'checkpoint_hash':checkpoint,'difficulty':difficulty,'expires_at':now+ttl}
            c.execute('INSERT INTO challenges (id,owner,payload) VALUES (?,?,?)',(p['id'],owner,canonical(p).decode()))
            return p
    def accept(self, owner, challenge_id, nonce):
        with self.tx() as c:
            row=c.execute('SELECT payload,used FROM challenges WHERE id=? AND owner=?',(challenge_id,owner)).fetchone()
            if not row or row[1]: raise Blocked('unknown or consumed challenge')
            p=json.loads(row[0]); digest=proof_hash(p,nonce)
            if not meets(digest,p['difficulty']): raise ValueError('invalid proof')
            if self.gate()!=(p['epoch'],p['checkpoint_hash']) or self.clock()>=p['expires_at']: raise Blocked('expired or changed epoch')
            event={'specversion':'1.0','id':p['id'],'source':'urn:phoenix:proof-engine:devnet','type':'org.phoenix.proof.accepted.v1','data':{'challenge':p,'nonce':nonce,'digest':digest,'kind':'computational-proof'}}
            c.execute('UPDATE challenges SET used=1 WHERE id=?',(challenge_id,))
            c.execute('INSERT INTO outbox (id,payload) VALUES (?,?)',(challenge_id,canonical(event).decode()))
            return event
    def dispatch(self, event_id):
        with self.tx() as c:
            row=c.execute('SELECT payload,sent FROM outbox WHERE id=?',(event_id,)).fetchone()
            if not row: raise Blocked('unknown event')
            if row[1]: return 'already_sent'
            event=json.loads(row[0]); p=event['data']['challenge']
            if self.gate()!=(p['epoch'],p['checkpoint_hash']): raise Blocked('changed epoch')
            # Receiver MUST atomically enforce epoch/checkpoint and idempotency.
            ack=self.fortress.commit(event)
            if not isinstance(ack,dict) or ack.get('id')!=event_id or ack.get('accepted') is not True: raise Blocked('no matching acknowledgement')
            c.execute('UPDATE outbox SET sent=1 WHERE id=?',(event_id,))
            return 'sent'
