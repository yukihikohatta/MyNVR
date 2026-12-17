import os
import re
import sys

IS_WINDOWS = sys.platform == "win32"


def _windows_dir(env_var: str, default: str) -> str:
    """Resolve a Windows directory from an env var as an absolute path.

    Forward slashes are used so that paths built with f-strings, which is how
    most of MyNVR joins paths, match paths built with os.path.join after
    normalize_path().
    """
    return os.path.abspath(os.environ.get(env_var) or default).replace("\\", "/")


if IS_WINDOWS:
    # There is no container filesystem on Windows, so the directories that are
    # volume mounts in Docker are configured with environment variables. The
    # Windows launcher (windows/frigate_win) sets these for every service.
    INSTALL_DIR = _windows_dir(
        "FRIGATE_INSTALL_DIR", os.path.dirname(os.path.dirname(__file__))
    )
    DATA_DIR = _windows_dir(
        "FRIGATE_DATA_DIR",
        os.path.join(os.environ.get("PROGRAMDATA", "C:/ProgramData"), "MyNVR"),
    )
    CONFIG_DIR = _windows_dir("FRIGATE_CONFIG_DIR", f"{DATA_DIR}/config")
    BASE_DIR = _windows_dir("FRIGATE_MEDIA_DIR", f"{DATA_DIR}/media")
    CACHE_DIR = _windows_dir("FRIGATE_CACHE_DIR", f"{DATA_DIR}/cache")
    # stands in for /dev/shm: logs, the generated go2rtc config and state files
    SHM_DIR = _windows_dir("FRIGATE_SHM_DIR", f"{DATA_DIR}/shm")
    # the container image ships its models and labelmaps at the filesystem root
    BUNDLED_MODEL_DIR = _windows_dir(
        "FRIGATE_MODEL_DIR", f"{INSTALL_DIR}/windows/models"
    )
    FFMPEG_DIR = _windows_dir("FRIGATE_FFMPEG_DIR", f"{INSTALL_DIR}/windows/bin/ffmpeg")
    # birdseye restream frames are passed to go2rtc's ffmpeg through a named pipe
    BIRDSEYE_PIPE = r"\\.\pipe\frigate-birdseye"
else:
    INSTALL_DIR = "/opt/frigate"
    CONFIG_DIR = "/config"
    BASE_DIR = "/media/frigate"
    CACHE_DIR = "/tmp/cache"
    SHM_DIR = "/dev/shm"
    BUNDLED_MODEL_DIR = ""
    FFMPEG_DIR = ""
    BIRDSEYE_PIPE = "/tmp/cache/birdseye"

DEFAULT_DB_PATH = f"{CONFIG_DIR}/frigate.db"
MODEL_CACHE_DIR = f"{CONFIG_DIR}/model_cache"
CLIPS_DIR = f"{BASE_DIR}/clips"
EXPORT_DIR = f"{BASE_DIR}/exports"
FACE_DIR = f"{CLIPS_DIR}/faces"
THUMB_DIR = f"{CLIPS_DIR}/thumbs"
RECORD_DIR = f"{BASE_DIR}/recordings"
TRIGGER_DIR = f"{CLIPS_DIR}/triggers"
LOG_DIR = f"{SHM_DIR}/logs"
GO2RTC_CONFIG_PATH = f"{SHM_DIR}/go2rtc.yaml"
STOPPING_FLAG_PATH = f"{SHM_DIR}/.frigate-is-stopping"
REPLAY_CAMERA_PREFIX = "_replay_"


def normalize_path(path: str) -> str:
    """Return a path in the canonical form used for stored and compared paths.

    On Windows os.path.join and os.walk produce backslashes while MyNVR's
    constants and f-string joins use forward slashes, so paths are converted to
    forward slashes before they are saved or compared. A no-op elsewhere.
    """
    return path.replace("\\", "/") if IS_WINDOWS else path


def join_path(*parts: str) -> str:
    """os.path.join that returns the canonical form of normalize_path."""
    return normalize_path(os.path.join(*parts))


# ffmpeg input for a playlist written to its stdin; /dev/stdin is Linux only
FFMPEG_STDIN_INPUT = "pipe:0" if IS_WINDOWS else "/dev/stdin"


