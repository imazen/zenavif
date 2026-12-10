#!/usr/bin/env bash
# Fail before compiling tests if the required independent oracle is incomplete.
set -euo pipefail

echo "FFmpeg oracle: ${RUNNER_OS:-unknown}/${RUNNER_ARCH:-unknown}"
command -v ffmpeg
command -v ffprobe
ffmpeg -version
ffprobe -version

encoders=$(ffmpeg -hide_banner -encoders)
for encoder in libvpx libvpx-vp9 libaom-av1; do
    if ! awk -v name="$encoder" '$2 == name { found = 1 } END { exit !found }' <<< "$encoders"; then
        echo "::error::FFmpeg oracle lacks required encoder: $encoder" >&2
        exit 1
    fi
done

filters=$(ffmpeg -hide_banner -filters)
if ! awk '$2 == "testsrc" { found = 1 } END { exit !found }' <<< "$filters"; then
    echo "::error::FFmpeg oracle lacks the required testsrc filter" >&2
    exit 1
fi

# Keep complete tool diagnostics in CI; the integration test then exercises
# IVF generation and MP4 probing/decoding for every codec and container layout.
echo "Required VP8, VP9, AV1 encoders and testsrc filter are available."
