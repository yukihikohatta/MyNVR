"""GPU usage on Windows, from the performance counters that Task Manager uses.

Windows has no intel_gpu_top, DRM fdinfo or sysfs. Its GPU Engine counters
report how busy each engine of each adapter was for each process, and DXGI
names the adapters behind the LUIDs that the counters use.
"""

import ctypes
import logging
import re
import threading
import time
from collections.abc import Iterable
from ctypes import wintypes
from dataclasses import dataclass
from typing import Any

logger = logging.getLogger(__name__)

ENGINE_COUNTER = r"\GPU Engine(*)\Utilization Percentage"
DEDICATED_MEMORY_COUNTER = r"\GPU Adapter Memory(*)\Dedicated Usage"

# pid_1234_luid_0x00000000_0x0000CDDD_phys_0_eng_1_engtype_VideoDecode
ENGINE_INSTANCE = re.compile(
    r"pid_(\d+)_luid_(0x[0-9a-f]+_0x[0-9a-f]+)_phys_(\d+)_eng_(\d+)_engtype_(.*)",
    re.IGNORECASE,
)
# luid_0x00000000_0x0000CDDD_phys_0
MEMORY_INSTANCE = re.compile(r"luid_(0x[0-9a-f]+_0x[0-9a-f]+)_phys_\d+", re.IGNORECASE)

PCI_VENDORS = {0x8086: "intel", 0x1002: "amd", 0x1022: "amd", 0x10DE: "nvidia"}

DXGI_ERROR_NOT_FOUND = 0x887A0002
DXGI_ADAPTER_FLAG_SOFTWARE = 2


@dataclass(frozen=True)
class GpuAdapter:
    """A GPU at the DXGI adapter index that ffmpeg's -hwaccel_device uses."""

    index: int
    name: str
    vendor_id: int
    luid: str
    dedicated_memory: int
    software: bool
    device_id: int = 0

    @property
    def vendor(self) -> str | None:
        return PCI_VENDORS.get(self.vendor_id)


def luid_key(high: int, low: int) -> str:
    """Format a LUID the way the GPU counters write it in instance names."""
    return f"0x{high & 0xFFFFFFFF:08x}_0x{low & 0xFFFFFFFF:08x}"


class _Guid(ctypes.Structure):
    _fields_ = [
        ("Data1", wintypes.DWORD),
        ("Data2", wintypes.WORD),
        ("Data3", wintypes.WORD),
        ("Data4", ctypes.c_ubyte * 8),
    ]


class _Luid(ctypes.Structure):
    _fields_ = [("LowPart", wintypes.DWORD), ("HighPart", wintypes.LONG)]


class _AdapterDesc1(ctypes.Structure):
    """DXGI_ADAPTER_DESC1"""

    _fields_ = [
        ("Description", wintypes.WCHAR * 128),
        ("VendorId", wintypes.UINT),
        ("DeviceId", wintypes.UINT),
        ("SubSysId", wintypes.UINT),
        ("Revision", wintypes.UINT),
        ("DedicatedVideoMemory", ctypes.c_size_t),
        ("DedicatedSystemMemory", ctypes.c_size_t),
        ("SharedSystemMemory", ctypes.c_size_t),
        ("AdapterLuid", _Luid),
        ("Flags", wintypes.UINT),
    ]


IID_IDXGIFACTORY1 = _Guid(
    0x770AAE78,
    0xF26F,
    0x4DBA,
    (ctypes.c_ubyte * 8)(0xA8, 0x29, 0x25, 0x3C, 0x83, 0xD1, 0xB3, 0x87),
)

# vtable slots of IDXGIFactory1 and IDXGIAdapter1
_RELEASE = 2
_ENUM_ADAPTERS1 = 12
_GET_DESC1 = 10


def _com_method(obj: ctypes.c_void_p, slot: int, *argtypes: Any) -> Any:
    vtable = ctypes.cast(obj, ctypes.POINTER(ctypes.POINTER(ctypes.c_void_p))).contents
    return ctypes.WINFUNCTYPE(ctypes.c_long, ctypes.c_void_p, *argtypes)(vtable[slot])


