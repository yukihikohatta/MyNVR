"""HTTP gateway, the replacement for nginx in the container image.

It serves the web UI, checks requests with MyNVR's /auth endpoint, proxies
the API, the websockets and go2rtc, serves media files and serves recordings
as HLS. The locations, the headers and the caching follow the nginx config in
docker/main/rootfs/usr/local/nginx, including the unauthenticated internal
port and the authenticated, optionally TLS, external port.
"""

import asyncio
import gzip
import html
import io
import json
import logging
import os
import re
import signal
import socket
import ssl
import stat
import sys
import threading
import time
from collections import OrderedDict
from collections.abc import AsyncIterator, Callable
from dataclasses import dataclass, field
from email.utils import formatdate
from http import HTTPStatus
from urllib.parse import quote, unquote

import aiohttp
from aiohttp import web
from aiohttp.abc import AbstractAccessLogger, AbstractStreamWriter
from multidict import CIMultiDict

from frigate.const import BASE_DIR
from frigate_win import tls
from frigate_win.files import open_shared, safe_join
from frigate_win.settings import GatewaySettings, Listener, read_gateway_settings
from frigate_win.vod import VodError, VodServer

logger = logging.getLogger(__name__)

API_UPSTREAM = "http://127.0.0.1:5001"
WS_UPSTREAM = "http://127.0.0.1:5002"
JSMPEG_UPSTREAM = "http://127.0.0.1:8082"
GO2RTC_UPSTREAM = "http://127.0.0.1:1984"

MAX_BODY_SIZE = 20 * 1024 * 1024
FILE_CHUNK_SIZE = 256 * 1024
CERT_CHECK_SECONDS = 60
# web UI files after the BASE_PATH substitutions
WEB_CACHE_BYTES = 128 * 1024 * 1024

# the statuses nginx applies add_header and expires to
SUCCESS_STATUSES = frozenset({200, 201, 204, 206, 301, 302, 303, 304, 307, 308})

HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "trailers",
        "transfer-encoding",
        "upgrade",
    }
)
# upstream response headers the gateway sets itself
RESPONSE_SKIP_HEADERS = HOP_BY_HOP_HEADERS | {"date", "server", "content-length"}

# headers copied to the auth request, from proxy_trusted_headers.conf
TRUSTED_PROXY_HEADERS = (
    "X-Proxy-Secret",
    "Remote-User",
    "Remote-Groups",
    "Remote-Email",
    "Remote-Name",
    "X-Forwarded-User",
    "X-Forwarded-Groups",
    "X-Forwarded-Email",
    "X-Forwarded-Preferred-Username",
    "X-Auth-Request-User",
    "X-Auth-Request-Groups",
    "X-Auth-Request-Email",
    "X-Auth-Request-Preferred-Username",
    "X-authentik-username",
    "X-authentik-groups",
    "X-authentik-email",
    "X-authentik-name",
    "X-authentik-uid",
)
# headers from the auth response passed to the upstream, from auth_request.conf
AUTH_RESULT_HEADERS = (
    "Remote-User",
    "Remote-Role",
    "Remote-Groups",
    "Remote-Email",
    "Remote-Name",
)
AUTH_RESULT_HEADERS_LOWER = frozenset(h.lower() for h in AUTH_RESULT_HEADERS)

MIME_TYPES = {
    ".css": "text/css",
    ".gif": "image/gif",
    ".htm": "text/html",
    ".html": "text/html",
    ".ico": "image/x-icon",
    ".jpeg": "image/jpeg",
    ".jpg": "image/jpeg",
    ".js": "application/javascript",
    ".json": "application/json",
    ".m3u8": "application/vnd.apple.mpegurl",
    ".mjs": "application/javascript",
    ".mp4": "video/mp4",
    ".otf": "font/otf",
    ".png": "image/png",
    ".svg": "image/svg+xml",
    ".ttf": "font/ttf",
    ".txt": "text/plain",
    ".wasm": "application/wasm",
    ".webm": "video/webm",
    ".webmanifest": "application/manifest+json",
    ".webp": "image/webp",
    ".woff": "font/woff",
    ".woff2": "font/woff2",
    ".xml": "text/xml",
}
DEFAULT_TYPE = "application/octet-stream"
# the types blocks of the media locations
CLIPS_TYPES = {
    ".mp4": "video/mp4",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".webp": "image/webp",
}
RECORDING_TYPES = {".mp4": "video/mp4"}
# sub_filter_types of the web UI location, text/html is always included
FILTERED_TYPES = frozenset({"text/html", "text/css", "application/javascript"})
# gzip_types of the server block, text/html is always included
GZIP_TYPES = frozenset({"text/html", "application/vnd.apple.mpegurl"})

IMAGE_LOCATION = re.compile(r"/api/.*\.(jpg|jpeg|png|webp|gif)$", re.IGNORECASE)
WEBMANIFEST_LOCATION = re.compile(r"^/.*-([A-Za-z0-9]+)\.webmanifest$")
SAFE_INGRESS_PATH = re.compile(r"^[A-Za-z0-9/_.~%-]*$")

SERVER_PREFIXES = (
    "/vod/",
    "/stream/",
    "/clips/",
    "/cache/",
    "/recordings/",
    "/exports/",
    "/ws",
    "/live/jsmpeg/",
    "/live/mse/api/ws",
    "/live/webrtc/api/ws",
    "/live/webrtc/webrtc.html",
    "/api/go2rtc/webrtc",
    "/api/",
    "/",
)
API_PREFIXES = (
    "/api/vod/",
    "/api/login",
    "/api/logout",
    "/api/auth/first_time_login",
    "/api/stats",
    "/api/version",
)
WEB_PREFIXES = ("/assets/", "/fonts/", "/locales/")


def longest_prefix(path: str, prefixes: tuple[str, ...]) -> str | None:
    best: str | None = None

    for prefix in prefixes:
        if path.startswith(prefix) and (best is None or len(prefix) > len(best)):
            best = prefix

    return best


def normalize_uri(raw_path: str) -> str | None:
    """Decode and normalize a request path like nginx does.

    Returns None when the path is invalid or ".." goes above the root.
    """
    if not raw_path.startswith("/"):
        return None

    path = unquote(raw_path, errors="replace")

    if "\x00" in path:
        return None

    segments: list[str] = []
    parts = path.split("/")

    for part in parts:
        if part in ("", "."):
            continue

        if part == "..":
            if not segments:
                return None
            segments.pop()
        else:
            segments.append(part)

    normalized = "/" + "/".join(segments)

    if segments and parts[-1] in ("", ".", ".."):
        normalized += "/"

    return normalized


def http_date(timestamp: float) -> str:
    return formatdate(timestamp, usegmt=True)


