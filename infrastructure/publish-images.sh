#!/usr/bin/env bash
# Publishes the four images of a commit to the container registry. Run by CI only
# (.github/workflows/ci.yml, job "images"), on a commit of main whose tests all passed:
#
#   infrastructure/publish-images.sh PREFIX COMMIT     (needs docker buildx and a login)
#
# Each image goes out as <PREFIX>-<name>:<COMMIT> and :latest, labelled with the commit it was
# built from (org.opencontainers.image.revision) and the repository (so GitHub links the
# package to it). An image none of whose inputs changed since the commit its :latest was built
# from is not built again: that same image (by its digest, read once) gets the new tag. So a
# server, which compares what it runs with what it pulls (infrastructure/images.sh use),
# restarts only the services whose image really changed. The removed website
# (courier-human-interface) is never built.
#
# :latest, :buildcache and the commit tags are trusted as much as each other: only this job may
# write any of them (its push token is a secret of the GitHub Environment "images", which only
# main may use; the repository's own workflow token may only read the packages: docs/install.md).
#
# COURIER_REBUILD=true (CI's weekly run): every image is built again from fresh base images
# (python, debian, rust: their security fixes) and goes out as :latest only. The next commit on
# main reuses it, so servers get it with their next update.
set -euo pipefail
cd "$(dirname "$0")/.."
PREFIX=${1:-}
SHA=${2:-}
[[ $PREFIX =~ ^[a-z0-9.-]+(:[0-9]+)?(/[a-z0-9._-]+)+$ ]] || { echo "bad image prefix '$PREFIX'" >&2; exit 2; }
[[ $SHA =~ ^[0-9a-f]{40}$ ]] || { echo "a full commit id is needed" >&2; exit 2; }
SOURCE=${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-unknown}

NAMES=(engine adapters browser-adapters ai-repair)
declare -A DOCKERFILE=(
    [engine]=engine/Dockerfile
    [adapters]=workers/Dockerfile
    [browser-adapters]=workers/Dockerfile.browser
    [ai-repair]=agent/Dockerfile
)
# What goes into each image (see its Dockerfile); the build context is the repository root.
declare -A INPUTS=(
    [engine]="engine tasks contracts/topology.yaml contracts/public_suffix_list.dat contracts/hosting_denylist.txt contracts/paste_denylist.txt contracts/telemetry/v1/registry.json .dockerignore"
    [adapters]="workers contracts/topology.yaml .dockerignore"
    [browser-adapters]="workers contracts/topology.yaml .dockerignore"
    [ai-repair]="agent workers/pyproject.toml workers/uv.lock workers/.python-version .dockerignore"
)

REBUILD=${COURIER_REBUILD:-false}

# The digest :latest of image $1 points to now; empty when there is none (the first run).
latest_digest() {
    docker buildx imagetools inspect --format '{{json .Manifest}}' "$1:latest" 2>/dev/null \
        | python3 -c 'import json, sys; print(json.load(sys.stdin).get("digest", ""))' 2>/dev/null || true
}

# The commit the image $1 (a reference by digest) was built from; empty when it cannot be read:
# then the image is built.
built_from() {
    docker buildx imagetools inspect --format '{{json .Image}}' "$1" 2>/dev/null | python3 -c '
import json, sys
image = json.load(sys.stdin)
if "config" not in image:  # an index: one entry per platform
    image = next(iter(image.values()), {})
print(((image.get("config") or {}).get("Labels") or {}).get("org.opencontainers.image.revision", ""))
' 2>/dev/null || true
}

for name in "${NAMES[@]}"; do
    image="$PREFIX-$name"
    if [ "$REBUILD" = true ]; then
        echo "$name: building again from fresh base images (:latest only)"
        tags=(--tag "$image:latest")
    else
        digest=$(latest_digest "$image")
        previous=
        [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] && previous=$(built_from "$image@$digest")
        # shellcheck disable=SC2086  # INPUTS holds a list of paths
        if [[ $previous =~ ^[0-9a-f]{40}$ ]] && git cat-file -e "$previous^{commit}" 2>/dev/null \
            && git diff --quiet "$previous" "$SHA" -- ${INPUTS[$name]}; then
            echo "$name: unchanged since ${previous:0:12}; the same image gets the tag ${SHA:0:12}"
            docker buildx imagetools create --tag "$image:$SHA" "$image@$digest"
            continue
        fi
        echo "$name: building"
        tags=(--tag "$image:$SHA" --tag "$image:latest")
    fi
    docker buildx build --pull \
        --file "${DOCKERFILE[$name]}" \
        --build-arg ENGINE_BUILD_JOBS="${ENGINE_BUILD_JOBS:-4}" \
        --label "org.opencontainers.image.revision=$SHA" \
        --label "org.opencontainers.image.source=$SOURCE" \
        --cache-from "type=registry,ref=$image:buildcache" \
        --cache-to "type=registry,ref=$image:buildcache,mode=max" \
        "${tags[@]}" \
        --push .
done
