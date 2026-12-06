"""Local trusted operator CLI; not an authenticated multi-user server."""
import argparse, json, os
from adapters import PauseAdapter, FortressAdapter, SolanaDevnet
from engine import Engine, Blocked

def main():
    p=argparse.ArgumentParser(); sub=p.add_subparsers(dest='action',required=True)
    i=sub.add_parser('issue'); i.add_argument('owner'); i.add_argument('--difficulty',type=int,default=10)
    a=sub.add_parser('accept'); a.add_argument('owner'); a.add_argument('id'); a.add_argument('nonce')
    sub.add_parser('devnet-status')
    # No direct dispatch CLI: external delivery remains deliberately gated by worker configuration.
    args=p.parse_args()
    try:
        if args.action=='devnet-status': result=SolanaDevnet().status()
        else:
            e=Engine(os.environ['PROOF_DB'],PauseAdapter(os.environ['PAUSE_URL'],os.environ['PAUSE_TOKEN']),FortressAdapter(os.environ['FORTRESS_HEALTH_URL'],os.environ['FORTRESS_COMMIT_URL'],os.environ['FORTRESS_TOKEN']))
            result=e.issue(args.owner,args.difficulty) if args.action=='issue' else e.accept(args.owner,args.id,args.nonce)
        print(json.dumps(result))
    except Exception:
        p.exit(1,'Operation blocked or unavailable; check local configuration.\n')
if __name__=='__main__': main()
