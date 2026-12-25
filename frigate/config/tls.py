from pydantic import Field

from .base import FrigateBaseModel

__all__ = ["TlsConfig"]


class TlsConfig(FrigateBaseModel):
    enabled: bool = Field(
        default=True,
        title="Enable TLS",
        description="Enable TLS for MyNVR's web UI and API on the configured TLS port.",
    )
