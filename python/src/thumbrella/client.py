"""Thumbrella HTTP client."""

from __future__ import annotations

import importlib.metadata
import asyncio
from urllib.parse import urljoin
from typing import Any, AsyncIterator, Mapping, Sequence, Union

import requests

from .cache import (
    Cache,
    MemoryCache,
    cache_identity,
    media_from_caches,
    put_all_caches,
    remove_from_caches,
)
from .constants import DEFAULT_BASE, HTTP_TIMEOUT, Source, Status, BATCH_MAX_ITEMS, UNCACHED
from .result import Result, EncodedJpeg
from .errors import ConnectionError, TimeoutError, VerifyError, ThumbError
from .http import parse_connect, requests_json, aio_ndjson
from .upload import UploadSession, UploadSource, as_source, open_upload, sync_run

#: A thumbnail request value: a plain URL string, or a mapping with ``url`` and
#: an optional ``key`` and ``cache``.  ``cache`` is forwarded to the server
#: unchanged; pass :data:`thumbrella.UNCACHED` to bypass caching.  Any
#: additional mapping entries are forwarded to the server as-is, so future
#: per-request options need no client change.  Both forms are accepted
#: everywhere requests are taken.
ThumbRequest = Union[str, Mapping[str, Any], UploadSource]


class Client:
    """Thumbrella API client.

    A centralized configuration for a Thumbrella server and client side caches.
    The connection is described by a "connect string". By default this uses the
    ``$TBR_CONNECT`` environment variable.

    Most thumbnails will be handled in batches with the ``batch()`` or
    ``stream()`` methods. These will return (or iterate) a set of ``Result``
    objects. Which can individually succeed, fail, or reuse cached contents. All
    result objects will have a placeholder or failure image, even if one could
    not be rendered.

    The ``stream()`` is asynchronous and uses `aiohttp`.

    Creating the client makes no immediate connection to the server. When a
    connection is misconfigured calls will still provide ``Result`` objects with
    incomplete results.  Use the ``verify()`` to ensure the configuration is
    good, which will raise exceptions if there any server side or client side
    issues.

    A collection of caches can be passed to the client. These are integrated
    with each of the lookup methods to improve performance. By default the
    client will use a single ``MemoryCache`` with the default settings. A client
    client can also be created with no caching by explicitly passing an empty sequence
    for the ``caches`` argument.

    This exposes a ``session`` attribute. This a ``requests.Session` object that
    can be used to customize the http calls being made. Add custom proxies,
    cookies, tls certificates, and more. The Thumbrella connection string is
    usually responsible for defining additional http headers. But more extensive
    customization can be done on an created client.
    
    Args:
        connect: Optional connection string that overrides ``$TBR_CONNECT``.
        caches: One or more :class:`Cache` backends. ``None`` (the
            default) creates a :class:`MemoryCache` with 256 entries.
            Pass an empty sequence to disable caching.

    """

    def __init__(
        self,
        connect: str | None = None,
        *,
        caches: Sequence[Cache] | None = None,
    ) -> None:
        self.session: requests.Session = requests.Session()
        self._asession: Any = None  # lazy aiohttp.ClientSession
        connect_info = parse_connect(connect, self.session)
        self.base_url = connect_info.base_url
        self.connect = connect_info.connect
        self.host_name = connect_info.host
        self._connect_source = connect_info.source
        self.session.headers["User-Agent"] = _client_user_agent()

        if caches is None:
            self.caches: tuple[Cache, ...] = (MemoryCache(), )
        else:
            self.caches = tuple(caches)

    def __repr__(self) -> str:
        return f"<thumbrella.Client {self.base_url!r}>"

    def __eq__(self, other: object) -> bool:
        return self is other

    def __ne__(self, other: object) -> bool:
        return not self == other

    def __hash__(self) -> int:
        return object.__hash__(self)

    def verify(self) -> Client:
        """Check configuration and server connectivity.

        Check that the server is operational and the configuration string
        is valid. If the connection string defines tokens or custom http
        headers those will also be validated.

        On success this returns itself, to allow method chaining for 
        simplistic use cases.

        An empty or whitespace-only connect string raises without a request.

        Usage:
            url = "http://demo.thumbrella.dev/cat.jpeg"
            tbr = thumbrella.Client()
            tbr.verify().thumb(url)

        Raises:
            VerifyError: if the server is unreachable or misconfigured.
        """
        if not self.connect.strip():
            raise VerifyError("Connection string is empty")
        try:
            data = requests_json(
                self.session, self.host_name, self.base_url, "GET", "/check",
            )
        except (ConnectionError, TimeoutError) as exc:
            raise VerifyError(
                "connect server not responding"
            ) from exc
        except ValueError:
            # Non-JSON response, the server at the other end isn't thumbrella.
            raise VerifyError("connect is not a thumbrella server") from None
        except requests.RequestException as exc:
            raise VerifyError(
                f"connect server not responding ({exc})"
            ) from exc

        if "thumbrella" not in data:
            raise VerifyError("connect is not a thumbrella server")
        if data.get("status") != "ok":
            raise VerifyError(f"connect unexpected response: {data}")
        if data.get("token") is False:
            if "Authorization" in self.session.headers:
                raise VerifyError("Thumbrella connect token is invalid")
            raise VerifyError(self._missing_token_message())
        return self

    def _missing_token_message(self) -> str:
        """Explain why a token is missing, based on where the connect string
        came from. This points at the actual problem and how to fix it,
        instead of a bare "requires a token" message."""
        if self._connect_source == "default":
            return (
                "Connection string $TBR_CONNECT is not defined "
                "(set to server URL or Thumbrella Cloud token)"
            )
        if self._connect_source == "env":
            return (
                "Connection string $TBR_CONNECT does not include a token "
                "(Thumbrella Cloud requires one)"
            )
        return (
            "Connect string does not include a token "
            "(Thumbrella Cloud requires one)"
        )

    def thumb(self, url: ThumbRequest) -> Result:
        """Get a single url result and fail if unsuccessful.

        This is a shortcut to regular `batch()` for simple use cases. If
        there is any problem generating a thumbnail this will result in an
        exception, instead of a placeholder `Result`.
        
        Individual results can get the same effect by using `Result.verify`.

        This call waits for the result to complete before returning. It is
        synchronous and blocking.

        See the https://thumbrella.dev/docs/api/batch.html server documentation
        on the batch call for more details on how the server processes these
        results.

        Usage:
            url = "http://demo.thumbrella.dev/cat.jpeg"
            tbr = thumbrella.Client()
            tbr.thumb(url)

            tbr.batch([url])[0].verify()  # equivalent batch call

        Raises:
            ThumbError: if the server returned an error for this URL.
        """
        return self.batch((url, ))[0].verify()

    def upload(self, source: Any, **options: Any) -> UploadSession:
        """Open a local upload session; use async_upload in an async event loop."""
        return sync_run(self.async_upload(source, **options))

    async def async_upload(self, source: Any, **options: Any) -> UploadSession:
        """Open a local upload and return its URL and live session."""
        parsed = as_source(source)
        if options:
            values = {**parsed.__dict__, **options}
            values.pop("source")
            parsed = UploadSource(parsed.source, **values)
        return await open_upload(self.base_url, self.session.headers, parsed)

    def batch(self, urls: Sequence[ThumbRequest]) -> list[Result]:
        """Generate multiple thumbnail results.

        Generate a list of ``Result`` objects for the given urls. The returned
        results are provided in the same order as the input urls.

        This call waits for all results to complete before returning. It is
        synchronous and blocking. For incremental results, see the `stream()`
        method.

        This call won't raise exceptions. On errors, results will be marked
        with a failure status, but will still contain placeholder thumbnails.
        
        See the https://thumbrella.dev/docs/api/batch.html server documentation
        on the batch call for more details on how the server processes these
        results.

        Usage:
            urls = ["http://demo.thumbrella.dev/cat.jpeg", "http://demo.thumbrella.dev/dog.png"]
            tbr = thumbrella.Client()
            results = tbr.batch(urls)
            print([f"{r.status} {r.url}" for r in results])
        """
        if any(isinstance(u, UploadSource) or isinstance(u, Mapping) and "upload" in u for u in urls):
            return sync_run(self._upload_batch_sync(urls))
        done, stale = _preflight_urls(urls, self.caches)

        if stale:
            # Split into server-sized chunks.
            for i in range(0, len(stale), BATCH_MAX_ITEMS):
                chunk = stale[i:i + BATCH_MAX_ITEMS]
                uncached = _uncached_identities(chunk)
                try:
                    body = requests_json(
                        self.session, self.host_name, self.base_url, "POST", "/batch",
                        json={"items": chunk},
                    )
                except (ConnectionError, TimeoutError) as exc:
                    return _fail_all(done, stale, urls, str(exc))

                items = body.get("items")
                if not isinstance(items, list):
                    return _fail_all(done, stale, urls, "unexpected server response")

                for item in items:
                    cache_enabled = (
                        _data_identity(item) not in uncached
                        and str(item.get("url") or "") not in uncached
                    )
                    result = _result_from_server(
                        item, caches=self.caches, server_key=self.base_url,
                        request_url=self.base_url + "/batch",
                        cache_enabled=cache_enabled,
                    )
                    _store_result(done, result)

        return _ordered_results(done, urls)

    async def stream(self, urls: Sequence[ThumbRequest]) -> AsyncIterator[Result]:
        """Stream multiple thumbnail results as they complete.

        This efficiently provides thumbnail results as they become available.
        Media that requires longer rendering can receive intermediate updates
        and placeholders as they are processed.

        This async method uses ``aiohttp`` for the HTTP transport.

        Every url will receive one result in the iterator, on success or failure.
        Some media also receives intermediate results as the thumbnail is
        processed. That can be determined with `Result.status` being
        `thumbrella.Status.INTERMEDIATE`.

        Python asynchronous code should often use a context to help control
        lifetime of resources and processing with the ``async with`` or
        ``async for`` operators.

        The ``session`` attribute used to customize the http operations is
        not used natively by aiohttp. The major information is translated
        to ``aiohttp`` but not all features are expected to work.

        See the https://thumbrella.dev/docs/api/batch.html server documentation
        on the batch call for more details on how the server processes these
        results.

        Usage:
            urls = ["http://demo.thumbrella.dev/cat.jpeg", "http://demo.thumbrella.dev/dog.png"]
            tbr = thumbrella.Client()
            async for result in tbr.stream(urls):
                print([f"{r.status} {r.url}" for r in results])
        """
        if any(isinstance(u, UploadSource) or isinstance(u, Mapping) and "upload" in u for u in urls):
            async for result in self._upload_stream(urls):
                yield result
            return
        done, stale = _preflight_urls(urls, self.caches)
        for url, _key, identity in (_resolve_request(u) for u in urls):
            result = done.get(identity) or done.get(url)
            if result is not None:
                yield result
        if not stale:
            return

        try:
            import aiohttp
        except ImportError:
            raise ThumbError("The `stream` method requires aiohttp which cannot be imported")

        if self._asession is None:
            timeout = aiohttp.ClientTimeout(total=HTTP_TIMEOUT)
            headers = dict(self.session.headers)
            headers.setdefault("User-Agent", _client_user_agent())
            self._asession = aiohttp.ClientSession(
                timeout=timeout,
                headers=headers,
            )

        # Split into server-sized chunks.
        for i in range(0, len(stale), BATCH_MAX_ITEMS):
            chunk = stale[i:i + BATCH_MAX_ITEMS]
            uncached = _uncached_identities(chunk)
            pending: dict[str, tuple[str, str | None]] = {}
            for item in chunk:
                item_url = str(item.get("url", ""))
                item_key = item.get("key")
                pending[cache_identity(item_url, item_key)] = (item_url, item_key)
            msg = ""
            try:
                async for result_data in aio_ndjson(
                    self._asession, self.host_name, self.base_url, "/batch",
                    json={"items": chunk}, headers={"Accept": "application/x-ndjson"},
                ):
                    item_url = result_data.get("url", "")
                    if not item_url or "status" not in result_data:
                        continue
                    if result_data.get("status") != Status.INTERMEDIATE:
                        _settle_pending(pending, result_data)
                    cache_enabled = (
                        _data_identity(result_data) not in uncached
                        and str(result_data.get("url") or "") not in uncached
                    )
                    result = _result_from_server(
                        result_data, caches=self.caches, server_key=self.base_url,
                        request_url=self.base_url + "/batch",
                        cache_enabled=cache_enabled,
                    )
                    yield result
            except Exception as exc:
                msg = str(exc) or type(exc).__name__

            for identity, (item_url, _item_key) in pending.items():
                yield Result.client_fail(item_url, msg or "stream connection lost", identity)

    async def _upload_batch(self, urls: Sequence[ThumbRequest]) -> list[Result]:
        mapping: dict[str, int] = {}
        results = [result async for result in self._upload_stream(urls, mapping) if result.status != Status.INTERMEDIATE]
        ordered: dict[int, Result] = {}
        for result in results:
            index = mapping.get(result.url)
            if index is None:
                index = mapping.get(result.key)
            if index is not None:
                ordered[index] = result
        return [ordered[index] for index in range(len(urls)) if index in ordered]

    async def _upload_batch_sync(self, urls: Sequence[ThumbRequest]) -> list[Result]:
        try:
            return await self._upload_batch(urls)
        finally:
            await self.close()

    async def _upload_stream(self, urls: Sequence[ThumbRequest], mapping: dict[str, int] | None = None) -> AsyncIterator[Result]:
        prepared = []
        sessions = []
        try:
            for index, item in enumerate(urls):
                if isinstance(item, UploadSource):
                    source = item
                    request = {"upload": item}
                elif isinstance(item, Mapping) and "upload" in item:
                    source = as_source(item["upload"])
                    request = dict(item)
                else:
                    if mapping is not None:
                        mapping[_resolve_request(item)[2]] = index
                        mapping[_resolve_request(item)[0]] = index
                    prepared.append((item, item))
                    continue
                key = request.get("key") or source.key
                cache = request.get("cache") or source.cache
                if mapping is not None:
                    if key: mapping[key] = index
                    mapping[source.label] = index
                if key and not _is_uncached(cache):
                    media = media_from_caches(self.caches, "", key)
                    if media is not None and media.is_fresh():
                        yield Result({"key": key, "url": source.label, "status": Status.SUCCESS, "source": Source.CACHE}, media=media)
                        continue
                    if cache is None and media is not None:
                        cache = media.cache
                try:
                    session = await self.async_upload(source)
                except Exception as error:
                    yield Result.client_fail(source.label, str(error), key)
                    continue
                sessions.append(session)
                if mapping is not None:
                    mapping[session.url] = index
                wire = {k: v for k, v in request.items() if k != "upload"}
                wire["url"] = session.url
                if key:
                    wire["key"] = key
                if cache:
                    wire["cache"] = cache
                prepared.append((wire, session))
            for i in range(0, len(prepared), BATCH_MAX_ITEMS):
                chunk = prepared[i:i + BATCH_MAX_ITEMS]
                async for result in self.stream([wire for wire, _ in chunk]):
                    for wire, session in chunk:
                        if isinstance(session, UploadSession) and result.url == session.url and result.status != Status.INTERMEDIATE:
                            session.close()
                    yield result
        finally:
            for session in sessions:
                session.close()

    def reset_caches(self) -> None:
        """Reset all attached caches.
        
        The cache reset is intended to clear the cache contents and reset
        statistics and tracking information.
        """
        for cache in self.caches:
            cache.reset()

    async def close(self) -> None:
        """Close asyncronous sessions.

        The asyncronous workers of the `stream()` call are cleaned up with
        this async method if needed.

        It is safe to call this method multiple times.
        """
        if self._asession is not None:
            await self._asession.close()
            self._asession = None

    async def __aenter__(self) -> Client:
        return self

    async def __aexit__(self, *_: Any) -> None:
        await self.close()