def _release(obj: ctypes.c_void_p) -> None:
    _com_method(obj, _RELEASE)(obj)


def _check(hresult: int, call: str) -> None:
    if hresult < 0:
        raise OSError(f"{call} failed with 0x{hresult & 0xFFFFFFFF:08X}")


def list_adapters() -> list[GpuAdapter]:
    """List the GPUs in the order of their DXGI adapter index."""
    factory = ctypes.c_void_p()
    _check(
        ctypes.WinDLL("dxgi").CreateDXGIFactory1(
            ctypes.byref(IID_IDXGIFACTORY1), ctypes.byref(factory)
        ),
        "CreateDXGIFactory1",
    )
    adapters: list[GpuAdapter] = []

    try:
        enum_adapters = _com_method(
            factory, _ENUM_ADAPTERS1, wintypes.UINT, ctypes.POINTER(ctypes.c_void_p)
        )

        while True:
            adapter = ctypes.c_void_p()
            result = enum_adapters(factory, len(adapters), ctypes.byref(adapter))

            if result & 0xFFFFFFFF == DXGI_ERROR_NOT_FOUND:
                break

            _check(result, "EnumAdapters1")

            try:
                desc = _AdapterDesc1()
                _check(
                    _com_method(adapter, _GET_DESC1, ctypes.POINTER(_AdapterDesc1))(
                        adapter, ctypes.byref(desc)
                    ),
                    "GetDesc1",
                )
            finally:
                _release(adapter)

            adapters.append(
                GpuAdapter(
                    index=len(adapters),
                    name=desc.Description,
                    vendor_id=desc.VendorId,
                    luid=luid_key(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
                    dedicated_memory=desc.DedicatedVideoMemory,
                    software=bool(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE),
                    device_id=desc.DeviceId,
                )
            )
    finally:
        _release(factory)

    return adapters


# the ffmpeg presets that decode on each vendor's GPUs
DECODING_PRESETS = {
    "intel": "preset-d3d11va, preset-intel-qsv-h264, preset-intel-qsv-h265",
    "nvidia": "preset-d3d11va, preset-nvidia",
}


def describe_adapters(adapters: Iterable[GpuAdapter]) -> str:
    """Describe the GPUs for the hardware info that shows vainfo on Linux."""
    lines: list[str] = []

    for adapter in adapters:
        if adapter.software:
            lines.append(f"GPU {adapter.index}: {adapter.name} (software renderer)")
            continue

        lines += [
            f"GPU {adapter.index}: {adapter.name}",
            f"  Vendor: {adapter.vendor or 'other'} (0x{adapter.vendor_id:04x}), "
            f"device 0x{adapter.device_id:04x}",
            f"  Dedicated memory: {adapter.dedicated_memory // 2**20} MB",
            f"  Decoding presets: {DECODING_PRESETS.get(adapter.vendor or '', 'preset-d3d11va')}",
        ]

    lines += ["", "ffmpeg.gpu selects the GPU by the index shown here."]
    return "\n".join(lines)


def _engine_pool(engine_type: str) -> str | None:
    """The stats field an engine type counts toward."""
    engine_type = engine_type.lower()

    if "encode" in engine_type:
        return "enc"

    # AMD names its video engine VideoCodec
    if (
        "decode" in engine_type
        or "videoprocessing" in engine_type
        or "codec" in engine_type
    ):
        return "dec"

    if "3d" in engine_type or "compute" in engine_type or "cuda" in engine_type:
        return "compute"

    return None


def _percent(value: float) -> str:
    return f"{round(min(100.0, value), 2)}%"


def summarize_usage(
    adapters: Iterable[GpuAdapter],
    engine_values: dict[str, float],
    memory_values: dict[str, int],
) -> dict[str, dict[str, Any]]:
    """Turn GPU counter values into stats in the format of the Intel GPU stats.

    An engine is as busy as the sum of the processes using it, and a field
    reports its busiest engine. The overall usage is that of the busiest
    engine, as Task Manager shows it.
    """
    engines: dict[str, dict[tuple[str, str, str], float]] = {}

    for instance, value in engine_values.items():
        match = ENGINE_INSTANCE.match(instance)

        if match is None:
            continue

        _, luid, phys, engine, engine_type = match.groups()
        busy = engines.setdefault(luid.lower(), {})
        key = (phys, engine, engine_type)
        busy[key] = busy.get(key, 0.0) + value

    memory: dict[str, int] = {}

    for instance, value in memory_values.items():
        match = MEMORY_INSTANCE.match(instance)

        if match is not None:
            luid = match.group(1).lower()
            memory[luid] = memory.get(luid, 0) + value

    results: dict[str, dict[str, Any]] = {}

    for adapter in adapters:
        busy = engines.get(adapter.luid, {})
        pools: dict[str, float] = {}

        for (_, _, engine_type), value in busy.items():
            pool = _engine_pool(engine_type)

            if pool is not None:
                pools[pool] = max(pools.get(pool, 0.0), value)

        if adapter.vendor != "intel" and adapter.dedicated_memory > 0:
            mem = _percent(memory.get(adapter.luid, 0) / adapter.dedicated_memory * 100)
        else:
            # integrated GPUs use shared system memory, like on Linux
            mem = "-%"

        entry: dict[str, Any] = {
            "name": adapter.name,
            "gpu": _percent(max(busy.values(), default=0.0)),
            "mem": mem,
            "compute": _percent(pools.get("compute", 0.0)),
            "dec": _percent(pools.get("dec", 0.0)),
        }

        if "enc" in pools:
            entry["enc"] = _percent(pools["enc"])

        if adapter.vendor is not None:
            entry["vendor"] = adapter.vendor

        results[str(adapter.index)] = entry

    return results


class _CounterSampler:
    """Keeps the counter query open, so a sample covers the time since the last."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._query: Any = None
        self._counters: tuple[Any, Any] | None = None

    def sample(self) -> tuple[dict[str, float], dict[str, int]]:
        import win32pdh

        with self._lock:
            if self._query is None:
                query = win32pdh.OpenQuery()

                try:
                    counters = (
                        win32pdh.AddEnglishCounter(query, ENGINE_COUNTER),
                        win32pdh.AddEnglishCounter(query, DEDICATED_MEMORY_COUNTER),
                    )
                    win32pdh.CollectQueryData(query)
                except Exception:
                    win32pdh.CloseQuery(query)
                    raise

                self._query = query
                self._counters = counters
                # utilization is a rate, which takes two samples
                time.sleep(1)

            assert self._counters is not None
            win32pdh.CollectQueryData(self._query)
            engine_counter, memory_counter = self._counters

            return (
                _counter_values(engine_counter, win32pdh.PDH_FMT_DOUBLE),
                _counter_values(memory_counter, win32pdh.PDH_FMT_LARGE),
            )


def _counter_values(counter: Any, value_format: int) -> dict[str, Any]:
    import pywintypes
    import win32pdh

    try:
        return win32pdh.GetFormattedCounterArray(counter, value_format)
    except pywintypes.error as e:
        # there are no instances while no process uses a GPU
        logger.debug("No GPU counter values: %s", e)
        return {}


_sampler = _CounterSampler()
_adapters: list[GpuAdapter] | None = None


def get_windows_gpu_stats(
    adapter_indexes: Iterable[int],
) -> dict[str, dict[str, Any]] | None:
    """Usage of the GPUs at these DXGI adapter indexes, keyed by the index.

    Returns None when no such GPU exists or its usage cannot be read.
    """
    import pywintypes

    global _adapters

    try:
        if _adapters is None:
            _adapters = list_adapters()

        engine_values, memory_values = _sampler.sample()
    except (OSError, pywintypes.error) as e:
        logger.warning("Unable to read the GPU usage: %s", e)
        return None

    indexes = set(adapter_indexes)
    adapters = [a for a in _adapters if a.index in indexes and not a.software]

    if not adapters:
        logger.warning("No GPU found at adapter index %s", sorted(indexes))
        return None

    return summarize_usage(adapters, engine_values, memory_values)