def error_page(status: int) -> web.Response:
    try:
        reason = HTTPStatus(status).phrase
    except ValueError:
        reason = "Error"

    body = (
        f"<html>\r\n<head><title>{status} {reason}</title></head>\r\n<body>\r\n"
        f"<center><h1>{status} {reason}</h1></center>\r\n<hr><center>frigate</center>\r\n"
        "</body>\r\n</html>\r\n"
    )
    return web.Response(status=status, text=body, content_type="text/html")


def accepts_gzip(request: web.BaseRequest) -> bool:
    for coding in request.headers.get("Accept-Encoding", "").split(","):
        name, _, params = coding.strip().partition(";")

        if name.strip().lower() == "gzip":
            return params.replace(" ", "").lower() not in ("q=0", "q=0.0", "q=0.00")

    return False


def location_header(value: str, scheme: str) -> str:
    """proxy_redirect http:// $scheme://"""
    if value.startswith("http://"):
        return f"{scheme}://{value[len('http://') :]}"
    return value


@dataclass
class Context:
    """What nginx would have in variables for a request."""

    listener: Listener
    scheme: str
    server_port: int
    raw_uri: str  # $request_uri, after the base path
    path: str  # $uri, decoded and normalized
    query: str  # $args
    ingress: str  # $http_x_ingress_path
    from_base_path: bool = False
    access_log: bool = True
    upstream_time: float | None = None
    body_bytes: int | None = None


@dataclass
class AuthResult:
    headers: dict[str, str]
    set_cookies: list[str] = field(default_factory=list)
    location: str | None = None

    @property
    def scope(self) -> str:
        return "|".join(
            self.headers.get(h, "")
            for h in ("Remote-Role", "Remote-Groups", "Remote-User")
        )

    def apply(self, response: web.StreamResponse) -> None:
        """add_header Set-Cookie and Location from auth_request.conf"""
        if response.status not in SUCCESS_STATUSES:
            return

        for cookie in self.set_cookies:
            response.headers.add("Set-Cookie", cookie)

        if self.location:
            response.headers.add("Location", self.location)


@dataclass
class CachedResponse:
    status: int
    headers: list[tuple[str, str]]
    body: bytes
    expires: float
    last_used: float


class ApiCache:
    """The proxy cache of the /api/ location: JSON responses for 5 seconds."""

    VALID_SECONDS = 5
    INACTIVE_SECONDS = 60
    MAX_BYTES = 10 * 1024 * 1024
    MAX_ENTRY_BYTES = 1024 * 1024
    LOCK_TIMEOUT = 5

    def __init__(self) -> None:
        self._entries: OrderedDict[str, CachedResponse] = OrderedDict()
        self._locks: dict[str, asyncio.Lock] = {}
        self._size = 0

    def get(self, key: str) -> CachedResponse | None:
        now = time.monotonic()
        self._evict(now)
        entry = self._entries.get(key)

        if entry is not None:
            entry.last_used = now
            self._entries.move_to_end(key)

        return entry

    def lock(self, key: str) -> asyncio.Lock:
        lock = self._locks.get(key)

        if lock is None:
            lock = self._locks[key] = asyncio.Lock()

        return lock

    def release(self, lock: asyncio.Lock) -> None:
        lock.release()

    def put(self, key: str, entry: CachedResponse) -> None:
        old = self._entries.pop(key, None)

        if old is not None:
            self._size -= len(old.body)

        self._entries[key] = entry
        self._size += len(entry.body)
        self._evict(time.monotonic())

    def _evict(self, now: float) -> None:
        if len(self._locks) > 1024:
            self._locks = {k: v for k, v in self._locks.items() if v.locked()}

        while self._entries:
            key, entry = next(iter(self._entries.items()))

            if (
                self._size <= self.MAX_BYTES
                and now - entry.last_used < self.INACTIVE_SECONDS
            ):
                break

            del self._entries[key]
            self._size -= len(entry.body)

    @classmethod
    def ttl(cls, response: aiohttp.ClientResponse) -> int:
        """How long nginx would cache a response, 0 when it would not."""
        if response.status != 200:
            return 0

        # map $sent_http_content_type $should_not_cache
        # map strings match without case
        if response.headers.get("Content-Type", "").lower() != "application/json":
            return 0

        if "Set-Cookie" in response.headers:
            return 0

        if response.headers.get("Vary", "").strip() == "*":
            return 0

        cache_control = response.headers.get("Cache-Control", "").lower()

        if any(d in cache_control for d in ("no-cache", "no-store", "private")):
            return 0

        match = re.search(r"max-age=(\d+)", cache_control)

        if match:
            return int(match.group(1))

        return cls.VALID_SECONDS


class AccessLogger(AbstractAccessLogger):
    """Writes the access log in the log_format of the container's nginx."""

    def log(
        self, request: web.BaseRequest, response: web.StreamResponse, time: float
    ) -> None:
        ctx: Context | None = request.get("ctx")

        if ctx is not None and not ctx.access_log:
            return

        def value(text: str | None) -> str:
            return text if text else "-"

        upstream = (
            f"{ctx.upstream_time:.3f}"
            if ctx is not None and ctx.upstream_time is not None
            else "-"
        )
        line = (
            f"{value(request.remote)} - - [{_time_local()}] "
            f'"{request.method} {request.raw_path} HTTP/{request.version.major}.{request.version.minor}" '
            f"{response.status} {_body_bytes_sent(request, response, ctx)} "
            f'"{value(request.headers.get("Referer"))}" '
            f'"{value(request.headers.get("User-Agent"))}" '
            f'"{value(request.headers.get("X-Forwarded-For"))}" '
            f'request_time="{time:.3f}" upstream_response_time="{upstream}"'
        )
        print(line, flush=True)

    @property
    def enabled(self) -> bool:
        return True


def _body_bytes_sent(
    request: web.BaseRequest, response: web.StreamResponse, ctx: Context | None
) -> int:
    if ctx is not None and ctx.body_bytes is not None:
        return ctx.body_bytes

    if (
        request.method == "HEAD"
        or response.status < 200
        or response.status in (204, 304)
    ):
        return 0

    return response.content_length or 0


def _time_local() -> str:
    return time.strftime("%d/%b/%Y:%H:%M:%S %z")


def log_error(message: str, request: web.BaseRequest | None = None) -> None:
    """Write an error in the format of the nginx error log the web UI parses."""
    details = ""

    if request is not None:
        details = (
            f", client: {request.remote}, server: , "
            f'request: "{request.method} {request.raw_path} HTTP/{request.version.major}.{request.version.minor}", '
            f'host: "{request.headers.get("Host", "")}"'
        )

    print(
        f"{time.strftime('%Y/%m/%d %H:%M:%S')} [error] {os.getpid()}#0: {message}{details}",
        flush=True,
    )


def log_info(message: str) -> None:
    print(f"[INFO] {message}", flush=True)


