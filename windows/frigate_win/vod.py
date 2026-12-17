"""HLS for recordings, the replacement for nginx-vod-module.

Requests under /vod/ name a mapping and a file, for example
/vod/front/start/1700000000/end/1700003600/master.m3u8. The mapping is JSON
from MyNVR's API at /vod/front/start/1700000000/end/1700003600, listing the
recording files, where to start in each and how long to play each, in the
format of nginx-vod-module's mapped mode. Every clip is served as one fMP4
media segment, like nginx-vod-module does for the key frame durations MyNVR
sets. Clips whose audio is missing or broken get silence in its place.
"""

import asyncio
import json
import logging
import math
import os
import re
import threading
import time
from collections import OrderedDict
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from urllib.parse import quote

from frigate_win import mp4

logger = logging.getLogger(__name__)

PLAYLIST_TYPE = "application/vnd.apple.mpegurl"
MEDIA_TYPE = "video/mp4"

# nginx-vod-module settings from the container's nginx.conf
MAX_MAPPING_SIZE = 1024 * 1024
MAPPING_CACHE_SECONDS = 600
# mappings marked as not cacheable are reused briefly, so the requests for
# the playlist and the segments that follow it see the same clips
UNCACHED_MAPPING_SECONDS = 5
MAPPING_CACHE_SIZE = 256
MOVIE_CACHE_SIZE = 512

_INIT = re.compile(r"init(?:-(\d+))?(?:-[va]\d+)*\.mp4")
_SEGMENT = re.compile(r"seg-(\d+)(?:-[va]\d+)*\.m4s")
_INDEX = re.compile(r"index(?:-[va]\d+)*\.m3u8")


class VodError(Exception):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status


@dataclass(frozen=True)
class Clip:
    path: str
    start_ms: int
    duration_ms: int


@dataclass(frozen=True)
class Mapping:
    clips: list[Clip]
    discontinuity: bool
    cacheable: bool


# Fetches a mapping from the API: (api path, request headers) -> (status, body)
MappingFetcher = Callable[[str, dict[str, str]], Awaitable[tuple[int, bytes]]]


def parse_mapping(body: bytes) -> Mapping:
    try:
        data = json.loads(body)
        durations = [int(d) for d in data["durations"]]
        clips = data["sequences"][0]["clips"]
    except (ValueError, KeyError, IndexError, TypeError) as e:
        raise VodError(502, f"invalid mapping: {e}") from e

    if len(durations) != len(clips):
        raise VodError(502, "mapping durations do not match its clips")

    parsed = []

    for clip, duration in zip(clips, durations):
        if clip.get("type", "source") != "source" or not clip.get("path"):
            raise VodError(502, "unsupported clip in mapping")

        parsed.append(Clip(clip["path"], int(clip.get("clipFrom", 0)), duration))

    if not parsed:
        raise VodError(404, "mapping has no clips")

    return Mapping(
        clips=parsed,
        discontinuity=bool(data.get("discontinuity", False)),
        cacheable=bool(data.get("cache", True)),
    )


def _time_origin(movie: mp4.Movie) -> float:
    """Return when the first frame of a recording is presented, in seconds.

    MyNVR measures clipFrom with ffprobe, which applies the edit list that
    offsets the first frame when there are B-frames.
    """
    video = movie.video

    if video is None:
        return 0.0

    first = min(video.pts(i) for i in range(min(16, video.sample_count)))
    return first / video.timescale


def _seconds(fragment: mp4.Fragment, track: mp4.Track) -> float:
    """How long the samples of a fragment for a track last."""
    return sum(fragment.durations) / track.timescale


def _track_suffix(movie: mp4.Movie) -> str:
    """The track part of nginx-vod-module file names, such as -v1-a1."""
    return ("-v1" if movie.video else "") + ("-a1" if movie.audio else "")


