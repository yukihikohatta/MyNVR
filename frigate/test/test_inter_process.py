"""Tests for the request and reply channel between processes."""

import os
import socket
import tempfile
import unittest
from typing import Any
from unittest.mock import patch

import zmq

from frigate.comms import inter_process
from frigate.comms.inter_process import InterProcessCommunicator, InterProcessRequestor
from frigate.const import IS_WINDOWS


def _endpoint(directory: str) -> str:
    """Return a free endpoint for the test socket"""
    # the libzmq bundled with pyzmq for Windows has no ipc:// transport
    if IS_WINDOWS:
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            return f"tcp://127.0.0.1:{probe.getsockname()[1]}"

    return f"ipc://{os.path.join(directory, 'comms')}"


def _dispatcher(topic: str, value: Any) -> Any:
    if topic == "fail":
        raise ConnectionAbortedError(10053, "aborted")

    return ["ok"]


class TestInterProcessCommunicator(unittest.TestCase):
    def test_dispatcher_error_still_replies(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with patch.object(inter_process, "SOCKET_REP_REQ", _endpoint(tmp)):
                communicator = InterProcessCommunicator()
                communicator.subscribe(_dispatcher)
                requestor = InterProcessRequestor()

            # without a reply the requestor would wait forever
            requestor.socket.setsockopt(zmq.RCVTIMEO, 5000)

            try:
                with self.assertLogs(inter_process.logger, level="ERROR"):
                    self.assertEqual(requestor.send_data("fail", None), [])

                self.assertEqual(requestor.send_data("topic", None), ["ok"])
            finally:
                requestor.stop()
                communicator.stop()


if __name__ == "__main__":
    unittest.main()