class SharedFileResponse(web.StreamResponse):
    """Sends a byte range of a file opened with open_shared, so MyNVR can
    still delete the file while a client downloads it"""

    def __init__(
        self,
        file: io.BufferedReader,
        start: int,
        end: int,
        status: int,
        headers: dict[str, str],
    ) -> None:
        super().__init__(status=status, headers=headers)
        self._file = file
        self._offset = start
        self.content_length = end - start

    def __del__(self) -> None:
        # a response that was never sent, like one for a client that left
        file = getattr(self, "_file", None)

        if file is not None:
            file.close()

    async def prepare(self, request: web.BaseRequest) -> AbstractStreamWriter | None:
        if self.prepared:
            return await super().prepare(request)

        ctx: Context | None = request.get("ctx")
        sent = 0

        try:
            writer = await super().prepare(request)
            length = self.content_length or 0

            if writer is None or request.method == "HEAD" or length == 0:
                return writer

            chunk = await asyncio.to_thread(
                _read_at, self._file, self._offset, min(FILE_CHUNK_SIZE, length)
            )

            while chunk:
                await writer.write(chunk)
                sent += len(chunk)

                if sent >= length:
                    break

                chunk = await asyncio.to_thread(
                    self._file.read, min(FILE_CHUNK_SIZE, length - sent)
                )

            if sent < length:
                # the file got shorter, closing the connection tells the
                # client that the response is incomplete
                self.force_close()

            return writer
        finally:
            self._file.close()

            if ctx is not None:
                ctx.body_bytes = sent


def _read_at(file: io.BufferedReader, offset: int, size: int) -> bytes:
    file.seek(offset)
    return file.read(size)


# either end of a proxied websocket
WebSocketEnd = web.WebSocketResponse | aiohttp.ClientWebSocketResponse


