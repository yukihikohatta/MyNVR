"""Creates the go2rtc config file.

This is the Windows counterpart of
docker/main/rootfs/usr/local/go2rtc/create_config.py and of the HomeKit config
handling in the go2rtc service script. It runs in its own process, like in the
container, so the config is read fresh every time go2rtc starts. Messages are
printed to stdout, which the launcher writes to the go2rtc log.
"""

import json
import os
import sys
from typing import Any

from ruamel.yaml import YAML

from frigate.config.env import FRIGATE_ENV_VARS, substitute_frigate_vars
from frigate.const import BIRDSEYE_PIPE, CONFIG_DIR, GO2RTC_CONFIG_PATH
from frigate.ffmpeg_presets import parse_preset_hardware_acceleration_encode
from frigate.util.config import (
    find_config_file,
    is_valid_ffmpeg_path,
    resolve_ffmpeg_path,
)
from frigate.util.services import (
    apply_go2rtc_ffmpeg_config,
    is_go2rtc_arbitrary_exec_allowed,
    is_restricted_go2rtc_source,
)

HOMEKIT_CONFIG_PATH = f"{CONFIG_DIR}/go2rtc_homekit.yml"

# go2rtc listens on all interfaces by default. MyNVR only uses the API
# through loopback, and in Docker port 1984 is not published by default.
DEFAULT_API_LISTEN = "127.0.0.1:1984"

yaml = YAML()


class InvalidSubstitution(Exception):
    pass


def load_config() -> dict[str, Any]:
    config_file = find_config_file()

    try:
        with open(config_file, encoding="utf-8") as f:
            raw_config = f.read()
    except FileNotFoundError:
        return {}

    if config_file.endswith((".yaml", ".yml")):
        config = yaml.load(raw_config)
    elif config_file.endswith(".json"):
        config = json.loads(raw_config)
    else:
        config = None

    return config if isinstance(config, dict) else {}


def _format_stream(name: str, source: str, item: int | None = None) -> str | None:
    """Substitute FRIGATE_ variables, returning None for a restricted source."""
    try:
        formatted = source.format(**FRIGATE_ENV_VARS)
    except KeyError as e:
        print(
            "[ERROR] Invalid substitution found, see https://docs.frigate.video/configuration/restream#advanced-restream-configurations for more info."
        )
        raise InvalidSubstitution(str(e)) from e

    if is_restricted_go2rtc_source(formatted):
        where = f"Stream '{name}'" if item is None else f"Stream '{name}' item {item}"
        print(
            f"[ERROR] {where} uses a restricted source (echo/expr/exec or ${{VAR}}) which is disabled by default for security. "
            f"Set GO2RTC_ALLOW_ARBITRARY_EXEC=true to enable arbitrary exec sources."
        )
        return None

    return formatted


