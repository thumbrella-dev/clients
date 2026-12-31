import asyncio
import tempfile
import unittest
from pathlib import Path

from aiohttp import web

from thumbrella import Client, UploadSource


class UploadTests(unittest.IsolatedAsyncioTestCase):
    async def test_python_upload_reads_ranges(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "media.png"
            path.write_bytes(b"abcdef")
            seen = []
            async def endpoint(request):
                ws = web.WebSocketResponse()
                await ws.prepare(request)
                start = await ws.receive_json()
                seen.append(start)
                await ws.send_json({"type": "ready", "url": "http://127.0.0.1/upload/test/media.png", "ttl": 10})
                await ws.send_json({"type": "range", "id": 1, "offset": 1, "length": 3})
                data = await ws.receive_bytes()
                seen.append(data)
                await ws.close()
                return ws
            app = web.Application()
            app.router.add_get("/upload", endpoint)
            runner = web.AppRunner(app)
            await runner.setup()
            site = web.TCPSite(runner, "127.0.0.1", 0)
            await site.start()
            port = site._server.sockets[0].getsockname()[1]
            client = Client(f"http://127.0.0.1:{port}")
            session = await client.async_upload(UploadSource(path, etag="v1"))
            await session.closed
            self.assertEqual(seen[0]["etag"], "v1")
            self.assertEqual(seen[0]["size"], 6)
            self.assertEqual(seen[1], b"bcd")
            self.assertEqual(session.bytes_sent, 3)
            await runner.cleanup()

    async def test_sync_upload_runs_on_shared_background_loop(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "media.png"
            path.write_bytes(b"abcdef")
            async def endpoint(request):
                ws = web.WebSocketResponse()
                await ws.prepare(request)
                await ws.receive_json()
                await ws.send_json({"type": "ready", "url": "http://127.0.0.1/upload/test/media.png", "ttl": 10})
                await ws.send_json({"type": "range", "id": 1, "offset": 0, "length": 6})
                await ws.receive_bytes()
                await ws.close()
                return ws
            app = web.Application()
            app.router.add_get("/upload", endpoint)
            runner = web.AppRunner(app)
            await runner.setup()
            site = web.TCPSite(runner, "127.0.0.1", 0)
            await site.start()
            port = site._server.sockets[0].getsockname()[1]
            session = await asyncio.to_thread(Client(f"http://127.0.0.1:{port}").upload, path)
            await session.closed
            self.assertEqual(session.bytes_sent, 6)
            await runner.cleanup()