class Gateway:
    def __init__(
        self, settings: GatewaySettings, ssl_context: ssl.SSLContext | None
    ) -> None:
        self.settings = settings
        self.ssl_context = ssl_context
        self.session: aiohttp.ClientSession | None = None
        self.vod = VodServer(self._fetch_mapping)
        self.api_cache = ApiCache()
        self._web_cache: OrderedDict[tuple, bytes] = OrderedDict()
        self._web_cache_size = 0
        self._web_cache_lock = threading.Lock()
        self._runners: list[web.AppRunner] = []
        self._cert_mtime = 0.0
        self._tasks: list[asyncio.Task] = []
        self._websockets: set[web.WebSocketResponse] = set()
        self._media_root = json.dumps(f"{BASE_DIR}/")

    # lifecycle

    async def start(self) -> None:
        self.session = aiohttp.ClientSession(
            connector=aiohttp.TCPConnector(limit=0, enable_cleanup_closed=True),
            cookie_jar=aiohttp.DummyCookieJar(),
            auto_decompress=False,
            trust_env=False,
            timeout=aiohttp.ClientTimeout(total=None, sock_connect=360, sock_read=360),
        )

        for listener in self.settings.listeners:
            app = web.Application(client_max_size=MAX_BODY_SIZE)
            app["listener"] = listener
            app.router.add_route("*", "/{tail:.*}", self.handle)
            # aiosignal types the signals with a TypeVarTuple that has a
            # default, which mypy 1.6 does not understand
            app.on_response_prepare.append(self._on_response_prepare)  # type: ignore[arg-type]
            app.on_shutdown.append(self._close_websockets)  # type: ignore[arg-type]
            runner = web.AppRunner(
                app,
                access_log_class=AccessLogger,
                access_log=logging.getLogger("frigate_win.access"),
                handle_signals=False,
                shutdown_timeout=5,
            )
            await runner.setup()
            self._runners.append(runner)
            context = self.ssl_context if listener.tls else None

            for host in listener.hosts:
                site = web.SockSite(
                    runner, _listen_socket(host, listener.port), ssl_context=context
                )
                await site.start()

            scheme = "https" if listener.tls else "http"
            log_info(
                f"Listening on {', '.join(f'{scheme}://{_format_host(h)}:{listener.port}' for h in listener.hosts)}"
                f"{' (internal, no authentication)' if listener.internal else ''}"
            )

        if self.ssl_context is not None:
            self._cert_mtime = tls.certificate_mtime(self.settings.cert_dir)
            self._tasks.append(asyncio.create_task(self._certsync(self.ssl_context)))

    async def stop(self) -> None:
        for task in self._tasks:
            task.cancel()

        for runner in self._runners:
            await runner.cleanup()

        if self.session is not None:
            await self.session.close()

    @property
    def _client(self) -> aiohttp.ClientSession:
        """The session for the requests to the upstreams, which start() creates."""
        if self.session is None:
            raise RuntimeError("The gateway has not started")

        return self.session

    async def _close_websockets(self, app: web.Application) -> None:
        """Tell websocket clients the server is going away.

        Open websockets would otherwise hold up the shutdown until its timeout.
        """
        for client in list(self._websockets):
            await client.close(
                code=aiohttp.WSCloseCode.GOING_AWAY, message=b"Server shutdown"
            )

    async def _certsync(self, ssl_context: ssl.SSLContext) -> None:
        """Reload the certificate when it changes, like the certsync service."""
        while True:
            await asyncio.sleep(CERT_CHECK_SECONDS)
            mtime = tls.certificate_mtime(self.settings.cert_dir)

            if mtime == self._cert_mtime:
                continue

            cert_path, key_path = tls.certificate_paths(self.settings.cert_dir)

            try:
                ssl_context.load_cert_chain(cert_path, key_path)
            except (OSError, ssl.SSLError) as e:
                log_error(f"unable to load the TLS certificate {cert_path}: {e}")
                continue

            self._cert_mtime = mtime
            log_info("Reloaded the TLS certificate")

    @staticmethod
    async def _on_response_prepare(
        request: web.Request, response: web.StreamResponse
    ) -> None:
        response.headers["Server"] = "frigate"

    # request handling

    async def handle(self, request: web.Request) -> web.StreamResponse:
        listener: Listener = request.app["listener"]
        raw_target = request.raw_path
        raw_path, _, query = raw_target.partition("?")
        path = normalize_uri(raw_path)

        if path is None:
            return error_page(400)

        ingress = request.headers.get("X-Ingress-Path", "")

        if not SAFE_INGRESS_PATH.match(ingress):
            ingress = ""

        ctx = Context(
            listener=listener,
            scheme="https" if listener.tls else "http",
            server_port=listener.port,
            raw_uri=raw_target,
            path=path,
            query=query,
            ingress=ingress.rstrip("/"),
        )
        request["ctx"] = ctx
        base = self.settings.base_path

        if base:
            if path == base:
                response = web.Response(status=302, headers={"Location": f"{base}/"})
                self._add_hsts(ctx, response)
                return response

            if path.startswith(f"{base}/"):
                # nginx passes these to its external port without the base path
                ctx.path = path[len(base) :]
                ctx.raw_uri = (
                    raw_target[len(base) :]
                    if raw_target.startswith(f"{base}/")
                    else quote(ctx.path) + (f"?{query}" if query else "")
                )
                ctx.ingress = base
                ctx.from_base_path = True
                ctx.server_port = self.settings.external_port

        try:
            return await self._route(request, ctx)
        except VodError as e:
            if e.status >= 500:
                log_error(str(e), request)
            return error_page(e.status)

    async def _route(self, request: web.Request, ctx: Context) -> web.StreamResponse:
        path = ctx.path

        # internal locations
        if path.startswith(("/auth", "/cache/")):
            return error_page(404)

        if self.settings.tls_enabled and path.startswith(
            "/.well-known/acme-challenge/"
        ):
            response = await self._serve_static(
                request,
                safe_join(
                    self.settings.acme_dir, path[len("/.well-known/acme-challenge/") :]
                ),
                lambda _: "text/plain",
            )
            self._add_hsts(ctx, response)
            return response

        prefix = longest_prefix(path, SERVER_PREFIXES)

        if prefix == "/":
            web_prefix = longest_prefix(path, WEB_PREFIXES)

            if WEBMANIFEST_LOCATION.match(path):
                return await self._serve_web(request, ctx, "webmanifest")

            if not IMAGE_LOCATION.search(path):
                return await self._serve_web(request, ctx, web_prefix or "/")

        if IMAGE_LOCATION.search(path):
            # rewrite ^/api/(.*)$ /$1 break
            upstream_path = path[len("/api") :] if path.startswith("/api/") else path
            return await self._proxy_api(
                request, ctx, upstream_path, no_store=False, cache=False
            )

        if prefix == "/api/":
            return await self._api_location(request, ctx)

        if prefix in ("/clips/", "/recordings/", "/exports/"):
            return await self._media_location(request, ctx, prefix)

        if prefix == "/vod/":
            return await self._vod_location(request, ctx)

        if prefix == "/stream/":
            auth = await self._authenticate(request, ctx)
            return auth if isinstance(auth, web.StreamResponse) else error_page(404)

        if prefix == "/ws":
            return await self._proxy_service(
                request, ctx, WS_UPSTREAM, "/" + path[len("/ws") :].lstrip("/")
            )

        if prefix == "/live/jsmpeg/":
            return await self._proxy_service(
                request, ctx, JSMPEG_UPSTREAM, "/" + path[len(prefix) :]
            )

        if prefix in ("/live/mse/api/ws", "/live/webrtc/api/ws"):
            return await self._proxy_service(
                request,
                ctx,
                GO2RTC_UPSTREAM,
                "/api/ws" + path[len(prefix) :],
                methods=("GET", "HEAD"),
                go2rtc_stream=True,
            )

        if prefix == "/live/webrtc/webrtc.html":
            return await self._proxy_service(
                request,
                ctx,
                GO2RTC_UPSTREAM,
                "/webrtc.html" + path[len(prefix) :],
                methods=("GET", "HEAD"),
            )

        if prefix == "/api/go2rtc/webrtc":
            return await self._proxy_service(
                request,
                ctx,
                GO2RTC_UPSTREAM,
                "/api/webrtc" + path[len(prefix) :],
                methods=("POST",),
                go2rtc_stream=True,
            )

        return error_page(404)

    @staticmethod
    def _add_hsts(ctx: Context, response: web.StreamResponse) -> None:
        # add_header Strict-Transport-Security "max-age=63072000" always; nginx
        # only sends it from the locations that do not set headers of their own
        if ctx.listener.tls:
            response.headers["Strict-Transport-Security"] = "max-age=63072000"

    # authentication

    async def _authenticate(
        self, request: web.Request, ctx: Context, go2rtc_stream: bool = False
    ) -> AuthResult | web.StreamResponse:
        """The auth_request subrequest to MyNVR's /auth endpoint."""
        headers = {
            "X-Original-Method": request.method,
            "X-Original-URL": ctx.raw_uri,
            "X-Server-Port": str(ctx.server_port),
            "X-CSRF-TOKEN": "1",
        }

        if go2rtc_stream:
            headers["X-Go2rtc-Stream-Proxy"] = "1"

        for name in ("Authorization", "Cookie", *TRUSTED_PROXY_HEADERS):
            values: list[str] = request.headers.getall(name, [])

            if values:
                headers[name] = ("; " if name == "Cookie" else ", ").join(values)

        try:
            async with self._client.get(
                f"{API_UPSTREAM}/auth",
                headers=headers,
                timeout=aiohttp.ClientTimeout(
                    total=None, sock_connect=240, sock_read=240
                ),
            ) as response:
                await response.read()
                status = response.status
                response_headers = response.headers
        except (TimeoutError, aiohttp.ClientError) as e:
            log_error(f"auth request failed: {e} while sending to client", request)
            return error_page(500)

        if 200 <= status < 300:
            return AuthResult(
                headers={h: response_headers.get(h, "") for h in AUTH_RESULT_HEADERS},
                set_cookies=response_headers.getall("Set-Cookie", []),
                location=response_headers.get("Location"),
            )

        if status in (401, 403):
            return error_page(status)

        log_error(
            f"auth request unexpected status: {status} while sending to client", request
        )
        return error_page(500)

    # proxying

    def _upstream_headers(
        self,
        request: web.Request,
        ctx: Context,
        auth: AuthResult | None,
        websocket: bool = False,
    ) -> CIMultiDict:
        """Client headers with the changes of proxy.conf and auth_request.conf."""
        connection = {
            token.strip().lower()
            for token in request.headers.get("Connection", "").split(",")
        }
        headers: CIMultiDict[str] = CIMultiDict()

        for name, value in request.headers.items():
            lower = name.lower()

            if lower in HOP_BY_HOP_HEADERS or lower in connection or lower == "host":
                continue

            if websocket and lower.startswith("sec-websocket-"):
                continue

            if auth is not None and lower in AUTH_RESULT_HEADERS_LOWER:
                continue

            headers.add(name, value)

        host = request.headers.get("Host", "")
        remote = request.remote or ""
        headers["Host"] = _strip_port(host).lower() or "localhost"
        headers["X-Original-URL"] = ctx.raw_uri
        headers["X-Forwarded-Proto"] = ctx.scheme

        if host:
            headers["X-Forwarded-Host"] = host
        else:
            headers.popall("X-Forwarded-Host", None)

        headers["X-Forwarded-URI"] = ctx.raw_uri
        headers["X-Forwarded-Ssl"] = "on"
        forwarded_for = ", ".join(request.headers.getall("X-Forwarded-For", []))
        headers["X-Forwarded-For"] = (
            f"{forwarded_for}, {remote}" if forwarded_for else remote
        )
        headers["X-Real-IP"] = remote

        if ctx.from_base_path:
            headers["X-Ingress-Path"] = ctx.ingress

        if auth is not None:
            for name, value in auth.headers.items():
                if value:
                    headers[name] = value

        return headers

    async def _request_body(self, request: web.Request) -> AsyncIterator[bytes]:
        size = 0

        async for chunk in request.content.iter_any():
            size += len(chunk)

            if size > MAX_BODY_SIZE:
                raise web.HTTPRequestEntityTooLarge(MAX_BODY_SIZE, size)

            yield chunk

    async def _proxy_http(
        self,
        request: web.Request,
        ctx: Context,
        url: str,
        auth: AuthResult | None,
        add_headers: list[tuple[str, str]],
        cache_key: str | None = None,
        cache_lock: asyncio.Lock | None = None,
        cache_status: str | None = None,
    ) -> web.StreamResponse:
        """Proxy a request and stream the response back."""
        if (
            request.content_length is not None
            and request.content_length > MAX_BODY_SIZE
        ):
            if cache_lock is not None:
                self.api_cache.release(cache_lock)
            return error_page(413)

        headers = self._upstream_headers(request, ctx, auth)
        body = self._request_body(request) if request.body_exists else None
        started = time.monotonic()
        response: web.StreamResponse | None = None

        try:
            async with self._client.request(
                request.method,
                url,
                headers=headers,
                data=body,
                allow_redirects=False,
                skip_auto_headers=("User-Agent", "Accept-Encoding", "Content-Type"),
            ) as upstream:
                ctx.upstream_time = time.monotonic() - started
                ttl = ApiCache.ttl(upstream) if cache_key is not None else 0
                response_headers = [
                    (
                        name,
                        location_header(value, ctx.scheme)
                        if name.lower() in ("location", "refresh")
                        else value,
                    )
                    for name, value in upstream.headers.items()
                    if name.lower() not in RESPONSE_SKIP_HEADERS
                ]

                if (
                    cache_key is not None
                    and ttl > 0
                    and (upstream.content_length or 0) <= ApiCache.MAX_ENTRY_BYTES
                ):
                    content, complete = await _read_limited(
                        upstream.content, ApiCache.MAX_ENTRY_BYTES
                    )

                    if complete:
                        now = time.monotonic()
                        self.api_cache.put(
                            cache_key,
                            CachedResponse(
                                200, response_headers, content, now + ttl, now
                            ),
                        )

                        if cache_lock is not None:
                            self.api_cache.release(cache_lock)
                            cache_lock = None

                        return self._replay(
                            request,
                            CachedResponse(200, response_headers, content, 0, 0),
                            ctx,
                            auth,
                            add_headers,
                            cache_status,
                        )

                    prefix = content
                else:
                    prefix = b""

                if cache_lock is not None:
                    self.api_cache.release(cache_lock)
                    cache_lock = None

                response = web.StreamResponse(
                    status=upstream.status, reason=upstream.reason
                )

                for name, value in response_headers:
                    response.headers.add(name, value)

                self._finish_headers(response, auth, add_headers, cache_status)

                if upstream.content_length is not None and request.method != "HEAD":
                    response.content_length = upstream.content_length

                await response.prepare(request)
                ctx.body_bytes = 0

                if prefix:
                    await response.write(prefix)
                    ctx.body_bytes += len(prefix)

                async for chunk in upstream.content.iter_any():
                    await response.write(chunk)
                    ctx.body_bytes += len(chunk)

                await response.write_eof()
                return response
        except web.HTTPRequestEntityTooLarge:
            return error_page(413)
        except (TimeoutError, aiohttp.ClientError, ConnectionResetError) as e:
            if response is not None and response.prepared:
                # the response started, the client sees the connection close
                return response

            log_error(f'upstream request failed: {e!r}, upstream: "{url}"', request)
            return error_page(504 if isinstance(e, TimeoutError) else 502)
        finally:
            if cache_lock is not None:
                self.api_cache.release(cache_lock)

    def _replay(
        self,
        request: web.Request,
        entry: CachedResponse,
        ctx: Context,
        auth: AuthResult | None,
        add_headers: list[tuple[str, str]],
        cache_status: str | None,
    ) -> web.Response:
        response = web.Response(status=entry.status, body=entry.body)

        for name, value in entry.headers:
            if name.lower() != "content-type":
                response.headers.add(name, value)
            else:
                response.headers[name] = value

        self._finish_headers(response, auth, add_headers, cache_status)
        return response

    @staticmethod
    def _finish_headers(
        response: web.StreamResponse,
        auth: AuthResult | None,
        add_headers: list[tuple[str, str]],
        cache_status: str | None,
    ) -> None:
        if response.status in SUCCESS_STATUSES:
            for name, value in add_headers:
                response.headers.add(name, value)

            if cache_status:
                response.headers["X-Cache-Status"] = cache_status

        if auth is not None:
            auth.apply(response)

    async def _proxy_websocket(
        self,
        request: web.Request,
        ctx: Context,
        url: str,
        auth: AuthResult | None,
    ) -> web.StreamResponse:
        headers = self._upstream_headers(request, ctx, auth, websocket=True)
        protocols = [
            p.strip()
            for p in request.headers.get("Sec-WebSocket-Protocol", "").split(",")
            if p.strip()
        ]
        started = time.monotonic()

        try:
            upstream = await self._client.ws_connect(
                url,
                headers=headers,
                protocols=protocols,
                autoclose=False,
                autoping=False,
                max_msg_size=0,
                timeout=aiohttp.ClientWSTimeout(ws_receive=None, ws_close=10),
            )
        except aiohttp.WSServerHandshakeError as e:
            log_error(
                f'upstream websocket handshake failed: {e.status}, upstream: "{url}"',
                request,
            )
            return error_page(e.status if 400 <= e.status < 600 else 502)
        except (TimeoutError, aiohttp.ClientError) as e:
            log_error(f'upstream websocket failed: {e!r}, upstream: "{url}"', request)
            return error_page(502)

        ctx.upstream_time = time.monotonic() - started
        client = web.WebSocketResponse(
            protocols=[upstream.protocol] if upstream.protocol else (),
            autoclose=False,
            autoping=False,
            max_msg_size=0,
            compress=False,
        )

        if auth is not None:
            auth.apply(client)

        try:
            await client.prepare(request)
        except Exception:
            await upstream.close()
            raise

        self._websockets.add(client)

        async def pump(source: WebSocketEnd, target: WebSocketEnd) -> None:
            async for message in source:
                if message.type == aiohttp.WSMsgType.TEXT:
                    await target.send_str(message.data)
                elif message.type == aiohttp.WSMsgType.BINARY:
                    await target.send_bytes(message.data)
                elif message.type == aiohttp.WSMsgType.PING:
                    await target.ping(message.data)
                elif message.type == aiohttp.WSMsgType.PONG:
                    await target.pong(message.data)
                elif message.type == aiohttp.WSMsgType.ERROR:
                    break

        tasks = [
            asyncio.create_task(pump(client, upstream)),
            asyncio.create_task(pump(upstream, client)),
        ]

        try:
            await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        finally:
            self._websockets.discard(client)

            # Closing an end also ends the pump that reads from it, and closing
            # the upstream end waits for the closing frame of the server. A
            # pump cancelled while it waits for the upstream marks it aborted:
            # aiohttp would then drop the connection at once, MyNVR would log
            # an error for the closing frame it cannot send, and the client
            # would get the code 1006, which must not be sent.
            ends: tuple[tuple[WebSocketEnd, WebSocketEnd], ...] = (
                (upstream, client),
                (client, upstream),
            )

            try:
                for source, target in ends:
                    if not target.closed:
                        try:
                            await target.close(code=source.close_code or 1000)
                        except Exception:
                            pass
            finally:
                for task in tasks:
                    task.cancel()

                await asyncio.gather(*tasks, return_exceptions=True)

        return client

    async def _proxy_service(
        self,
        request: web.Request,
        ctx: Context,
        upstream: str,
        upstream_path: str,
        methods: tuple[str, ...] | None = None,
        go2rtc_stream: bool = False,
    ) -> web.StreamResponse:
        """The websocket and go2rtc locations."""
        if methods is not None and request.method not in methods:
            # limit_except
            return error_page(403)

        auth = await self._authenticate(request, ctx, go2rtc_stream=go2rtc_stream)

        if isinstance(auth, web.StreamResponse):
            return auth

        url = upstream + quote(upstream_path) + (f"?{ctx.query}" if ctx.query else "")

        if (
            request.method == "GET"
            and request.headers.get("Upgrade", "").lower() == "websocket"
        ):
            return await self._proxy_websocket(request, ctx, url, auth)

        return await self._proxy_http(request, ctx, url, auth, [])

    async def _api_location(
        self, request: web.Request, ctx: Context
    ) -> web.StreamResponse:
        path = ctx.path
        nested = longest_prefix(path, API_PREFIXES)

        if nested == "/api/vod/":
            auth = await self._authenticate(request, ctx)

            if isinstance(auth, web.StreamResponse):
                return auth

            url = (
                API_UPSTREAM
                + quote(path[len("/api") :])
                + (f"?{ctx.query}" if ctx.query else "")
            )
            return await self._proxy_http(request, ctx, url, auth, [])

        if nested in ("/api/login", "/api/logout", "/api/auth/first_time_login"):
            if nested == "/api/auth/first_time_login" and request.method not in (
                "GET",
                "HEAD",
            ):
                return error_page(403)

            # auth_request off, rewrite ^/api(/.*)$ $1 break
            return await self._proxy_api(
                request,
                ctx,
                path[len("/api") :],
                no_store=True,
                cache=True,
                authenticate=False,
            )

        if nested in ("/api/stats", "/api/version"):
            ctx.access_log = False
            return await self._proxy_api(
                request, ctx, path[len("/api") :], no_store=False, cache=True
            )

        # proxy_pass http://frigate_api/;
        return await self._proxy_api(
            request, ctx, path[len("/api") :], no_store=True, cache=True
        )

    async def _proxy_api(
        self,
        request: web.Request,
        ctx: Context,
        upstream_path: str,
        no_store: bool,
        cache: bool,
        authenticate: bool = True,
    ) -> web.StreamResponse:
        auth: AuthResult | None = None

        if authenticate:
            result = await self._authenticate(request, ctx)

            if isinstance(result, web.StreamResponse):
                return result

            auth = result

        url = (
            API_UPSTREAM + quote(upstream_path) + (f"?{ctx.query}" if ctx.query else "")
        )
        add_headers = [("Cache-Control", "no-store")] if no_store else []

        if not cache or request.method != "GET":
            return await self._proxy_http(request, ctx, url, auth, add_headers)

        # proxy_cache_bypass and proxy_no_cache $cookie_session
        if request.cookies.get("session"):
            return await self._proxy_http(request, ctx, url, auth, add_headers)

        scope = auth.scope if auth is not None else "||"
        key = f"{ctx.scheme}frigate_api{ctx.raw_uri}|{scope}"

        if request.headers.get("X-Cache-Bypass", "") not in ("", "0"):
            # proxy_cache_bypass: not answered from the cache, but stored
            return await self._proxy_http(
                request, ctx, url, auth, add_headers, key, None, "BYPASS"
            )

        entry = self.api_cache.get(key)
        now = time.monotonic()

        if entry is not None and entry.expires > now:
            return self._replay(request, entry, ctx, auth, add_headers, "HIT")

        lock = self.api_cache.lock(key)

        if lock.locked() and entry is not None:
            # proxy_cache_use_stale updating
            return self._replay(request, entry, ctx, auth, add_headers, "UPDATING")

        try:
            # proxy_cache_lock, then nginx goes to the upstream without caching
            await asyncio.wait_for(lock.acquire(), ApiCache.LOCK_TIMEOUT)
        except TimeoutError:
            return await self._proxy_http(request, ctx, url, auth, add_headers)

        entry = self.api_cache.get(key)

        if entry is not None and entry.expires > time.monotonic():
            self.api_cache.release(lock)
            return self._replay(request, entry, ctx, auth, add_headers, "HIT")

        return await self._proxy_http(
            request,
            ctx,
            url,
            auth,
            add_headers,
            key,
            lock,
            "EXPIRED" if entry is not None else "MISS",
        )

    # recordings

    async def _fetch_mapping(
        self, api_path: str, headers: dict[str, str]
    ) -> tuple[int, bytes]:
        async with self._client.get(
            API_UPSTREAM + api_path,
            headers=headers,
            skip_auto_headers=("User-Agent", "Accept-Encoding"),
        ) as response:
            return response.status, await response.content.read(1024 * 1024 + 1)

    async def _vod_location(
        self, request: web.Request, ctx: Context
    ) -> web.StreamResponse:
        auth = await self._authenticate(request, ctx)

        if isinstance(auth, web.StreamResponse):
            return auth

        if request.method not in ("GET", "HEAD"):
            return error_page(405)

        # the mapping is requested like nginx's subrequest to /api/vod/
        headers = dict(self._upstream_headers(request, ctx, auth))
        headers.pop("Content-Length", None)
        started = time.monotonic()
        content_type, body = await self.vod.handle(
            ctx.path[len("/vod/") :], ctx.query, headers, auth.scope
        )
        ctx.upstream_time = time.monotonic() - started
        response = self._bytes_response(request, body, content_type)
        response.headers["Cache-Control"] = "no-store"
        auth.apply(response)
        return response

    # files

    def _bytes_response(
        self, request: web.Request, body: bytes, content_type: str
    ) -> web.Response:
        headers = {"Content-Type": content_type}

        if content_type in GZIP_TYPES:
            headers["Vary"] = "Accept-Encoding"

            if len(body) >= 20 and accepts_gzip(request):
                body = gzip.compress(body, compresslevel=6)
                headers["Content-Encoding"] = "gzip"

        return web.Response(body=body, headers=headers)

    async def _media_location(
        self, request: web.Request, ctx: Context, prefix: str
    ) -> web.StreamResponse:
        auth = await self._authenticate(request, ctx)

        if isinstance(auth, web.StreamResponse):
            return auth

        if request.method not in ("GET", "HEAD"):
            return error_page(405)

        headers: list[tuple[str, str]] = []

        if prefix == "/clips/":
            # expires 7d; add_header Cache-Control "public"
            headers = [
                ("Expires", http_date(time.time() + 7 * 86400)),
                ("Cache-Control", "max-age=604800"),
                ("Cache-Control", "public"),
            ]
            types = CLIPS_TYPES
        else:
            types = RECORDING_TYPES

        file_path = safe_join(BASE_DIR, ctx.path)

        if file_path is not None and os.path.isdir(file_path):
            if not ctx.path.endswith("/"):
                return web.Response(
                    status=301,
                    headers={
                        "Location": quote(ctx.path)
                        + "/"
                        + (f"?{ctx.query}" if ctx.query else "")
                    },
                )

            response: web.StreamResponse = await asyncio.to_thread(
                _autoindex, file_path, ctx.path, prefix == "/clips/"
            )
        else:
            response = await self._serve_static(
                request,
                file_path,
                lambda p: types.get(os.path.splitext(p)[1].lower(), DEFAULT_TYPE),
            )

        if response.status in SUCCESS_STATUSES:
            for name, value in headers:
                response.headers.add(name, value)

        auth.apply(response)
        return response

    async def _serve_static(
        self,
        request: web.Request,
        file_path: str | None,
        content_type: Callable[[str], str],
    ) -> web.StreamResponse:
        """Serve a file with conditional and range requests, like nginx.

        The response is not sent yet, so the location can still add headers.
        """
        if request.method not in ("GET", "HEAD"):
            return error_page(405)

        if file_path is None:
            return error_page(404)

        try:
            file = await asyncio.to_thread(open_shared, file_path)
        except PermissionError:
            # nginx answers 403 for a directory without an index too
            return error_page(403)
        except OSError:
            return error_page(404)

        try:
            st = os.fstat(file.fileno())

            if not stat.S_ISREG(st.st_mode):
                file.close()
                return error_page(404)

            size = st.st_size
            last_modified = http_date(int(st.st_mtime))
            etag = f'"{int(st.st_mtime):x}-{size:x}"'
            headers = {
                "Content-Type": content_type(file_path),
                "Last-Modified": last_modified,
                "ETag": etag,
                "Accept-Ranges": "bytes",
            }
            if_none_match = request.headers.get("If-None-Match")

            if if_none_match is not None:
                tags = [t.strip().removeprefix("W/") for t in if_none_match.split(",")]

                if "*" in tags or etag in tags:
                    file.close()
                    return web.Response(
                        status=304, headers=_without_body_headers(headers)
                    )
            elif request.headers.get("If-Modified-Since") == last_modified:
                file.close()
                return web.Response(status=304, headers=_without_body_headers(headers))

            start, end, status = 0, size, 200
            range_header = request.headers.get("Range")
            if_range = request.headers.get("If-Range")

            if range_header and (if_range is None or if_range in (etag, last_modified)):
                parsed = _parse_range(range_header, size)

                if parsed is None:
                    file.close()
                    return web.Response(
                        status=416,
                        text=error_page(416).text,
                        content_type="text/html",
                        headers={"Content-Range": f"bytes */{size}"},
                    )

                if parsed != (0, size):
                    start, end = parsed
                    status = 206
                    headers["Content-Range"] = f"bytes {start}-{end - 1}/{size}"

            return SharedFileResponse(file, start, end, status, headers)
        except BaseException:
            file.close()
            raise

    # web UI

    def _web_file(self, path: str, location: str) -> tuple[str, str]:
        """try_files $uri $uri.html $uri/ /index.html"""
        web_dir = self.settings.web_dir
        candidate = safe_join(web_dir, path)

        if candidate is None:
            return f"{web_dir}/index.html", "/"

        if os.path.isfile(candidate):
            return candidate, location

        if os.path.isfile(f"{candidate}.html"):
            return f"{candidate}.html", location

        if os.path.isdir(candidate) and os.path.isfile(f"{candidate}/index.html"):
            return f"{candidate}/index.html", "/"

        return f"{web_dir}/index.html", "/"

    async def _serve_web(
        self, request: web.Request, ctx: Context, location: str
    ) -> web.StreamResponse:
        file_path, location = await asyncio.to_thread(
            self._web_file, ctx.path, location
        )
        content_type = MIME_TYPES.get(
            os.path.splitext(file_path)[1].lower(), DEFAULT_TYPE
        )
        headers: list[tuple[str, str]]

        if location in ("/assets/", "/fonts/", "webmanifest"):
            # expires 1y; add_header Cache-Control "public"
            headers = [
                ("Expires", http_date(time.time() + 365 * 86400)),
                ("Cache-Control", "max-age=31536000"),
                ("Cache-Control", "public"),
            ]
            ctx.access_log = False
        elif location == "/locales/":
            headers = [("Cache-Control", "public")]
            ctx.access_log = False
        else:
            headers = [("Cache-Control", "no-store")]

        if location == "webmanifest" or content_type in FILTERED_TYPES:
            if request.method not in ("GET", "HEAD"):
                return error_page(405)

            try:
                body = await asyncio.to_thread(
                    self._filtered_web_file,
                    file_path,
                    ctx.ingress,
                    location == "webmanifest",
                )
            except OSError:
                return error_page(404)

            response: web.StreamResponse = self._bytes_response(
                request, body, content_type
            )
        else:
            response = await self._serve_static(
                request, file_path, lambda _: content_type
            )

        if response.status in SUCCESS_STATUSES:
            for name, value in headers:
                response.headers.add(name, value)

        return response

    def _filtered_web_file(self, file_path: str, ingress: str, manifest: bool) -> bytes:
        """The sub_filter substitutions of the web UI location."""
        st = os.stat(file_path)
        key = (file_path, st.st_mtime_ns, st.st_size, ingress, manifest)

        with self._web_cache_lock:
            cached = self._web_cache.get(key)

            if cached is not None:
                self._web_cache.move_to_end(key)
                return cached

        with open(file_path, "rb") as f:
            text = f.read().decode("utf-8", errors="surrogateescape")

        if manifest:
            replacements = [
                ('"start_url": "/BASE_PATH/"', f'"start_url" : "{ingress}/"'),
                ('"src": "/BASE_PATH/', f'"src": "{ingress}/'),
            ]
        else:
            replacements = [
                ('href="/BASE_PATH/', f'href="{ingress}/'),
                ("url(/BASE_PATH/", f"url({ingress}/"),
                ('"/BASE_PATH/dist/', f'"{ingress}/dist/'),
                ('"/BASE_PATH/js/', f'"{ingress}/js/'),
                ('"/BASE_PATH/assets/', f'"{ingress}/assets/'),
                ('"/BASE_PATH/locales/', f'"{ingress}/locales/'),
                ('"/BASE_PATH/monacoeditorwork/', f'"{ingress}/assets/'),
                ('return"/BASE_PATH/"', "return window.baseUrl"),
                (
                    "<body>",
                    f'<body><script>window.baseUrl="{ingress}/";'
                    f"window.frigateMediaRoot={self._media_root};</script>",
                ),
            ]

        for old, new in replacements:
            text = text.replace(old, new)

        body = text.encode("utf-8", errors="surrogateescape")

        with self._web_cache_lock:
            if key not in self._web_cache:
                self._web_cache[key] = body
                self._web_cache_size += len(body)

            while self._web_cache_size > WEB_CACHE_BYTES and self._web_cache:
                _, evicted = self._web_cache.popitem(last=False)
                self._web_cache_size -= len(evicted)

        return body