def bundled_model_path(path: str) -> str:
    """Map a bundled model path from the container image to this install.

    Configs and docs refer to bundled files at the container root, such as
    /cpu_model.tflite or /openvino-model/ssdlite_mobilenet_v2.xml. On Windows
    those files live in BUNDLED_MODEL_DIR instead.
    """
    if IS_WINDOWS and path.startswith("/") and not os.path.exists(path):
        candidate = f"{BUNDLED_MODEL_DIR}{path}"
        if os.path.exists(candidate):
            return candidate
    return path


# Internal ZMQ endpoints. The libzmq builds bundled with pyzmq for Windows do
# not support the ipc:// transport, so loopback TCP ports are used there.
ZMQ_TCP_BASE_PORT = int(os.environ.get("FRIGATE_ZMQ_BASE_PORT", "5550"))
ZMQ_ENDPOINT_NAMES = (
    "comms",
    "config",
    "embeddings",
    "detector_pub",
    "detector_sub",
    "proxy_pub",
    "proxy_sub",
    "zmq_detector",
)


def zmq_endpoint(name: str) -> str:
    """Return the address of an internal ZMQ endpoint."""
    if IS_WINDOWS:
        return f"tcp://127.0.0.1:{ZMQ_TCP_BASE_PORT + ZMQ_ENDPOINT_NAMES.index(name)}"
    return f"ipc://{CACHE_DIR}/{name}"


REPLAY_DIR = f"{CLIPS_DIR}/replay"
PLUS_ENV_VAR = "PLUS_API_KEY"
PLUS_API_HOST = "https://api.frigate.video"

SHM_FRAMES_VAR = "SHM_MAX_FRAMES"

REDACTED_CREDENTIAL_SENTINEL = "__FRIGATE_SAVED_CREDENTIAL__"

# Attribute & Object constants

DEFAULT_ATTRIBUTE_LABEL_MAP = {
    "person": ["amazon", "face"],
    "car": [
        "amazon",
        "an_post",
        "canada_post",
        "dhl",
        "dpd",
        "fedex",
        "gls",
        "license_plate",
        "nzpost",
        "postnl",
        "postnord",
        "purolator",
        "royal_mail",
        "ups",
        "usps",
    ],
    "truck": ["license_plate"],
    "garbage_truck": ["license_plate"],
    "motorcycle": ["license_plate"],
    "bus": ["license_plate"],
    "school_bus": ["license_plate"],
}
ATTRIBUTE_LABEL_DISPLAY_MAP = {
    "amazon": "Amazon",
    "an_post": "An Post",
    "canada_post": "Canada Post",
    "dhl": "DHL",
    "dpd": "DPD",
    "fedex": "FedEx",
    "gls": "GLS",
    "nzpost": "NZ Post",
    "postnl": "PostNL",
    "postnord": "PostNord",
    "purolator": "Purolator",
    "royal_mail": "Royal Mail",
    "ups": "UPS",
    "usps": "USPS",
}
LABEL_CONSOLIDATION_MAP = {
    "car": 0.8,
    "face": 0.5,
}
LABEL_CONSOLIDATION_DEFAULT = 0.9
LABEL_NMS_MAP = {
    "car": 0.6,
}
LABEL_NMS_DEFAULT = 0.4

# Audio constants

AUDIO_DURATION = 0.975
AUDIO_FORMAT = "s16le"
AUDIO_MAX_BIT_RANGE = 32768.0
AUDIO_SAMPLE_RATE = 16000
AUDIO_MIN_CONFIDENCE = 0.5

# DB constants

MAX_WAL_SIZE = 10  # MB

# Ffmpeg constants