def _major_minor(version: str) -> str:
    """Reduce a full version string to its major.minor components."""
    parts = version.split(".")
    return ".".join(parts[:2]) if len(parts) >= 2 else version


def _client_user_agent() -> str:
    """Build a User-Agent string from the installed package version."""
    try:
        ver = importlib.metadata.version("thumbrella-client")
    except Exception:
        ver = "dev"
    return f"thumbrella-python/{_major_minor(ver)}"


# Per-server placeholder thumbnail cache, permanent, keyed by connect string.
_PLACEHOLDER_CACHE: dict[str, dict[str, EncodedJpeg]] = {}


def _resolve_request(request: ThumbRequest) -> tuple[str, str | None, str]:
    """Flatten a request value into ``(url, key, identity)``."""
    if isinstance(request, str):
        url = request
        key = None
    else:
        url = str(request.get("url") or "")
        raw_key = request.get("key")
        key = raw_key.strip() if isinstance(raw_key, str) and raw_key.strip() else None
    return url, key, cache_identity(url, key)


def _request_cache(request: ThumbRequest) -> str | None:
    """The caller-supplied ``cache`` value, if any (passed through unaltered)."""
    if isinstance(request, str):
        return None
    value = request.get("cache")
    return value if isinstance(value, str) else None


def _is_uncached(cache: str | None) -> bool:
    """True when *cache* is the ``uncached`` sentinel."""
    return cache is not None and cache.strip().lower() == UNCACHED


