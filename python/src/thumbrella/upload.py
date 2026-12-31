"""Seekable local sources and WebSocket upload sessions."""

from __future__ import annotations

import asyncio
import base64
import datetime
import inspect
import os
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Awaitable, Protocol, Union
from urllib.parse import urlsplit, urlunsplit

import aiohttp


class UploadReader(Protocol):
    size: int
    filename: str | None
    mime: str | None
    modified: str | int | float | datetime.datetime | None

    def read(self, offset: int, length: int) -> bytes | Awaitable[bytes]: ...


@dataclass
class UploadSource:
    source: str | os.PathLike[str] | UploadReader
    filename: str | None = None
    extension: str | None = None
    mime: str | None = None
    etag: str | None = None
    modified: str | int | float | datetime.datetime | None = None
    size: int | None = None
    key: str | None = None
    cache: str | None = None

    @property
    def label(self) -> str:
        if isinstance(self.source, (str, os.PathLike)):
            return os.fspath(self.source)
        return self.filename or getattr(self.source, "filename", None) or "upload"


UploadInput = Union[str, os.PathLike[str], UploadReader, UploadSource]


def as_source(value: UploadInput) -> UploadSource:
    if isinstance(value, UploadSource):
        return value
    if isinstance(value, (str, os.PathLike)) or (hasattr(value, "size") and hasattr(value, "read")):
        return UploadSource(value)
    if isinstance(value, dict) and "source" in value:
        return UploadSource(**value)
    raise ValueError("upload requires a file path or seekable UploadReader")


def _metadata(source: UploadSource) -> tuple[dict[str, Any], Any]:
    data = source.source
    if isinstance(data, (str, os.PathLike)):
        path = Path(data)
        if "://" in str(data):
            raise ValueError("upload paths must be local files, not URLs")
        file = path.open("rb")
        try:
            stat = os.fstat(file.fileno())
            size = stat.st_size
            filename = path.name
            modified = int(stat.st_mtime * 1000) if stat.st_mtime >= 0 else None
            mime = None
        except BaseException:
            file.close()
            raise
        def read(offset: int, length: int) -> bytes:
            file.seek(offset)
            return file.read(length)
        close = file.close
    else:
        size = data.size
        filename = getattr(data, "filename", None)
        mime = getattr(data, "mime", None)
        modified = getattr(data, "modified", None)
        read = data.read
        close = lambda: None
    if not isinstance(size, int) or size < 0 or size > 2**53 - 1:
        close()
        raise ValueError("upload size must be a non-negative safe integer")
    if source.size is not None and source.size != size:
        close()
        raise ValueError("upload size does not match the source")
    modified = source.modified if source.modified is not None else modified
    if isinstance(modified, datetime.datetime):
        modified = int(modified.timestamp() * 1000)
    if isinstance(modified, float):
        if modified < 0:
            close()
            raise ValueError("upload modified value is invalid")
        modified = int(modified)
    metadata = {"size": size}
    for name, value in (("filename", source.filename or filename), ("extension", source.extension),
                        ("mime", source.mime or mime), ("etag", source.etag), ("modified", modified)):
        if value is not None:
            metadata[name] = value
    return metadata, (read, close)