class VodServer:
    def __init__(self, fetch_mapping: MappingFetcher) -> None:
        self._fetch_mapping = fetch_mapping
        self._mappings: OrderedDict[tuple[str, str], tuple[float, Mapping]] = (
            OrderedDict()
        )
        self._pending: dict[tuple[str, str], asyncio.Future] = {}
        self._movies: OrderedDict[str, tuple[int, int, mp4.Movie]] = OrderedDict()
        # movies are loaded in worker threads
        self._movies_lock = threading.Lock()

    async def _mapping(
        self, api_path: str, headers: dict[str, str], scope: str
    ) -> Mapping:
        # the API checks camera access, so cached mappings are per user
        key = (api_path, scope)
        cached = self._mappings.get(key)

        if cached is not None and cached[0] > time.monotonic():
            self._mappings.move_to_end(key)
            return cached[1]

        pending = self._pending.get(key)

        if pending is not None:
            return await asyncio.shield(pending)

        future = asyncio.get_running_loop().create_future()
        self._pending[key] = future

        try:
            status, body = await self._fetch_mapping(api_path, headers)

            if status != 200:
                raise VodError(
                    404 if status == 404 else 502,
                    f"mapping request returned {status}",
                )

            if len(body) > MAX_MAPPING_SIZE:
                raise VodError(502, "mapping response is too large")

            mapping = parse_mapping(body)
            ttl = (
                MAPPING_CACHE_SECONDS if mapping.cacheable else UNCACHED_MAPPING_SECONDS
            )
            self._mappings[key] = (time.monotonic() + ttl, mapping)

            while len(self._mappings) > MAPPING_CACHE_SIZE:
                self._mappings.popitem(last=False)

            future.set_result(mapping)
            return mapping
        except asyncio.CancelledError:
            future.cancel()
            raise
        except Exception as e:
            future.set_exception(e)
            # the exception is raised here, the future is only for waiters
            future.exception()
            raise
        finally:
            del self._pending[key]

    def _load_movie(self, path: str) -> mp4.Movie:
        try:
            st = os.stat(path)
        except OSError as e:
            raise VodError(404, f"recording not found: {path}") from e

        with self._movies_lock:
            cached = self._movies.get(path)

            if (
                cached is not None
                and cached[0] == st.st_mtime_ns
                and cached[1] == st.st_size
            ):
                self._movies.move_to_end(path)
                return cached[2]

        try:
            movie = mp4.read_movie(path)
        except FileNotFoundError as e:
            raise VodError(404, f"recording not found: {path}") from e
        except (OSError, mp4.Mp4Error) as e:
            raise VodError(500, f"unable to read recording {path}: {e}") from e

        with self._movies_lock:
            self._movies[path] = (st.st_mtime_ns, st.st_size, movie)

            while len(self._movies) > MOVIE_CACHE_SIZE:
                self._movies.popitem(last=False)

        return movie

    async def _movie(self, path: str) -> mp4.Movie:
        return await asyncio.to_thread(self._load_movie, path)

    async def handle(
        self, relative_path: str, query: str, headers: dict[str, str], scope: str
    ) -> tuple[str, bytes]:
        """Serve a file under /vod/, returning its content type and body."""
        base, _, file_name = relative_path.rpartition("/")

        if not base or not file_name:
            raise VodError(404, "no mapping in path")

        mapping = await self._mapping(f"/vod/{quote(base)}", headers, scope)
        args = f"?{query}" if query else ""

        if file_name == "master.m3u8":
            return PLAYLIST_TYPE, await self._master_playlist(mapping, args)

        if _INDEX.fullmatch(file_name):
            return PLAYLIST_TYPE, await self._media_playlist(mapping, args)

        match = _INIT.fullmatch(file_name)

        if match:
            index = int(match.group(1)) - 1 if match.group(1) else 0
            clip = self._clip(mapping, index)
            movie = await self._movie(clip.path)
            return MEDIA_TYPE, mp4.init_segment(movie.media_tracks())

        match = _SEGMENT.fullmatch(file_name)

        if match:
            index = int(match.group(1)) - 1
            return MEDIA_TYPE, await self._media_segment(mapping, index)

        raise VodError(404, f"unknown file {file_name}")

    @staticmethod
    def _clip(mapping: Mapping, index: int) -> Clip:
        if not 0 <= index < len(mapping.clips):
            raise VodError(404, f"no clip {index + 1}")
        return mapping.clips[index]

    async def _master_playlist(self, mapping: Mapping, args: str) -> bytes:
        movie = await self._movie(mapping.clips[0].path)
        tracks = movie.media_tracks()
        seconds = max(t.duration / t.timescale for t in tracks) or 1
        bandwidth = max(1, round(sum(sum(t.sizes) for t in tracks) * 8 / seconds))
        attributes = [f"BANDWIDTH={bandwidth}"]
        video = movie.video

        if video is not None:
            attributes.append(f"RESOLUTION={video.width}x{video.height}")

            if video.duration:
                fps = video.sample_count * video.timescale / video.duration
                attributes.append(f"FRAME-RATE={fps:.3f}")

        attributes.append(f'CODECS="{",".join(t.codec for t in tracks)}"')
        lines = [
            "#EXTM3U",
            "#EXT-X-INDEPENDENT-SEGMENTS",
            f"#EXT-X-STREAM-INF:{','.join(attributes)}",
            f"index{_track_suffix(movie)}.m3u8{args}",
        ]
        return ("\n".join(lines) + "\n").encode()

    async def _media_playlist(self, mapping: Mapping, args: str) -> bytes:
        movie = await self._movie(mapping.clips[0].path)
        suffix = _track_suffix(movie)
        longest = max(c.duration_ms for c in mapping.clips) / 1000
        lines = [
            "#EXTM3U",
            f"#EXT-X-TARGETDURATION:{max(1, math.ceil(longest))}",
            "#EXT-X-ALLOW-CACHE:YES",
            "#EXT-X-PLAYLIST-TYPE:VOD",
            "#EXT-X-VERSION:6",
            "#EXT-X-MEDIA-SEQUENCE:1",
            "#EXT-X-INDEPENDENT-SEGMENTS",
        ]

        if not mapping.discontinuity:
            lines.append(f'#EXT-X-MAP:URI="init{suffix}.mp4{args}"')

        for number, clip in enumerate(mapping.clips, 1):
            if mapping.discontinuity:
                # each clip has its own init segment, so clips can differ
                if number > 1:
                    lines.append("#EXT-X-DISCONTINUITY")
                lines.append(f'#EXT-X-MAP:URI="init-{number}{suffix}.mp4{args}"')

            lines.append(f"#EXTINF:{clip.duration_ms / 1000:.3f},")
            lines.append(f"seg-{number}{suffix}.m4s{args}")

        lines.append("#EXT-X-ENDLIST")
        return ("\n".join(lines) + "\n").encode()

    async def _media_segment(self, mapping: Mapping, index: int) -> bytes:
        clip = self._clip(mapping, index)
        movie = await self._movie(clip.path)

        if mapping.discontinuity:
            init_movie = movie
        else:
            init_movie = await self._movie(mapping.clips[0].path)

        # segments follow each other on one timeline, which matches the
        # playlist and the recording durations the web UI works with
        base = sum(c.duration_ms for c in mapping.clips[:index]) / 1000

        def build() -> bytes:
            fragments = []
            start = _time_origin(movie) + clip.start_ms / 1000
            duration = clip.duration_ms / 1000

            if movie.video is not None and init_movie.video is not None:
                selected = mp4.select_fragment(
                    movie.video, init_movie.video, start, duration, base
                )
                if selected is not None:
                    fragments.append(selected[0])
                    start = selected[1]

            if init_movie.audio is not None:
                audio = None

                if movie.audio is not None:
                    selected = mp4.select_fragment(
                        movie.audio, init_movie.audio, start, duration, base
                    )
                    if selected is not None:
                        audio = selected[0]

                if audio is None or _seconds(audio, init_movie.audio) < duration / 2:
                    # browsers play only the time that every track of a
                    # segment covers, so without audio for most of the clip,
                    # as when a camera's audio clock jumped, the video would
                    # not play either
                    silence = mp4.silent_fragment(init_movie.audio, base, duration)

                    if silence is not None:
                        logger.debug("Serving silence for the audio of %s", clip.path)
                        audio = silence

                if audio is not None:
                    fragments.append(audio)

            if not fragments:
                raise VodError(404, f"no media in {clip.path}")

            try:
                return mp4.media_segment(clip.path, index + 1, fragments)
            except FileNotFoundError as e:
                raise VodError(404, f"recording not found: {clip.path}") from e
            except (OSError, mp4.Mp4Error) as e:
                raise VodError(500, f"unable to read recording {clip.path}: {e}") from e

        return await asyncio.to_thread(build)
