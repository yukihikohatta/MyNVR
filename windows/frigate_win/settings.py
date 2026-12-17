"""Settings for the gateway, read from the MyNVR config file.

This is the Windows counterpart of
docker/main/rootfs/usr/local/nginx/get_nginx_settings.py.
"""

import json
import logging
import os
from dataclasses import dataclass
from typing import Any

from ruamel.yaml import YAML

from frigate.const import CONFIG_DIR, DATA_DIR, INSTALL_DIR

logger = logging.getLogger(__name__)

DEFAULT_INTERNAL_PORT = 5000
DEFAULT_EXTERNAL_PORT = 8971


def find_config_file() -> str:
    """Return the config file path like frigate.util.config.find_config_file.

    Reimplemented so the launcher and the gateway do not have to import
    frigate.util.config, which loads OpenCV and other heavy modules.
    """
    config_path = os.environ.get("CONFIG_FILE", f"{CONFIG_DIR}/config.yml")

    if not os.path.isfile(config_path):
        config_path = config_path.replace("yml", "yaml")

    return config_path


def load_config() -> dict[str, Any]:
    """Read the MyNVR config file without validating it."""
    config_file = find_config_file()

    try:
        with open(config_file, encoding="utf-8") as f:
            raw_config = f.read()
    except FileNotFoundError:
        return {}

    try:
        if config_file.endswith((".yaml", ".yml")):
            config = YAML().load(raw_config)
        elif config_file.endswith(".json"):
            config = json.loads(raw_config)
        else:
            config = None
    except Exception as e:
        # MyNVR reports config errors itself, the defaults keep the UI
        # reachable so the config can be fixed in the editor
        logger.warning("Unable to parse %s, using default settings: %s", config_file, e)
        return {}

    return config if isinstance(config, dict) else {}


@dataclass(frozen=True)
class Listener:
    """A port the gateway serves, with the addresses it binds."""

    port: int
    hosts: list[str]
    tls: bool
    internal: bool


@dataclass(frozen=True)
class GatewaySettings:
    tls_enabled: bool
    ipv6_enabled: bool
    internal_port: int
    external_port: int
    listeners: list[Listener]
    base_path: str
    web_dir: str
    cert_dir: str
    acme_dir: str

    @property
    def web_ui_url(self) -> str:
        """The address of the web UI on this computer."""
        scheme = "https" if self.tls_enabled else "http"
        return f"{scheme}://localhost:{self.external_port}{self.base_path}"


def _split_listen(value: Any, default_port: int) -> tuple[str | None, int]:
    """Split a listen setting, an int port or an "ip:port" string."""
    if isinstance(value, bool) or value is None:
        return None, default_port

    if isinstance(value, int):
        return None, value

    text = str(value).strip()
    host, sep, port = text.rpartition(":")

    if not sep:
        return None, int(text)

    host = host.strip("[]")
    return host or None, int(port)


def _is_loopback(host: str) -> bool:
    return host == "localhost" or host.startswith("127.") or host == "::1"


def read_gateway_settings(config: dict[str, Any] | None = None) -> GatewaySettings:
    if config is None:
        config = load_config()

    tls_config = config.get("tls") or {}
    tls_enabled = bool(tls_config.get("enabled", True))

    networking = config.get("networking") or {}
    ipv6_enabled = bool((networking.get("ipv6") or {}).get("enabled", False))
    listen = networking.get("listen") or {}

    internal_host, internal_port = _split_listen(
        listen.get("internal", DEFAULT_INTERNAL_PORT), DEFAULT_INTERNAL_PORT
    )
    external_host, external_port = _split_listen(
        listen.get("external", DEFAULT_EXTERNAL_PORT), DEFAULT_EXTERNAL_PORT
    )

    # In Docker the unauthenticated internal port is only reachable when it is
    # published, so here it is bound to loopback unless an address is given
    internal_hosts = [internal_host or "127.0.0.1"]
    external_hosts = [external_host or "0.0.0.0"]

    if ipv6_enabled:
        internal_hosts.append("::1" if _is_loopback(internal_hosts[0]) else "::")
        external_hosts.append("::1" if _is_loopback(external_hosts[0]) else "::")

    listeners = [
        Listener(internal_port, internal_hosts, tls=False, internal=True),
        Listener(external_port, external_hosts, tls=tls_enabled, internal=False),
    ]

    cert_dir = os.environ.get("FRIGATE_CERT_DIR") or f"{DATA_DIR}/certs"

    return GatewaySettings(
        tls_enabled=tls_enabled,
        ipv6_enabled=ipv6_enabled,
        internal_port=internal_port,
        external_port=external_port,
        listeners=listeners,
        base_path=os.environ.get("FRIGATE_BASE_PATH", "").rstrip("/"),
        web_dir=os.environ.get("FRIGATE_WEB_DIR") or f"{INSTALL_DIR}/web/dist",
        cert_dir=cert_dir.replace("\\", "/"),
        acme_dir=f"{cert_dir}/www".replace("\\", "/"),
    )
