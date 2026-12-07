#!/usr/bin/env bash

set -euo pipefail

readonly IMAGE=two-plz-h2spec
readonly WORKSPACE="$(pwd)"

docker build --platform linux/amd64 --file ci/h2spec.Dockerfile --tag "${IMAGE}" .
docker run --rm --platform linux/amd64 \
    --volume "${WORKSPACE}:/workspace" \
    --workdir /workspace \
    "${IMAGE}"