async def _read_limited(
    content: aiohttp.StreamReader, limit: int
) -> tuple[bytes, bool]:
    """Read a body up to limit bytes, returning it and whether it is complete."""
    chunks = []
    size = 0

    async for chunk in content.iter_any():
        chunks.append(chunk)
        size += len(chunk)

        if size > limit:
            return b"".join(chunks), False

    return b"".join(chunks), True


def _strip_port(host: str) -> str:
    if host.startswith("["):
        return host[: host.find("]") + 1] if "]" in host else host
    return host.rsplit(":", 1)[0] if host.count(":") == 1 else host


def _format_host(host: str) -> str:
    return f"[{host}]" if ":" in host else host


def _without_body_headers(headers: dict[str, str]) -> dict[str, str]:
    return {
        k: v for k, v in headers.items() if k not in ("Content-Type", "Accept-Ranges")
    }


def _parse_range(value: str, size: int) -> tuple[int, int] | None:
    """Parse a single byte range, returning (start, end) or None if not satisfiable.

    Several ranges are answered with the whole file, which RFC 9110 allows.
    """
    unit, _, ranges = value.partition("=")

    if unit.strip().lower() != "bytes" or "," in ranges:
        return 0, size

    first, _, last = ranges.strip().partition("-")

    try:
        if first == "":
            suffix = int(last)
            if suffix <= 0:
                return None
            return max(0, size - suffix), size

        start = int(first)
        end = int(last) + 1 if last else size
    except ValueError:
        return 0, size

    if start >= size or end <= start:
        return None

    return start, min(end, size)


