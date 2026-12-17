"""Tests for the GPU usage stats on Windows."""

import unittest
from unittest.mock import patch

from frigate.const import IS_WINDOWS

INTEL_LUID = "0x00000000_0x0000abcd"
NVIDIA_LUID = "0x00000000_0x00001234"


def _engine(pid: int, luid: str, engine: int, engine_type: str) -> str:
    return f"pid_{pid}_luid_{luid.upper().replace('0X', '0x')}_phys_0_eng_{engine}_engtype_{engine_type}"


@unittest.skipUnless(IS_WINDOWS, "GPU counters are only read on Windows")
class TestWindowsGpuStats(unittest.TestCase):
    def setUp(self) -> None:
        # imported here because the module uses Windows only ctypes APIs
        from frigate.stats import windows_gpu

        self.windows_gpu = windows_gpu
        self.intel = windows_gpu.GpuAdapter(
            index=0,
            name="Intel(R) UHD Graphics 770",
            vendor_id=0x8086,
            luid=INTEL_LUID,
            dedicated_memory=128 * 2**20,
            software=False,
        )
        self.nvidia = windows_gpu.GpuAdapter(
            index=1,
            name="NVIDIA GeForce RTX 3060",
            vendor_id=0x10DE,
            luid=NVIDIA_LUID,
            dedicated_memory=12 * 2**30,
            software=False,
        )

    def test_engines_add_up_processes_and_report_the_busiest(self) -> None:
        engines = {
            _engine(10, INTEL_LUID, 0, "3D"): 10.0,
            _engine(11, INTEL_LUID, 0, "3D"): 15.0,
            _engine(10, INTEL_LUID, 1, "VideoDecode"): 30.0,
            _engine(11, INTEL_LUID, 4, "VideoDecode"): 5.0,
            _engine(12, INTEL_LUID, 2, "Copy"): 40.0,
            # another GPU
            _engine(10, NVIDIA_LUID, 0, "3D"): 99.0,
        }

        stats = self.windows_gpu.summarize_usage([self.intel], engines, {})

        self.assertEqual(
            stats,
            {
                "0": {
                    "name": "Intel(R) UHD Graphics 770",
                    "vendor": "intel",
                    "gpu": "40.0%",
                    "mem": "-%",
                    "compute": "25.0%",
                    "dec": "30.0%",
                }
            },
        )

    def test_discrete_gpu_reports_memory_and_encoding(self) -> None:
        engines = {
            _engine(20, NVIDIA_LUID, 0, "3D"): 5.0,
            _engine(20, NVIDIA_LUID, 5, "VideoDecode"): 10.0,
            _engine(21, NVIDIA_LUID, 6, "VideoEncode"): 20.0,
        }
        memory = {f"luid_{NVIDIA_LUID}_phys_0": 3 * 2**30}

        stats = self.windows_gpu.summarize_usage([self.nvidia], engines, memory)

        self.assertEqual(
            stats["1"],
            {
                "name": "NVIDIA GeForce RTX 3060",
                "vendor": "nvidia",
                "gpu": "20.0%",
                "mem": "25.0%",
                "compute": "5.0%",
                "dec": "10.0%",
                "enc": "20.0%",
            },
        )

    def test_idle_gpu_and_unknown_vendor(self) -> None:
        adapter = self.windows_gpu.GpuAdapter(
            index=2,
            name="Virtual GPU",
            vendor_id=0x1234,
            luid="0x00000000_0x00005678",
            dedicated_memory=0,
            software=False,
        )

        stats = self.windows_gpu.summarize_usage([adapter], {}, {})

        self.assertEqual(
            stats["2"],
            {
                "name": "Virtual GPU",
                "gpu": "0.0%",
                "mem": "-%",
                "compute": "0.0%",
                "dec": "0.0%",
            },
        )

    def test_engine_usage_is_capped(self) -> None:
        engines = {
            _engine(30, INTEL_LUID, 1, "VideoDecode"): 70.0,
            _engine(31, INTEL_LUID, 1, "VideoDecode"): 60.0,
        }

        stats = self.windows_gpu.summarize_usage([self.intel], engines, {})

        self.assertEqual(stats["0"]["dec"], "100.0%")
        self.assertEqual(stats["0"]["gpu"], "100.0%")

    def test_hardware_info_describes_the_gpus(self) -> None:
        software = self.windows_gpu.GpuAdapter(
            index=2,
            name="Microsoft Basic Render Driver",
            vendor_id=0x1414,
            luid="0x00000000_0x00009999",
            dedicated_memory=0,
            software=True,
        )

        text = self.windows_gpu.describe_adapters([self.intel, software])

        self.assertIn("GPU 0: Intel(R) UHD Graphics 770", text)
        self.assertIn("Dedicated memory: 128 MB", text)
        self.assertIn("preset-intel-qsv-h264", text)
        self.assertIn("GPU 2: Microsoft Basic Render Driver (software renderer)", text)

    def test_hardware_info_survives_the_api_decoding(self) -> None:
        from frigate.util.services import vainfo_hwaccel

        adapter = self.windows_gpu.GpuAdapter(
            index=0,
            name="Radeon™ Graphics \\ Test",
            vendor_id=0x1002,
            luid="0x00000000_0x00004321",
            dedicated_memory=512 * 2**20,
            software=False,
        )

        with patch.object(self.windows_gpu, "list_adapters", return_value=[adapter]):
            result = vainfo_hwaccel()

        self.assertEqual(result.returncode, 0)
        # the vainfo endpoint decodes the output like this
        self.assertIn(
            "GPU 0: Radeon™ Graphics \\ Test",
            result.stdout.decode("unicode_escape"),
        )

    def test_luid_key_matches_counter_instances(self) -> None:
        self.assertEqual(self.windows_gpu.luid_key(0, 0xCDDD), "0x00000000_0x0000cddd")
        self.assertEqual(self.windows_gpu.luid_key(-1, 1), "0xffffffff_0x00000001")


if __name__ == "__main__":
    unittest.main()