DEFAULT_FFMPEG_VERSION = os.environ.get("DEFAULT_FFMPEG_VERSION", "")
INCLUDED_FFMPEG_VERSIONS = os.environ.get("INCLUDED_FFMPEG_VERSIONS", "").split(":")
LIBAVFORMAT_VERSION_MAJOR = int(os.environ.get("LIBAVFORMAT_VERSION_MAJOR", "59"))
FFMPEG_HWACCEL_NVIDIA = "preset-nvidia"
FFMPEG_HWACCEL_VAAPI = "preset-vaapi"
FFMPEG_HWACCEL_VULKAN = "preset-vulkan"
FFMPEG_HWACCEL_RKMPP = "preset-rkmpp"
FFMPEG_HWACCEL_AMF = "preset-amd-amf"
FFMPEG_HWACCEL_D3D11VA = "preset-d3d11va"
FFMPEG_HVC1_ARGS = ["-tag:v", "hvc1"]

# RKNN constants
SUPPORTED_RK_SOCS = ["rk3562", "rk3566", "rk3568", "rk3576", "rk3588"]

# Regex constants

REGEX_CAMERA_NAME = r"^[a-zA-Z0-9_-]+$"
REGEX_RTSP_CAMERA_USER_PASS = r":\/\/[a-zA-Z0-9_-]+:[\S]+@"
REGEX_HTTP_CAMERA_USER_PASS = r"user=[a-zA-Z0-9_-]+&password=[\S]+"
REGEX_JSON = re.compile(r"^\s*\{")

# Known Driver Names

DRIVER_ENV_VAR = "LIBVA_DRIVER_NAME"
DRIVER_AMD = "radeonsi"
DRIVER_INTEL_i965 = "i965"
DRIVER_INTEL_iHD = "iHD"

# Preview Values

PREVIEW_FRAME_TYPE = "webp"

# Record Values

CACHE_SEGMENT_FORMAT = "%Y%m%d%H%M%S%z"
MAX_PRE_CAPTURE = 60
MAX_SEGMENT_DURATION = 600
MAX_SEGMENTS_IN_CACHE = 6
MAX_PLAYLIST_SECONDS = 7200  # support 2 hour segments for a single playlist to account for cameras with inconsistent segment times

# Internal Comms Topics

INSERT_MANY_RECORDINGS = "insert_many_recordings"
INSERT_PREVIEW = "insert_preview"
REQUEST_REGION_GRID = "request_region_grid"
UPSERT_REVIEW_SEGMENT = "upsert_review_segment"
CLEAR_ONGOING_REVIEW_SEGMENTS = "clear_ongoing_review_segments"
UPDATE_CAMERA_ACTIVITY = "update_camera_activity"
UPDATE_AUDIO_ACTIVITY = "update_audio_activity"
EXPIRE_AUDIO_ACTIVITY = "expire_audio_activity"
UPDATE_AUDIO_TRANSCRIPTION_STATE = "update_audio_transcription_state"
UPDATE_EVENT_DESCRIPTION = "update_event_description"
UPDATE_REVIEW_DESCRIPTION = "update_review_description"
UPDATE_MODEL_STATE = "update_model_state"
UPDATE_EMBEDDINGS_REINDEX_PROGRESS = "handle_embeddings_reindex_progress"
UPDATE_BIRDSEYE_LAYOUT = "update_birdseye_layout"
UPDATE_JOB_STATE = "update_job_state"
NOTIFICATION_TEST = "notification_test"

# IO Nice Values

PROCESS_PRIORITY_HIGH = 0
PROCESS_PRIORITY_MED = 10
PROCESS_PRIORITY_LOW = 19

# Stats Values

FREQUENCY_STATS_POINTS = 15

# Autotracking

AUTOTRACKING_MAX_AREA_RATIO = 0.6
AUTOTRACKING_MOTION_MIN_DISTANCE = 20
AUTOTRACKING_MOTION_MAX_POINTS = 500
AUTOTRACKING_MAX_MOVE_METRICS = 500
AUTOTRACKING_ZOOM_OUT_HYSTERESIS = 1.1
AUTOTRACKING_ZOOM_IN_HYSTERESIS = 0.95
AUTOTRACKING_ZOOM_EDGE_THRESHOLD = 0.05

# Auth

JWT_SECRET_ENV_VAR = "FRIGATE_JWT_SECRET"
PASSWORD_HASH_ALGORITHM = "pbkdf2_sha256"

# Queues

FAST_QUEUE_TIMEOUT = 0.00001  # seconds
