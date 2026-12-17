"""Tests for the HLS of recordings in windows/frigate_win."""

import json
import os
import struct
import tempfile
import unittest
from collections.abc import Iterator
from typing import Any

from frigate.const import IS_WINDOWS

if IS_WINDOWS:
    # windows/ is only on the path of a Windows install
    from frigate_win import mp4
    from frigate_win.vod import VodServer

VIDEO_TIMESCALE = 90000
FPS = 10
AUDIO_TIMESCALE = 8000
# AudioSpecificConfigs of AAC LC: 8000 Hz with one and two channels, 48000 Hz
# with two channels
AAC_MONO = bytes([0x15, 0x88])
AAC_STEREO = bytes([0x15, 0x90])
AAC_STEREO_48K = bytes([0x11, 0x90])
SILENT_MONO_FRAME = bytes([0x00, 0xC8, 0x00, 0x80, 0x23, 0x80])
SILENT_STEREO_FRAME = bytes([0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80])


def _box(kind: bytes, *payload: bytes) -> bytes:
    body = b"".join(payload)
    return struct.pack(">I4s", 8 + len(body), kind) + body


def _full_box(kind: bytes, *payload: bytes) -> bytes:
    return _box(kind, bytes(4), *payload)


def _descriptor(tag: int, *payload: bytes) -> bytes:
    body = b"".join(payload)
    return bytes([tag, len(body)]) + body


def _trak(
    track_id: int,
    handler: bytes,
    timescale: int,
    entry: bytes,
    durations: list[int],
    data_offset: int,
    sizes: list[int],
    sync: list[int] | None = None,
) -> bytes:
    stbl = [
        _full_box(b"stsd", struct.pack(">I", 1), entry),
        _full_box(
            b"stts",
            struct.pack(">I", len(durations)),
            *(struct.pack(">II", 1, d) for d in durations),
        ),
        _full_box(
            b"stsz",
            struct.pack(">II", 0, len(sizes)),
            *(struct.pack(">I", s) for s in sizes),
        ),
        # one chunk with all samples
        _full_box(b"stsc", struct.pack(">IIII", 1, 1, len(sizes), 1)),
        _full_box(b"stco", struct.pack(">II", 1, data_offset)),
    ]

    if sync is not None:
        stbl.append(
            _full_box(
                b"stss",
                struct.pack(">I", len(sync)),
                *(struct.pack(">I", n) for n in sync),
            )
        )

    return _box(
        b"trak",
        _full_box(
            b"tkhd",
            bytes(8),
            struct.pack(">I", track_id),
            bytes(60),
            struct.pack(">II", 64 << 16, 48 << 16) if handler == b"vide" else bytes(8),
        ),
        _box(
            b"mdia",
            _full_box(
                b"mdhd", bytes(8), struct.pack(">IIHH", timescale, sum(durations), 0, 0)
            ),
            _full_box(b"hdlr", bytes(4), handler, bytes(12), b"\0"),
            _box(b"minf", _box(b"stbl", *stbl)),
        ),
    )