def _autoindex(dir_path: str, uri: str, as_html: bool) -> web.Response:
    """Directory listings like nginx autoindex, in HTML or JSON."""
    entries = []

    try:
        with os.scandir(dir_path) as it:
            for entry in it:
                if entry.name.startswith("."):
                    continue

                try:
                    st = entry.stat()
                except OSError:
                    continue

                entries.append((entry.is_dir(), entry.name, st.st_mtime, st.st_size))
    except OSError:
        return error_page(404)

    # directories first, then by name
    entries.sort(key=lambda e: (not e[0], e[1]))

    if not as_html:
        lines = []

        for is_dir, name, mtime, size in entries:
            item = f'{{ "name":{json.dumps(name)}, "type":"{"directory" if is_dir else "file"}", "mtime":"{http_date(mtime)}"'
            if not is_dir:
                item += f', "size":{size}'
            lines.append(item + " }")

        body = "[\n" + ",\n".join(lines) + ("\n" if lines else "") + "]\n"
        return web.Response(text=body, content_type="application/json")

    title = html.escape(uri)
    rows = ['<a href="../">../</a>']

    for is_dir, name, mtime, size in entries:
        display = name + ("/" if is_dir else "")
        href = quote(name) + ("/" if is_dir else "")
        shown = display if len(display) <= 50 else display[:47] + "..>"
        padding = " " * (51 - len(shown))
        modified = time.strftime("%d-%b-%Y %H:%M", time.gmtime(mtime))
        size_text = "-" if is_dir else str(size)
        rows.append(
            f'<a href="{html.escape(href)}">{html.escape(shown)}</a>{padding}{modified} {size_text:>19}'
        )

    body = (
        f"<html>\r\n<head><title>Index of {title}</title></head>\r\n<body>\r\n"
        f"<h1>Index of {title}</h1><hr><pre>"
        + "\r\n".join(rows)
        + "\r\n</pre><hr></body>\r\n</html>\r\n"
    )
    return web.Response(text=body, content_type="text/html")


