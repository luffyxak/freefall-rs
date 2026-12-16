"""Smoke test: `freefall serve`, one simulated app, then `freefall mcp` lists tools and observes."""
import asyncio, json, struct, subprocess, sys, time, os
sys.path.insert(0, os.path.dirname(__file__))
import websockets
from parity import FRAMES, base_create
BIN = os.environ.get("FREEFALL_BIN", os.path.join(os.path.dirname(__file__), "../brain/target/release/freefall"))
PORT = 18765
async def main():
    srv = subprocess.Popen([BIN, "serve", "--port", str(PORT), "--provider", "fake:demo"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    print("serve:", srv.stdout.readline().decode().strip()); time.sleep(0.3)
    async with websockets.connect(f"ws://127.0.0.1:{PORT}/v1/session") as ws:
        await ws.send(json.dumps({"type": "session.create", "data": base_create()}))
        await ws.send(struct.pack(">BdI", 1, time.monotonic(), 1) + FRAMES[1])
        await asyncio.sleep(0.3)
        mcp = await asyncio.create_subprocess_exec(BIN, "mcp", env={**os.environ, "FREEFALL_PORT": str(PORT)}, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        async def rpc(i, method, params):
            mcp.stdin.write((json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n").encode()); await mcp.stdin.drain()
            return json.loads(await asyncio.wait_for(mcp.stdout.readline(), 10))
        r = await rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})
        print("init:", r["result"]["serverInfo"])
        r = await rpc(2, "tools/list", {}); print("tools:", [t["name"] for t in r["result"]["tools"]])
        r = await rpc(3, "tools/call", {"name": "freefall_tasks", "arguments": {}}); print("tasks:", json.dumps(r)[:300])
        r = await rpc(4, "tools/call", {"name": "freefall_observe", "arguments": {}}); print("observe:", json.dumps(r)[:300])
        mcp.stdin.close(); await mcp.wait()
    srv.terminate()
asyncio.run(main())