class UploadSession:
    def __init__(self, socket: Any, reader: Any, url: str, ttl: int):
        self.url = url
        self.ttl = ttl
        self.bytes_sent = 0
        self.error: Exception | None = None
        self._socket = socket
        self._reader = reader
        self._closed = asyncio.Event()
        self._stopped = False
        self._session: aiohttp.ClientSession | None = None
        self._task = asyncio.create_task(self._run())

    @property
    def closed(self) -> Awaitable[None]:
        return self.wait_closed()

    def close(self) -> None:
        if self._stopped:
            return
        def stop() -> None:
            self._stopped = True
            if not self._task.done():
                self._task.cancel()
            else:
                self._closed.set()
        try:
            current = asyncio.get_running_loop()
        except RuntimeError:
            current = None
        if current is self._task.get_loop():
            stop()
        else:
            self._task.get_loop().call_soon_threadsafe(stop)

    async def wait_closed(self) -> None:
        if asyncio.get_running_loop() is self._task.get_loop():
            await self._closed.wait()
        else:
            future = asyncio.run_coroutine_threadsafe(self._closed.wait(), self._task.get_loop())
            await asyncio.wrap_future(future)
        if self.error is not None:
            raise self.error

    async def _run(self) -> None:
        try:
            async for message in self._socket:
                if message.type == aiohttp.WSMsgType.TEXT:
                    import json
                    data = json.loads(message.data)
                    if data.get("type") == "error":
                        raise RuntimeError(data.get("message") or "upload server error")
                    if data.get("type") != "range":
                        continue
                    offset, length = data["offset"], data["length"]
                    if offset < 0 or length <= 0 or length > 64 * 1024:
                        raise ValueError("invalid upload range")
                    position = offset
                    while position < offset + length:
                        want = min(16 * 1024, offset + length - position)
                        value = self._reader[0](position, want)
                        if inspect.isawaitable(value):
                            value = await value
                        if not value or len(value) > want:
                            raise ValueError("upload reader returned an invalid length")
                        await self._socket.send_bytes(value)
                        self.bytes_sent += len(value)
                        position += len(value)
                elif message.type == aiohttp.WSMsgType.ERROR:
                    raise RuntimeError("upload WebSocket connection failed")
                elif message.type in (aiohttp.WSMsgType.CLOSED, aiohttp.WSMsgType.CLOSE):
                    break
        except asyncio.CancelledError:
            pass
        except Exception as error:
            self.error = error
            try:
                await self._socket.send_json({"type": "error", "message": str(error)})
            except Exception:
                pass
        finally:
            self._stopped = True
            self._reader[1]()
            await self._socket.close()
            if self._session is not None:
                await self._session.close()
            self._closed.set()


async def open_upload(base: str, headers: Any, source: UploadSource) -> UploadSession:
    import json
    metadata, reader = _metadata(source)
    url = urlsplit(base + "/upload")
    url = urlunsplit(("wss" if url.scheme == "https" else "ws", url.netloc, url.path, url.query, url.fragment))
    protocols = []
    for name, prefix in (("x-tbr-handshake", "thumbrella.handshake."), ("authorization", "thumbrella.authorization.")):
        value = headers.get(name)
        if value:
            if name == "authorization" and value.lower().startswith("bearer "):
                value = value[7:]
            encoded = base64.urlsafe_b64encode(value.encode()).decode().rstrip("=")
            protocols.append(prefix + encoded)
    session = aiohttp.ClientSession(headers=dict(headers))
    socket = None
    try:
        socket = await session.ws_connect(url, protocols=protocols, autoping=True)
        await socket.send_json({"type": "start", **metadata})
        async def wait_ready() -> Any:
            async for message in socket:
                if message.type != aiohttp.WSMsgType.TEXT:
                    continue
                data = json.loads(message.data)
                if data.get("type") == "error":
                    raise RuntimeError(data.get("message") or "upload server error")
                if data.get("type") == "ready":
                    ready = UploadSession(socket, reader, data["url"], data["ttl"])
                    ready._session = session
                    return ready
            raise RuntimeError("upload WebSocket closed before ready")
        return await asyncio.wait_for(wait_ready(), 5)
    except BaseException:
        reader[1]()
        if socket is not None:
            await socket.close()
        await session.close()
        raise


class SyncRunner:
    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)
        self.thread.start()

    def run(self, coroutine: Any) -> Any:
        return asyncio.run_coroutine_threadsafe(coroutine, self.loop).result()


_runner: SyncRunner | None = None
_runner_lock = threading.Lock()


def sync_run(coroutine: Any) -> Any:
    global _runner
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        pass
    else:
        raise RuntimeError("use async upload methods from a running event loop")
    with _runner_lock:
        if _runner is None:
            _runner = SyncRunner()
        runner = _runner
    return runner.run(coroutine)