def _listen_socket(host: str, port: int) -> socket.socket:
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    sock = socket.socket(family, socket.SOCK_STREAM)

    try:
        # no other process can bind the port while the gateway has it
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)

        if family == socket.AF_INET6:
            sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)

        sock.bind((host, port))
        sock.listen(1024)
        sock.setblocking(False)
    except OSError:
        sock.close()
        raise

    return sock


def _watch_stdin(loop: asyncio.AbstractEventLoop, stop: asyncio.Event) -> None:
    """Stop when stdin closes, which is how the launcher stops the gateway."""
    try:
        while sys.stdin.buffer.read(4096):
            pass
    except (OSError, ValueError):
        return

    loop.call_soon_threadsafe(stop.set)


async def serve(stop_on_stdin_eof: bool) -> None:
    settings = read_gateway_settings()
    ssl_context = None

    if settings.tls_enabled:
        if tls.ensure_certificate(settings.cert_dir):
            log_info(
                f"No TLS certificate found. Generated a self signed certificate in {settings.cert_dir}"
            )

        os.makedirs(settings.acme_dir, exist_ok=True)
        ssl_context = tls.create_ssl_context(settings.cert_dir)

    log_info("Starting gateway...")
    gateway = Gateway(settings, ssl_context)
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()

    def request_stop(*_: object) -> None:
        loop.call_soon_threadsafe(stop.set)

    signal.signal(signal.SIGINT, request_stop)

    if hasattr(signal, "SIGBREAK"):
        signal.signal(signal.SIGBREAK, request_stop)

    if stop_on_stdin_eof:
        threading.Thread(target=_watch_stdin, args=(loop, stop), daemon=True).start()

    try:
        await gateway.start()
    except OSError as e:
        log_error(f"unable to start the gateway: {e}")
        await gateway.stop()
        raise SystemExit(1) from e

    await stop.wait()
    log_info("Stopping gateway...")
    await gateway.stop()


def main(stop_on_stdin_eof: bool = False) -> None:
    logging.basicConfig(level=logging.WARNING, stream=sys.stdout)
    asyncio.run(serve(stop_on_stdin_eof))