def write_recording(
    path: str,
    seconds: int,
    audio: str,
    audio_config: bytes = AAC_MONO,
    sample_rate: int = AUDIO_TIMESCALE,
) -> None:
    """Write an MP4 file like MyNVR's recordings, with H.264 video and AAC.

    audio is "good" for audio as long as the video, "broken" for one sample
    lasting a tick, like a recording made after a camera's audio clock jumped,
    or "none" for no audio track.
    """
    frames = seconds * FPS
    video_sizes = [100] * frames
    video = b"".join(
        bytes([0x10 + i % 64]) * size for i, size in enumerate(video_sizes)
    )

    if audio == "good":
        count = -(-seconds * sample_rate // 1024)
        audio_durations = [1024] * count
    else:
        audio_durations = [1]

    audio_sizes = [20] * len(audio_durations)
    audio_data = b"".join(
        bytes([0x80 + i % 64]) * size for i, size in enumerate(audio_sizes)
    )

    ftyp = _box(b"ftyp", b"isom", struct.pack(">I", 512), b"isomiso2avc1mp41")
    mdat = _box(b"mdat", video, audio_data)
    video_offset = len(ftyp) + 8
    avc1 = _box(
        b"avc1",
        bytes(6),
        struct.pack(">H", 1),
        bytes(16),
        struct.pack(">HH", 64, 48),
        bytes(50),
        _box(b"avcC", bytes([1, 0x42, 0xC0, 0x1E, 0xFF, 0xE0, 0x00])),
    )
    traks = [
        _trak(
            1,
            b"vide",
            VIDEO_TIMESCALE,
            avc1,
            [VIDEO_TIMESCALE // FPS] * frames,
            video_offset,
            video_sizes,
            # a key frame every second
            sync=list(range(1, frames + 1, FPS)),
        )
    ]

    if audio != "none":
        esds = _full_box(
            b"esds",
            _descriptor(
                0x03,
                struct.pack(">HB", 1, 0),
                _descriptor(
                    0x04,
                    bytes([0x40, 0x15]),
                    bytes(11),
                    _descriptor(0x05, audio_config),
                ),
                _descriptor(0x06, b"\x02"),
            ),
        )
        mp4a = _box(
            b"mp4a",
            bytes(6),
            struct.pack(">H", 1),
            bytes(8),
            struct.pack(">HHHHI", 1, 16, 0, 0, sample_rate << 16),
            esds,
        )
        traks.append(
            _trak(
                2,
                b"soun",
                sample_rate,
                mp4a,
                audio_durations,
                video_offset + len(video),
                audio_sizes,
            )
        )

    moov = _box(b"moov", _full_box(b"mvhd", bytes(96)), *traks)

    with open(path, "wb") as f:
        f.write(ftyp + mdat + moov)


def _children(data: bytes, start: int, end: int) -> Iterator[tuple[bytes, int, int]]:
    """Yield (type, payload start, box end) for each box between start and end."""
    pos = start

    while pos < end:
        size, kind = struct.unpack_from(">I4s", data, pos)
        yield kind, pos + 8, pos + size
        pos += size


def read_segment(segment: bytes) -> dict[int, dict[str, Any]]:
    """Return the base time, sample durations and data of each track of a segment."""
    tracks: dict[int, dict[str, Any]] = {}

    for kind, moof, moof_end in _children(segment, 0, len(segment)):
        if kind != b"moof":
            continue

        for traf_kind, traf, traf_end in _children(segment, moof, moof_end):
            if traf_kind != b"traf":
                continue

            track: dict[str, Any] = {}

            for box, payload, _ in _children(segment, traf, traf_end):
                if box == b"tfhd":
                    (track_id,) = struct.unpack_from(">I", segment, payload + 4)
                elif box == b"tfdt":
                    (track["base"],) = struct.unpack_from(">Q", segment, payload + 4)
                elif box == b"trun":
                    count, offset = struct.unpack_from(">Ii", segment, payload + 4)
                    samples = [
                        struct.unpack_from(">IIIi", segment, payload + 12 + 16 * i)
                        for i in range(count)
                    ]
                    track["durations"] = [s[0] for s in samples]
                    size = sum(s[1] for s in samples)
                    # data offsets are relative to the moof box
                    start = moof - 8 + offset
                    track["data"] = segment[start : start + size]

            tracks[track_id] = track

    return tracks


@unittest.skipUnless(IS_WINDOWS, "the gateway only runs on Windows")
class TestVodAudio(unittest.IsolatedAsyncioTestCase):
    """Recordings whose audio is missing or broken still play."""

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = folder.name

    def recording(self, name: str, audio: str, **kwargs: Any) -> str:
        path = os.path.join(self.folder, f"{name}.mp4")
        write_recording(path, 2, audio, **kwargs)
        return path

    async def serve(self, paths: list[str], file_name: str) -> bytes:
        mapping = {
            "cache": True,
            "discontinuity": False,
            "durations": [2000] * len(paths),
            "sequences": [{"clips": [{"type": "source", "path": p} for p in paths]}],
        }

        async def fetch_mapping(
            api_path: str, headers: dict[str, str]
        ) -> tuple[int, bytes]:
            return 200, json.dumps(mapping).encode()

        server = VodServer(fetch_mapping)
        _, body = await server.handle(
            f"front/start/0/end/3600/{file_name}", "", {}, "admin"
        )
        return body

    def assert_silence(
        self, track: dict[str, Any], start: float, frame: bytes, frame_ticks: int
    ) -> None:
        durations = track["durations"]
        self.assertEqual(track["base"], round(start * AUDIO_TIMESCALE))
        self.assertEqual(set(durations), {frame_ticks})
        # covers the 2 seconds of the clip, and less than a frame more
        self.assertGreaterEqual(sum(durations), 2 * AUDIO_TIMESCALE)
        self.assertLess(sum(durations), 2 * AUDIO_TIMESCALE + frame_ticks)
        self.assertEqual(track["data"], frame * len(durations))

    async def test_broken_audio_is_replaced_with_silence(self) -> None:
        good = self.recording("good", "good")
        broken = self.recording("broken", "broken")
        tracks = read_segment(await self.serve([good, broken], "seg-2-v1-a1.m4s"))

        self.assert_silence(tracks[2], 2.0, SILENT_MONO_FRAME, 1024)
        # the video is served as it was recorded
        self.assertEqual(tracks[1]["base"], 2 * VIDEO_TIMESCALE)
        self.assertEqual(len(tracks[1]["durations"]), 2 * FPS)

    async def test_good_audio_is_kept(self) -> None:
        good = self.recording("good", "good")
        broken = self.recording("broken", "broken")
        tracks = read_segment(await self.serve([good, broken], "seg-1-v1-a1.m4s"))

        self.assertEqual(tracks[2]["base"], 0)
        self.assertEqual(tracks[2]["durations"], [1024] * 16)
        self.assertEqual(
            tracks[2]["data"], b"".join(bytes([0x80 + i]) * 20 for i in range(16))
        )

    async def test_first_recording_with_broken_audio(self) -> None:
        broken = self.recording("broken", "broken")
        good = self.recording("good", "good")
        paths = [broken, good]
        master = (await self.serve(paths, "master.m3u8")).decode()
        tracks = read_segment(await self.serve(paths, "seg-1-v1-a1.m4s"))

        # the audio track of the first recording is still in the playlist
        self.assertIn('CODECS="avc1.42c01e,mp4a.40.2"', master)
        self.assertIn(b"mp4a", await self.serve(paths, "init-v1-a1.mp4"))
        self.assert_silence(tracks[2], 0.0, SILENT_MONO_FRAME, 1024)

    async def test_recording_without_audio_track(self) -> None:
        good = self.recording("good", "good")
        silent = self.recording("silent", "none")
        tracks = read_segment(await self.serve([good, silent], "seg-2-v1-a1.m4s"))

        self.assert_silence(tracks[2], 2.0, SILENT_MONO_FRAME, 1024)

    async def test_no_audio_when_the_playlist_has_none(self) -> None:
        silent = self.recording("silent", "none")
        good = self.recording("good", "good")
        tracks = read_segment(await self.serve([silent, good], "seg-2-v1.m4s"))

        self.assertEqual(list(tracks), [1])

    async def test_stereo_silence(self) -> None:
        good = self.recording("good", "good", audio_config=AAC_STEREO)
        broken = self.recording("broken", "broken", audio_config=AAC_STEREO)
        tracks = read_segment(await self.serve([good, broken], "seg-2-v1-a1.m4s"))

        self.assert_silence(tracks[2], 2.0, SILENT_STEREO_FRAME, 1024)

    def test_aac_config(self) -> None:
        mono = self.recording("mono", "good")
        stereo = self.recording(
            "stereo", "good", audio_config=AAC_STEREO_48K, sample_rate=48000
        )

        self.assertEqual(
            mp4.read_movie(mono).tracks[1].aac, mp4.AacConfig(2, 8000, 1, 1024)
        )
        self.assertEqual(
            mp4.read_movie(stereo).tracks[1].aac, mp4.AacConfig(2, 48000, 2, 1024)
        )
        self.assertIsNone(mp4.read_movie(mono).tracks[0].aac)

    def test_silence_in_other_timescales(self) -> None:
        # 48 kHz audio in a timescale of 90000, where a frame lasts 1920 ticks
        path = self.recording(
            "other", "good", audio_config=AAC_STEREO_48K, sample_rate=48000
        )
        track = mp4.read_movie(path).tracks[1]
        track.timescale = 90000
        fragment = mp4.silent_fragment(track, 1.0, 0.5)

        assert fragment is not None
        self.assertEqual(fragment.base_time, 90000)
        self.assertEqual(set(fragment.durations), {1920})
        # 0.5 seconds are 23.4 frames of 1024 samples
        self.assertEqual(len(fragment.durations), 24)
        self.assertEqual(fragment.data, SILENT_STEREO_FRAME * 24)
