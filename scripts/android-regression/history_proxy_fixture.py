"""Owned fixture using the NUC proxy's actual actor/store without editing it."""
import asyncio
import hashlib
import importlib.util
from pathlib import Path
import sys
import uuid
from aiohttp import web
from connection_pressure import Bridge, ROOT

sys.path.insert(0, str(ROOT/'target/proxy-test-deps'))
source=Path('/home/art/projects/my-cli/scripts/history-proxy')
spec=importlib.util.spec_from_file_location('owned_history_proxy',source/'__init__.py',submodule_search_locations=[str(source)])
package=importlib.util.module_from_spec(spec);sys.modules[spec.name]=package;spec.loader.exec_module(package)
from owned_history_proxy.actor import UpstreamActor
from owned_history_proxy.store import HistoryStore

class ActorBridge(Bridge):
    def __init__(self, root, runtime):
        self.actors={};self.token_hashes={};self.delays={};self.faults=[]
        self.store=HistoryStore(root/'store')
        super().__init__(root,runtime)

    def hold_output(self, name):
        async def arm(): self.delays[name]=asyncio.Event()
        self.call(arm())

    async def pty(self, request):
        name=request.match_info['name'];since=int(request.query.get('since',0))
        token=request.headers.get('Authorization','').removeprefix('Bearer ')
        digest=hashlib.sha256(token.encode()).hexdigest()
        self.attaches.append({'name':name,'since':since,'tokenHash':hashlib.sha256(request.headers.get('Authorization','').encode()).hexdigest()})
        actor=self.actors.get(name)
        if actor is None or self.token_hashes.get(name)!=digest:
            previous=actor
            if actor: await actor.stop('owned token changed',4003)
            incarnation=uuid.uuid4().hex
            self.store.upsert_session(name,1,incarnation,token)
            actor=UpstreamActor(name,1,incarnation,token,f'http://127.0.0.1:{self.runtime.port}',self.store,previous=previous)
            self.actors[name]=actor;self.token_hashes[name]=digest;actor.start()
            await asyncio.wait_for(actor.ready.wait(),10)
        fixture=self
        class Socket(web.WebSocketResponse):
            async def send_bytes(self, data, **kwargs):
                gate=fixture.delays.get(name)
                if gate is not None: await gate.wait()
                return await super().send_bytes(data,**kwargs)
            async def close(self, **kwargs):
                if kwargs.get('code')==4005:
                    state=actor.downstream_clients.get(self,{})
                    fixture.faults.append({'name':name,'code':4005,'queueOverflow':state.get('closing',False),'queuedBytes':state.get('bytes',0)})
                    gate=fixture.delays.pop(name,None)
                    if gate: gate.set()
                return await super().close(**kwargs)
        ws=Socket(max_msg_size=262144);await ws.prepare(request)
        self.clients[name]=ws
        try: await actor.handle_downstream_ws(ws,since)
        finally:
            if self.clients.get(name) is ws:self.clients.pop(name,None)
        return ws

    def close(self):
        async def stop():
            for gate in self.delays.values():gate.set()
            self.delays.clear()
            await asyncio.gather(*(a.stop('owned fixture shutdown') for a in self.actors.values()),return_exceptions=False)
        self.call(stop())
        super().close()
