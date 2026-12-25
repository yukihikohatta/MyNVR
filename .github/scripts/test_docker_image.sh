#!/bin/bash
# Tests a Docker image of MyNVR before it is published. MyNVR has to detect,
# record, play back and export a simulated camera, ask for a login on the port
# that other computers use, and stop cleanly.
#
# Usage: test_docker_image.sh <image> [name in the title of the web UI]

set -euo pipefail

image=$1
name=${2:-MyNVR}
ui=http://127.0.0.1:5000
outside=https://127.0.0.1:8971
ffmpeg=/usr/lib/ffmpeg/8.0/bin

cleanup() {
    local status=$?

    if ((status != 0)); then
        echo "::group::Logs of the containers"
        docker logs --tail 300 test-nvr 2>&1 | grep -vi password || true
        docker logs --tail 50 test-camera 2>&1 || true
        echo "::endgroup::"
    fi

    docker rm -f test-nvr test-camera >/dev/null 2>&1 || true
    docker volume rm test-config >/dev/null 2>&1 || true
    docker network rm test-net >/dev/null 2>&1 || true
}
trap cleanup EXIT

# wait_for <seconds> <what> <command>: until the command succeeds
wait_for() {
    local limit=$1 what=$2 start=$SECONDS
    shift 2

    until "$@"; do
        if ((SECONDS - start > limit)); then
            echo "FAILED: no $what after ${limit}s"
            return 1
        fi

        sleep 2
    done

    echo "ok: $what after $((SECONDS - start))s"
}

# expect <wanted> <actual> <what>
expect() {
    if [[ "$1" != "$2" ]]; then
        echo "FAILED: $3: expected $1, got $2"
        return 1
    fi

    echo "ok: $3"
}

# The HTTP status of a request
status() {
    curl -ks -m 10 -o /dev/null -w '%{http_code}' "$@" || true
}

# How many video frames ffprobe decodes from a URL
frames() {
    docker exec test-nvr "$ffmpeg/ffprobe" -v error -select_streams v:0 \
        -count_frames -show_entries stream=nb_read_frames -of csv=p=0 "$1" |
        awk -F, 'NR == 1 { print $1 + 0 }'
}

# expect_frames <what> <url>: at least 15 seconds of the 10 fps camera
expect_frames() {
    local count
    count=$(frames "$2")

    if ((count < 150)); then
        echo "FAILED: $1 has only $count frames"
        return 1
    fi

    echo "ok: $1 has $count frames"
}

docker network create test-net >/dev/null

# the simulated camera: a moving test picture over RTSP
docker run -d --name test-camera --network test-net \
    --entrypoint /usr/local/go2rtc/bin/go2rtc "$image" \
    -config "{\"streams\": {\"test\": \"exec:$ffmpeg/ffmpeg -hide_banner -v error -re -f lavfi -i testsrc2=size=1280x720:rate=10 -c:v libx264 -preset ultrafast -tune zerolatency -g 20 -pix_fmt yuv420p -rtsp_transport tcp -f rtsp {output}\"}}" \
    >/dev/null

docker run --rm -i -v test-config:/config --entrypoint tee "$image" \
    /config/config.yml >/dev/null <<'CONFIG'
mqtt:
  enabled: false
detectors:
  ov:
    type: openvino
    device: CPU
model:
  width: 300
  height: 300
  input_tensor: nhwc
  input_pixel_format: bgr
  path: /openvino-model/ssdlite_mobilenet_v2.xml
  labelmap_path: /openvino-model/coco_91cl_bkgr.txt
record:
  enabled: true
  continuous:
    days: 1
go2rtc:
  streams:
    test:
      - rtsp://test-camera:8554/test
cameras:
  test:
    ffmpeg:
      inputs:
        - path: rtsp://127.0.0.1:8554/test
          input_args: preset-rtsp-restream
          roles:
            - detect
            - record
    detect:
      enabled: true
      width: 1280
      height: 720
      fps: 5
CONFIG

started=$(date +%s)
docker run -d --name test-nvr --network test-net --shm-size 256m \
    -v test-config:/config \
    -p 127.0.0.1:5000:5000 -p 127.0.0.1:8971:8971 \
    "$image" >/dev/null

healthy() {
    [[ $(docker inspect -f '{{.State.Health.Status}}' test-nvr) == healthy ]]
}

camera_runs() {
    curl -fs "$ui/api/stats" |
        jq -e '.cameras.test | .camera_fps > 4 and .process_fps > 4' >/dev/null
}

detector_runs() {
    curl -fs "$ui/api/stats" | jq -e '.cameras.test.detection_fps > 0' >/dev/null
}

recordings() {
    curl -fs "$ui/api/test/recordings?after=$started&before=$(date +%s)"
}

recorded() {
    recordings | jq -e 'map(.duration) | add >= 20' >/dev/null
}

wait_for 240 "healthy container" healthy
echo "version: $(curl -fs "$ui/api/version")"
expect "$name" "$(curl -fs "$ui/" | sed -nE 's/.*<title>(.*)<\/title>.*/\1/p')" \
    "name in the web UI"

if ! docker logs test-nvr 2>&1 | grep "Starting $name (" >/dev/null; then
    echo "FAILED: the log does not name $name"
    exit 1
fi
echo "ok: name in the log"

wait_for 120 "video from the camera" camera_runs
wait_for 120 "object detection" detector_runs
expect 200 "$(status "$ui/api/test/latest.jpg")" "picture of the camera"
expect 101 "$(
    status -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
        -H 'Sec-WebSocket-Version: 13' \
        -H 'Sec-WebSocket-Key: dGVzdCBrZXkgMTIzNDU2Nw==' \
        "$ui/live/mse/api/ws?src=test"
)" "live video connection"

wait_for 180 "recording" recorded
read -r from to < <(recordings |
    jq -r '"\(map(.start_time) | min) \(map(.end_time) | max)"')
expect_frames "the recording in History" \
    "$ui/vod/test/start/$from/end/$to/master.m3u8"

export_id=$(curl -fs -X POST -H 'Content-Type: application/json' \
    -d '{"name": "test"}' "$ui/api/export/test/start/$from/end/$to" |
    jq -re .export_id)

export_video() {
    curl -fs "$ui/api/exports" | jq -re --arg id "$export_id" \
        '.[] | select(.id == $id and .in_progress == false) | .video_path'
}

export_done() {
    export_video >/dev/null
}

wait_for 120 "export" export_done
video=$(export_video)
expect_frames "the exported video" "$ui/exports/${video##*/}"

expect 401 "$(status "$outside/api/config")" "login needed from other computers"
expect 200 "$(status "$outside/login")" "login page"

docker stop -t 60 test-nvr >/dev/null
# 143: ended when asked to, 137: killed because it took too long
expect 143 "$(docker inspect -f '{{.State.ExitCode}}' test-nvr)" "clean stop"

echo "The image works"