def _uncached_identities(items: Sequence[Mapping[str, Any]]) -> set[str]:
    """Identities and URLs of wire items that requested ``uncached``."""
    out: set[str] = set()
    for item in items:
        if not _is_uncached(item.get("cache") if isinstance(item.get("cache"), str) else None):
            continue
        url = str(item.get("url") or "")
        key = item.get("key")
        out.add(cache_identity(url, key if isinstance(key, str) else None))
        out.add(url)
    return out


def _wire_item(request: ThumbRequest, cache: str | None = None) -> dict[str, Any]:
    """Build the server request item, preserving forward-compatible fields."""
    if isinstance(request, str):
        item: dict[str, Any] = {"url": request}
    else:
        item = dict(request)
        item["url"] = str(item.get("url") or "")
        raw_key = item.get("key")
        key = raw_key.strip() if isinstance(raw_key, str) else ""
        if key:
            item["key"] = key
        else:
            item.pop("key", None)
    if cache is not None:
        item["cache"] = cache
    return item


def _result_identity(result: Result) -> str:
    """Effective identity of a result, tolerating older servers without key."""
    return result.key or result.url


def _data_identity(data: Mapping[str, Any]) -> str:
    """Effective identity of a raw server result, tolerating older servers."""
    return str(data.get("key") or data.get("url") or "")