def build_go2rtc_config(config: dict[str, Any]) -> dict[str, Any]:
    go2rtc_config: dict[str, Any] = config.get("go2rtc") or {}

    # Need to enable CORS for go2rtc so the frigate integration / card work automatically
    if go2rtc_config.get("api") is None:
        go2rtc_config["api"] = {"origin": "*"}
    elif go2rtc_config["api"].get("origin") is None:
        go2rtc_config["api"]["origin"] = "*"

    if go2rtc_config["api"].get("listen") is None:
        go2rtc_config["api"]["listen"] = DEFAULT_API_LISTEN

    # we want to ensure that logs are easy to read
    if go2rtc_config.get("log") is None:
        go2rtc_config["log"] = {"format": "text"}
    elif go2rtc_config["log"].get("format") is None:
        go2rtc_config["log"]["format"] = "text"

    # ensure there is a default webrtc config
    if go2rtc_config.get("webrtc") is None:
        go2rtc_config["webrtc"] = {}

    if go2rtc_config["webrtc"].get("candidates") is None:
        default_candidates = []
        internal_candidate = os.environ.get("FRIGATE_GO2RTC_WEBRTC_CANDIDATE_INTERNAL")
        if internal_candidate is not None:
            default_candidates.append(internal_candidate)
        # should set default stun server so webrtc can work
        default_candidates.append("stun:8555")

        go2rtc_config["webrtc"]["candidates"] = default_candidates

    if (go2rtc_config.get("rtsp") or {}).get("username") is not None:
        go2rtc_config["rtsp"]["username"] = substitute_frigate_vars(
            go2rtc_config["rtsp"]["username"]
        )

    if (go2rtc_config.get("rtsp") or {}).get("password") is not None:
        go2rtc_config["rtsp"]["password"] = substitute_frigate_vars(
            go2rtc_config["rtsp"]["password"]
        )

    # ensure ffmpeg path is set correctly
    ffmpeg_config = config.get("ffmpeg") or {}
    path = ffmpeg_config.get("path", "default")
    if not is_valid_ffmpeg_path(path):
        print(
            "[ERROR] ffmpeg path contains spaces, quotes or shell characters, using the default ffmpeg instead."
        )
    ffmpeg_path = resolve_ffmpeg_path(path, "ffmpeg")

    for key in apply_go2rtc_ffmpeg_config(go2rtc_config, ffmpeg_path):
        print(
            f"[ERROR] go2rtc option '{key}' was ignored because it is disabled by default for security. "
            f"Set GO2RTC_ALLOW_ARBITRARY_EXEC=true to enable arbitrary exec."
        )

    streams = go2rtc_config.get("streams") or {}

    for name in list(streams):
        stream = streams[name]

        if isinstance(stream, str):
            formatted = _format_stream(name, stream)

            if formatted is None:
                del streams[name]
            else:
                streams[name] = formatted
        elif isinstance(stream, list):
            filtered = []

            for i, stream_item in enumerate(stream):
                formatted = _format_stream(name, str(stream_item), i + 1)

                if formatted is not None:
                    filtered.append(formatted)

            if filtered:
                streams[name] = filtered
            else:
                print(
                    f"[ERROR] Stream '{name}' was removed because all sources were restricted (echo/expr/exec or ${{VAR}}). "
                    f"Set GO2RTC_ALLOW_ARBITRARY_EXEC=true to enable arbitrary exec sources."
                )
                del streams[name]
        elif isinstance(stream, dict):
            # The map form lets go2rtc resolve the source recursively, which
            # can only be backed by an exec source
            if not is_go2rtc_arbitrary_exec_allowed():
                print(
                    f"[ERROR] Stream '{name}' uses a dynamic source format which is disabled by default for security. "
                    f"Set GO2RTC_ALLOW_ARBITRARY_EXEC=true to enable arbitrary exec sources."
                )
                del streams[name]

    # add birdseye restream stream if enabled
    birdseye = config.get("birdseye") or {}

    if birdseye.get("restream", False):
        # MyNVR serves the frames on a named pipe, which ffmpeg opens as a file
        ffmpeg_input = f"-f rawvideo -pix_fmt yuv420p -video_size {birdseye.get('width', 1280)}x{birdseye.get('height', 720)} -r 10 -i {BIRDSEYE_PIPE}"
        ffmpeg_cmd = f"exec:{parse_preset_hardware_acceleration_encode(ffmpeg_path, ffmpeg_config.get('hwaccel_args', ''), ffmpeg_input, '-rtsp_transport tcp -f rtsp {output}')}"
        streams["birdseye"] = ffmpeg_cmd

    if streams:
        go2rtc_config["streams"] = streams
    elif "streams" in go2rtc_config:
        del go2rtc_config["streams"]

    return go2rtc_config


def setup_homekit_config(config_path: str) -> None:
    """Keep only the homekit section of the config go2rtc writes back to."""
    if not os.path.isfile(config_path):
        print("[INFO] Creating empty config file for HomeKit...")
        open(config_path, "w").close()

    try:
        with open(config_path, encoding="utf-8") as f:
            homekit_config = yaml.load(f)
    except Exception:
        print("[WARNING] Failed to read the HomeKit config, skipping cleanup")
        return

    if isinstance(homekit_config, dict) and "homekit" in homekit_config:
        with open(config_path, "w", encoding="utf-8") as f:
            yaml.dump({"homekit": homekit_config["homekit"]}, f)
    else:
        open(config_path, "w").close()


def main() -> int:
    if os.path.isfile(GO2RTC_CONFIG_PATH):
        print("[INFO] Removing stale config from last run...")
        os.remove(GO2RTC_CONFIG_PATH)

    print("[INFO] Preparing new go2rtc config...")

    try:
        go2rtc_config = build_go2rtc_config(load_config())
    except InvalidSubstitution as e:
        print(f"[ERROR] {e}")
        return 1

    os.makedirs(os.path.dirname(GO2RTC_CONFIG_PATH), exist_ok=True)

    with open(GO2RTC_CONFIG_PATH, "w", encoding="utf-8") as f:
        yaml.dump(go2rtc_config, f)

    setup_homekit_config(HOMEKIT_CONFIG_PATH)
    return 0


if __name__ == "__main__":
    sys.exit(main())
