"""Optional Temporal adapter. Configure a dedicated development namespace."""
import asyncio, os
from datetime import timedelta
from temporalio import activity, workflow
from temporalio.client import Client
from temporalio.worker import Worker
from temporalio.common import RetryPolicy
with workflow.unsafe.imports_passed_through():
    from engine import Engine
    from adapters import PauseAdapter, FortressAdapter

@activity.defn
async def dispatch_proof(event_id: str) -> str:
    e=Engine(os.environ['PROOF_DB'],PauseAdapter(os.environ['PAUSE_URL'],os.environ['PAUSE_TOKEN']),FortressAdapter(os.environ['FORTRESS_HEALTH_URL'],os.environ['FORTRESS_COMMIT_URL'],os.environ['FORTRESS_TOKEN']))
    return await asyncio.to_thread(e.dispatch,event_id)

@workflow.defn
class ProofDispatch:
    @workflow.run
    async def run(self,event_id: str) -> str:
        return await workflow.execute_activity(dispatch_proof,event_id,start_to_close_timeout=timedelta(seconds=60),retry_policy=RetryPolicy(maximum_attempts=5))

async def main():
    ns=os.environ['TEMPORAL_NAMESPACE']
    if not ns.startswith('dev-'): raise RuntimeError('dedicated dev- namespace required')
    c=await Client.connect(os.environ['TEMPORAL_ADDRESS'],namespace=ns,api_key=os.environ['TEMPORAL_API_KEY'],tls=True)
    await Worker(c,task_queue='phoenix-proof-dev',workflows=[ProofDispatch],activities=[dispatch_proof]).run()

if __name__=='__main__': asyncio.run(main())