def _store_result(done: dict[str, Result], result: Result) -> None:
    """Index a result by identity, with the echoed URL as legacy fallback."""
    done[_result_identity(result)] = result
    done[result.url] = result


def _settle_pending(
    pending: dict[str, tuple[str, str | None]],
    data: Mapping[str, Any],
) -> None:
    """Remove a completed request from the pending map."""
    identity = _data_identity(data)
    if identity in pending:
        del pending[identity]
        return
    # Older servers omit ``key``; fall back to the echoed URL.
    item_url = data.get("url")
    for pending_identity, (url, _key) in pending.items():
        if url == item_url:
            del pending[pending_identity]
            return


def _result_from_server(
    item: dict[str, Any],
    *,
    caches: Sequence[Cache],
    server_key: str,
    request_url: str,
    cache_enabled: bool = True,
) -> Result:
    """Build a :class:`Result` from a server response item, with identity sharing.

    - ``not_modified`` responses reuse cached :class:`Media` (same instance).
    - Placeholder thumbnails share :class:`EncodedJpeg` blobs across results.
    - Normal results construct fresh objects.
    - Intermediate frames are not cached; terminal media is stored in all
      *caches* under the request's effective cache identity.
    """
    url = item.get("url", "")
    key = item.get("key") or None
    source = item.get("source")
    placeholder = item.get("placeholder")

    cached_media = (
        media_from_caches(caches, url, key) if cache_enabled and source == Source.NOT_MODIFIED else None
    )
    if source == Source.NOT_MODIFIED:
        result = Result(item, media=cached_media) if cached_media is not None else Result(item)
    elif placeholder:
        thumb_b64 = item.get("media", {}).get("thumbnail", "")
        thumb = _placeholder_thumb(server_key, placeholder, thumb_b64)
        result = Result(item, thumbnail=thumb)
    else:
        result = Result(item)

    if result.pin is not None:
        result.pin = urljoin(request_url, result.pin)

    if source == Source.NOT_MODIFIED:
        if cache_enabled and cached_media is not None:
            server_media = item.get("media")
            renewed_cache = server_media.get("cache") if isinstance(server_media, dict) else None
            if isinstance(renewed_cache, str):
                cached_media.cache = renewed_cache
            if renewed_cache == "":
                remove_from_caches(caches, result.url, key)
            else:
                put_all_caches(caches, result.url, cached_media, key)
    elif cache_enabled and result.status != Status.INTERMEDIATE:
        # Intermediates are progress frames, not answers. Caching one would
        # let a placeholder replace a final result.
        put_all_caches(caches, result.url, result.media, key)
    return result


