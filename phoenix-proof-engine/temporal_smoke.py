"""Development smoke test. No real dispatch, Fortress calls, or Solana writes."""
import asyncio
import os
import re
import sys
import uuid
from datetime import timedelta

from temporalio import activity
from temporalio.client import Client
from temporalio.testing import WorkflowEnvironment
from temporalio.worker import Worker

from temporal_worker import ProofDispatch


@activity.defn(name="dispatch_proof")
async def synthetic_dispatch(event_id: str) -> str:
    if not event_id.startswith("synthetic-"):
        raise ValueError("synthetic event required")
    if activity.info().attempt == 1:
        raise RuntimeError("intentional synthetic transient failure")
    return "synthetic-recovered"


async def exercise(client: Client) -> None:
    suffix = uuid.uuid4().hex
    queue = "phoenix-proof-smoke-" + suffix
    workflow_id = "phoenix-proof-smoke-" + suffix
    async with Worker(client, task_queue=queue,
                      workflows=[ProofDispatch], activities=[synthetic_dispatch]):
        result = await client.execute_workflow(
            ProofDispatch.run, "synthetic-" + suffix,
            id=workflow_id, task_queue=queue,
            execution_timeout=timedelta(seconds=90))
    if result != "synthetic-recovered":
        raise RuntimeError("unexpected smoke result")
    print("Synthetic workflow completed after retry:", workflow_id)


async def main() -> None:
    if sys.argv[1:] == ["--cloud"]:
        namespace = os.environ.get("TEMPORAL_NAMESPACE", "")
        address = os.environ.get("TEMPORAL_ADDRESS", "")
        key = os.environ.get("TEMPORAL_API_KEY", "")
        if not re.fullmatch(r"dev-[a-z0-9-]+\.[a-z0-9-]+", namespace):
            raise RuntimeError("dedicated dev namespace handle required")
        if address != namespace + ".tmprl.cloud:7233" or not key:
            raise RuntimeError("matching namespace TLS endpoint and key required")
        client = await Client.connect(address, namespace=namespace,
                                      api_key=key, tls=True)
        await exercise(client)
    elif not sys.argv[1:]:
        async with await WorkflowEnvironment.start_local() as env:
            await exercise(env.client)
    else:
        raise SystemExit("invalid arguments")


if __name__ == "__main__":
    asyncio.run(main())
