"""Tests for the gateway in windows/frigate_win."""

import asyncio
import unittest
from typing import Any

import aiohttp
from aiohttp import web

from frigate.const import IS_WINDOWS

if IS_WINDOWS:
    # windows/ is only on the path of a Windows install
    from frigate_win.gateway import Context, Gateway
    from frigate_win.settings import GatewaySettings, Listener


@unittest.skipUnless(IS_WINDOWS, "the gateway only runs on Windows")
class TestWebSocketProxy(unittest.IsolatedAsyncioTestCase):
    """A websocket through the gateway to a stand-in for MyNVR's server."""

    async def asyncSetUp(self) -> None:
        self.runners: list[web.AppRunner] = []
        # what the stand-in saw of the closing handshake
        self.upstream: dict[str, Any] = {}
        self.upstream_done = asyncio.Event()

        async def echo(request: web.Request) -> web.WebSocketResponse:
            ws = web.WebSocketResponse(autoclose=False)
            await ws.prepare(request)

            async for message in ws:
                await ws.send_str(message.data)

            self.upstream["code"] = ws.close_code
            # answers the closing frame a little late, like a busy server
            await asyncio.sleep(0.2)
            transport = request.transport
            self.upstream["open"] = transport is not None and not transport.is_closing()
            await ws.close()
            self.upstream_done.set()
            return ws

        async def closes(request: web.Request) -> web.WebSocketResponse:
            ws = web.WebSocketResponse(autoclose=False)
            await ws.prepare(request)
            await ws.receive()
            await ws.close(code=4002)
            # the code of the answer to the closing frame, 1006 without one
            self.upstream["code"] = ws.close_code
            self.upstream_done.set()
            return ws

        upstream_app = web.Application()
        upstream_app.router.add_get("/echo", echo)
        upstream_app.router.add_get("/closes", closes)
        upstream_url = await self._serve(upstream_app)

        settings = GatewaySettings(
            tls_enabled=False,
            ipv6_enabled=False,
            internal_port=0,
            external_port=0,
            listeners=[],
            base_path="",
            web_dir="",
            cert_dir="",
            acme_dir="",
        )
        self.gateway = Gateway(settings, None)
        self.gateway.session = aiohttp.ClientSession()

        async def proxy(request: web.Request) -> web.StreamResponse:
            ctx = Context(
                listener=Listener(
                    port=0, hosts=["127.0.0.1"], tls=False, internal=True
                ),
                scheme="http",
                server_port=0,
                raw_uri=request.path,
                path=request.path,
                query="",
                ingress="",
            )
            url = upstream_url + request.path
            return await self.gateway._proxy_websocket(request, ctx, url, None)

        front_app = web.Application()
        front_app.router.add_get("/{tail:.*}", proxy)
        self.front_url = await self._serve(front_app)
        self.session = aiohttp.ClientSession()

    async def _serve(self, app: web.Application) -> str:
        """Serve the app on a free port, with the defaults the gateway uses."""
        runner = web.AppRunner(app, shutdown_timeout=1)
        await runner.setup()
        self.runners.append(runner)
        await web.TCPSite(runner, "127.0.0.1", 0).start()
        host, port = runner.addresses[0][:2]
        return f"http://{host}:{port}"

    async def asyncTearDown(self) -> None:
        await self.session.close()

        for runner in reversed(self.runners):
            await runner.cleanup()

        if self.gateway.session is not None:
            await self.gateway.session.close()

    async def test_close_from_the_client_waits_for_the_upstream(self) -> None:
        async with self.session.ws_connect(f"{self.front_url}/echo") as ws:
            await ws.send_str("hello")
            self.assertEqual((await ws.receive(timeout=5)).data, "hello")
            await ws.close(code=4001)

        await asyncio.wait_for(self.upstream_done.wait(), 5)
        # the code is passed on, and the connection stays open for the answer
        self.assertEqual(self.upstream, {"code": 4001, "open": True})
        # 1006 only reports a lost connection and is never sent
        self.assertEqual(ws.close_code, 1000)

    async def test_close_from_the_upstream_reaches_the_client(self) -> None:
        async with self.session.ws_connect(f"{self.front_url}/closes") as ws:
            await ws.send_str("bye")
            message = await ws.receive(timeout=5)

        self.assertEqual(message.type, aiohttp.WSMsgType.CLOSE)
        self.assertEqual(message.data, 4002)
        await asyncio.wait_for(self.upstream_done.wait(), 5)
        self.assertEqual(self.upstream, {"code": 1000})


if __name__ == "__main__":
    unittest.main()