def _placeholder_thumb(server_key: str, placeholder: str, b64: str) -> EncodedJpeg:
    """Get or create a shared EncodedJpeg for a placeholder icon."""
    pool = _PLACEHOLDER_CACHE.setdefault(server_key, {})
    shared = pool.get(placeholder)
    if shared is not None:
        return shared
    blob = EncodedJpeg(b64=b64)
    pool[placeholder] = blob
    return blob


def _fail_all(
    done: dict[str, Result],
    items: Sequence[dict[str, Any]],
    requests: Sequence[ThumbRequest],
    message: str,
) -> list[Result]:
    """Mark *items* as failed and return ordered Results for *requests*."""
    for item in items:
        url, key, identity = _resolve_request(item)
        _store_result(done, Result.client_fail(url, message, identity))
    return _ordered_results(done, requests)


def _ordered_results(
    done: dict[str, Result],
    requests: Sequence[ThumbRequest],
) -> list[Result]:
    """Return Results in *requests* order, filling gaps with client-fail Results."""
    results: list[Result] = []
    for url, _key, identity in (_resolve_request(request) for request in requests):
        result = done.get(identity) or done.get(url)
        if result is None:
            result = Result.client_fail(url, "internal error: no result", identity)
        results.append(result)
    return results


def _preflight_urls(
    requests: Sequence[ThumbRequest],
    caches: Sequence[Cache],
) -> tuple[dict[str, Result], list[dict[str, Any]]]:
    """Check caches and validate URLs.

    Returns ``(done, stale)`` where *done* maps cache identity → Result for
    items resolved without a server call, and *stale* is a list of
    ``{"url": ..., "key"?: ..., "cache"?: ...}`` dicts for the server.
    """
    done: dict[str, Result] = {}
    stale: list[dict[str, Any]] = []

    for request in requests:
        url, key, identity = _resolve_request(request)
        # Basic URL validation, must have a scheme.
        if not url or "://" not in url:
            _store_result(done, Result.client_fail(url, "invalid URL", identity))
            continue

        caller_cache = _request_cache(request)
        # "uncached" opts out of the client cache entirely; still send it.
        if _is_uncached(caller_cache):
            stale.append(_wire_item(request))
            continue

        media = media_from_caches(caches, url, key)
        if media is not None and media.is_fresh():
            data = {
                "key": identity,
                "url": url,
                "status": Status.SUCCESS,
                "source": Source.CLIENT,
            }
            done[identity] = Result(data, media=media)
            done[url] = done[identity]
            continue

        # Stale, build the server request.  A caller-supplied cache token wins
        # over the token from cached media; otherwise include the cached token
        # so the server can revalidate conditionally.
        override = (
            None if caller_cache is not None
            else (media.cache if media is not None and media.cache else None)
        )
        stale.append(_wire_item(request, override))

    return done, stale
