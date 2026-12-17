"""Runs MyNVR natively on Windows.

In the container image s6-overlay supervises MyNVR, go2rtc and nginx. This
package provides the Windows equivalents: a launcher that supervises the
services, and a gateway that serves the web UI, proxies the API and streams,
checks authentication and generates HLS playlists for recordings like nginx
with the vod module does.
"""
