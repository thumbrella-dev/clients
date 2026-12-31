"""Thumbrella - fast thumbnails for online media.

Thumbrella is an online thumbnailing service. It is easy to self host or run
self hosted servers or use Thumbrella Cloud. Learn more at
https://thumbrella.dev

This Python client makes it simple and efficient to access the thumbnailer.
There are several main classes that manage the process. 

- `Client` is the main configuration and interface to accessing a server. It
  provides methods like `batch` and `stream` to generate a collection of `Result
  objects.
- Each `Result` contains a small collection of attributes about the thumbnail,
  the most important is the `media` attribute, which contains details about the
  origin file and the binary encoded jpeg data.
- There are also a set of `Cache` objects which make it easy to persist caching
  to systems like SQLite.

Usage:
    import thumbrella

    tbr = thumbrella.Client()
    result = tbr.thumb("https://example.com/photo.jpg")
    result.media.thumbnail.bytes  # JPEG encoded binary data

The Thumbrella server and a collection of client libraries and tools are all
released under the Apache 2 license. Visit https://thumbrella.dev/docs/ for more
information.

The server generates thumbnails for a variety of media; images, video, vector,
documents, 3d geometry, and more. This client makes it straightforward to use
advanced server features; advanced caching, partial file reads, streaming
asynchronous batch results, fallbacks, rate control, and more.

The `Client.stream()` method provides asynchronous and efficient results.
The async HTTP and upload transport uses ``aiohttp``.

"""

from .client import Client, ThumbRequest
from .result import EncodedJpeg, Media, Result
from .cache import Cache, MemoryCache
from .constants import Source, Status, FileKind, UNCACHED
from .errors import ThumbError, ConnectionError, TimeoutError, VerifyError, ServerError
from .upload import UploadReader, UploadSession, UploadSource

__all__ = [
    "Client",
    "ThumbRequest",
    "Media",
    "EncodedJpeg",
    "Result",
    "Cache",
    "MemoryCache",
    "Source",
    "Status",
    "FileKind",
    "UNCACHED",
    "ThumbError",
    "ConnectionError",
    "TimeoutError",
    "VerifyError",
    "ServerError",
    "UploadReader",
    "UploadSession",
    "UploadSource",
]
