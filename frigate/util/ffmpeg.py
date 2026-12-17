"""FFmpeg utility functions for managing ffmpeg processes."""

import logging
import subprocess as sp
from collections.abc import Callable
from typing import Any

from frigate.const import IS_WINDOWS, PROCESS_PRIORITY_LOW
from frigate.log import LogPipe

if IS_WINDOWS:
    # keep console Ctrl+C away from ffmpeg, like start_new_session does on Linux
    POPEN_NEW_SESSION_ARGS: dict[str, Any] = {
        "creationflags": sp.CREATE_NEW_PROCESS_GROUP
    }
    # Windows has no SIGTERM, so ffmpeg gets a stdin pipe to receive the "q"
    # command, which lets it finish the recording segment it is writing
    _FFMPEG_STDIN = sp.PIPE
    # ffmpeg only reads "q" between packets, unlike SIGTERM which also breaks
    # out of a stalled read, so a stuck process is killed sooner
    _FFMPEG_EXIT_TIMEOUT = 10
else:
    POPEN_NEW_SESSION_ARGS = {"start_new_session": True}
    _FFMPEG_STDIN = sp.DEVNULL
    _FFMPEG_EXIT_TIMEOUT = 30


def _request_ffmpeg_exit(ffmpeg_process: sp.Popen[Any]) -> None:
    if IS_WINDOWS and ffmpeg_process.stdin is not None:
        try:
            ffmpeg_process.stdin.write(b"q")
            ffmpeg_process.stdin.flush()
            return
        except OSError:
            pass

    ffmpeg_process.terminate()


def stop_ffmpeg(ffmpeg_process: sp.Popen[Any], logger: logging.Logger):
    logger.info("Terminating the existing ffmpeg process...")
    _request_ffmpeg_exit(ffmpeg_process)
    try:
        logger.info("Waiting for ffmpeg to exit gracefully...")
        ffmpeg_process.communicate(timeout=_FFMPEG_EXIT_TIMEOUT)
        logger.info("FFmpeg has exited")
    except sp.TimeoutExpired:
        logger.info("FFmpeg didn't exit. Force killing...")
        ffmpeg_process.kill()
        ffmpeg_process.communicate()
        logger.info("FFmpeg has been killed")
    ffmpeg_process = None


def start_or_restart_ffmpeg(
    ffmpeg_cmd, logger, logpipe: LogPipe, frame_size=None, ffmpeg_process=None
) -> sp.Popen[Any]:
    if ffmpeg_process is not None:
        stop_ffmpeg(ffmpeg_process, logger)

    if frame_size is None:
        process = sp.Popen(
            ffmpeg_cmd,
            stdout=sp.DEVNULL,
            stderr=logpipe,
            stdin=_FFMPEG_STDIN,
            **POPEN_NEW_SESSION_ARGS,
        )
    else:
        process = sp.Popen(
            ffmpeg_cmd,
            stdout=sp.PIPE,
            stderr=logpipe,
            stdin=_FFMPEG_STDIN,
            bufsize=frame_size * 10,
            **POPEN_NEW_SESSION_ARGS,
        )
    return process


logger = logging.getLogger(__name__)


def inject_progress_flags(cmd: list[str]) -> list[str]:
    """Insert `-progress pipe:2 -nostats` immediately before the output path.

    `-progress pipe:2` writes structured key=value lines to stderr;
    `-nostats` suppresses the noisy default stats output. The output path
    is conventionally the last token in an FFmpeg argv.
    """
    if not cmd:
        return cmd
    return cmd[:-1] + ["-progress", "pipe:2", "-nostats", cmd[-1]]


def run_ffmpeg_with_progress(
    cmd: list[str],
    *,
    expected_duration_seconds: float,
    on_progress: Callable[[float], None] | None = None,
    stdin_payload: str | None = None,
    process_started: Callable[[sp.Popen], None] | None = None,
    use_low_priority: bool = True,
) -> tuple[int, str]:
    """Run an ffmpeg command, streaming progress via `-progress pipe:2`.

    Args:
        cmd: ffmpeg argv. Output path must be the last token.
        expected_duration_seconds: Duration of the expected output clip in
            seconds. Used to convert ffmpeg's `out_time_us` into a percent.
        on_progress: Optional callback invoked with a percent in [0, 100].
            Called once with 0.0 at start, again on each `out_time_us=`
            stderr line, and once with 100.0 on `progress=end`.
        stdin_payload: Optional string written to ffmpeg stdin (used by
            export for concat playlists).
        process_started: Optional callback invoked with the live `Popen`
            once spawned — lets callers store the ref for cancellation.
        use_low_priority: When True, prepend `nice -n PROCESS_PRIORITY_LOW`
            so concat doesn't starve detection.

    Returns:
        Tuple of `(returncode, captured_stderr)`. Stdout is left attached
        to the parent process to avoid buffer-full deadlocks.
    """
    full_cmd = inject_progress_flags(cmd)
    creationflags = 0
    if use_low_priority:
        if IS_WINDOWS:
            from frigate.util.windows import priority_class_for_nice

            creationflags = priority_class_for_nice(PROCESS_PRIORITY_LOW)
        else:
            full_cmd = ["nice", "-n", str(PROCESS_PRIORITY_LOW)] + full_cmd

    def emit(percent: float) -> None:
        if on_progress is None:
            return
        try:
            on_progress(max(0.0, min(100.0, percent)))
        except Exception:
            logger.exception("FFmpeg progress callback failed")

    emit(0.0)

    proc = sp.Popen(
        full_cmd,
        stdin=sp.PIPE if stdin_payload is not None else None,
        stderr=sp.PIPE,
        text=True,
        encoding="ascii",
        errors="replace",
        creationflags=creationflags,
    )
    if process_started is not None:
        try:
            process_started(proc)
        except Exception:
            logger.exception("FFmpeg process_started callback failed")

    if stdin_payload is not None and proc.stdin is not None:
        try:
            proc.stdin.write(stdin_payload)
        except (BrokenPipeError, OSError):
            pass
        finally:
            try:
                proc.stdin.close()
            except (BrokenPipeError, OSError):
                pass

    captured: list[str] = []
    if proc.stderr is not None:
        try:
            for raw_line in proc.stderr:
                captured.append(raw_line)
                line = raw_line.strip()
                if not line:
                    continue
                if line.startswith("out_time_us="):
                    if expected_duration_seconds <= 0:
                        continue
                    try:
                        out_time_us = int(line.split("=", 1)[1])
                    except (ValueError, IndexError):
                        continue
                    if out_time_us < 0:
                        continue
                    out_seconds = out_time_us / 1_000_000.0
                    emit((out_seconds / expected_duration_seconds) * 100.0)
                elif line == "progress=end":
                    emit(100.0)
                    break
        except Exception:
            logger.exception("Failed reading FFmpeg progress stream")

    proc.wait()

    if proc.stderr is not None:
        try:
            remaining = proc.stderr.read()
            if remaining:
                captured.append(remaining)
        except Exception:
            pass

    return proc.returncode or 0, "".join(captured)
