"""Tests for frigate.util.builtin helpers."""

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from frigate.const import IS_WINDOWS
from frigate.util.builtin import EventsPerSecond, unlink_if_not_in_use


class TestEventsPerSecond(unittest.TestCase):
    def test_eps_is_zero_before_any_events(self) -> None:
        eps = EventsPerSecond()
        with patch("frigate.util.builtin.time.monotonic", return_value=100.0):
            self.assertEqual(eps.eps(), 0.0)

    def test_eps_counts_events_in_window(self) -> None:
        eps = EventsPerSecond(last_n_seconds=10)
        clock = [1000.0]
        with patch("frigate.util.builtin.time.monotonic", side_effect=lambda: clock[0]):
            eps.start()
            # one event per second for five seconds
            for _ in range(5):
                clock[0] += 1.0
                eps.update()
            # five events over the five seconds since start
            self.assertAlmostEqual(eps.eps(), 1.0)

    def test_old_timestamps_expire_from_window(self) -> None:
        eps = EventsPerSecond(last_n_seconds=10)
        clock = [0.0]
        with patch("frigate.util.builtin.time.monotonic", side_effect=lambda: clock[0]):
            eps.start()
            for _ in range(10):
                clock[0] += 1.0
                eps.update()
            # jump well past the window so every timestamp ages out
            clock[0] += 100.0
            self.assertEqual(eps.eps(), 0.0)


class TestUnlinkIfNotInUse(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.file = Path(self.tmp.name) / "segment.mp4"
        self.file.write_bytes(b"data")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_deletes_file(self) -> None:
        self.assertTrue(unlink_if_not_in_use(self.file, clear=True))
        self.assertFalse(self.file.exists())

    def test_missing_file(self) -> None:
        self.file.unlink()
        self.assertTrue(unlink_if_not_in_use(self.file))

        with self.assertRaises(FileNotFoundError):
            unlink_if_not_in_use(self.file, clear=True, missing_ok=False)

    @unittest.skipUnless(IS_WINDOWS, "only Windows refuses to delete open files")
    def test_file_in_use_is_kept_for_the_next_run(self) -> None:
        # Python opens files without delete sharing, like ffmpeg does
        with open(self.file, "rb"):
            with self.assertLogs("frigate.util.builtin", level="WARNING"):
                self.assertFalse(unlink_if_not_in_use(self.file))

            self.assertTrue(self.file.exists())

        self.assertTrue(unlink_if_not_in_use(self.file))
        self.assertFalse(self.file.exists())


if __name__ == "__main__":
    unittest.main()
