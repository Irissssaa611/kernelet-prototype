#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Run at the repository root on a hosted CI runner.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 IMAGE" \
        "Build the Kernelet CI development image from the repository root."
    exit 0
fi

set -euo pipefail
image=${1:?expected a development image tag}
version=$(cat DOCKER_IMAGE_VERSION)
scratch=$(mktemp -d "${RUNNER_TEMP:-/tmp}/kernelet-deps.XXXXXXXX")
builder="kernelet-deps-${scratch##*.}"
reporter=

cleanup() {
    if [[ -n "$reporter" ]]; then
        kill "$reporter" 2>/dev/null || true
    fi
    if [[ -n "$builder" ]]; then
        docker buildx rm "$builder" >/dev/null || true
    fi
    # The local exporter can create root-owned subdirectories.
    sudo rm -rf -- "$scratch"
}
trap cleanup EXIT

# Release the agent toolchains and npm trees before exporting the much larger
# development image. Only the files required to build offline cross this boundary.
docker buildx create --name "$builder" --driver docker-container >/dev/null
apps=(deepseek openclaw codex redis sqlite)
exports=()
contexts=()
for app in "${apps[@]}"; do
    exports+=(--set "$app.output=type=local,dest=$scratch/$app")
    contexts+=(--build-context "$app-deps=$scratch/$app")
done
docker buildx bake --builder "$builder" -f kernelet/tools/docker/bake.hcl \
    --allow "fs.write=$scratch" "${exports[@]}" "${apps[@]}"
docker buildx rm "$builder"
builder=

# Export with a separate BuildKit daemon, then import the completed archive.
# Keeping the Docker daemon out of the export also separates failure reporting.
builder="kernelet-image-${scratch##*.}"
docker buildx create --name "$builder" --driver docker-container \
    --driver-opt env.GOMEMLIMIT=4GiB >/dev/null
while sleep 45; do
    df -h /
    free -h
done &
reporter=$!
docker buildx build --builder "$builder" --platform linux/amd64 \
    --output "type=docker,dest=$scratch/image.tar" --build-arg "BASE_VERSION=$version" \
    "${contexts[@]}" -f kernelet/tools/docker/Dockerfile -t "$image" .
docker buildx rm "$builder"
builder=
docker image load --input "$scratch/image.tar"
docker image inspect --format '{{.Id}}' "$image"
