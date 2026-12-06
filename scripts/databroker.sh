#!/usr/bin/env bash
# Start a pinned Kuksa databroker for integration tests and print its address.
#   ./scripts/databroker.sh          start (refuses an existing container name)
#   ./scripts/databroker.sh stop     remove only a labeled test container
set -euo pipefail

image=${KUKSA_ANDROID_VHAL_TEST_DATABROKER_IMAGE-${VXVHAL_TEST_DATABROKER_IMAGE-ghcr.io/eclipse-kuksa/kuksa-databroker@sha256:27a134f15e3caf79156c72434123babb26e9b80bd5423434c85061d074f74658}}
name=vxvhal-test-databroker
port=${KUKSA_ANDROID_VHAL_TEST_PORT-${VXVHAL_TEST_PORT-55556}}
label=io.vxedge.vxvhal.test-databroker

if [ "$#" -eq 1 ] && [ "$1" = stop ]; then
    if podman container exists "$name"; then
        owner=$(podman inspect --format "{{ index .Config.Labels \"$label\" }}" "$name")
        if [ "$owner" != true ]; then
            echo "Refusing to remove unrelated container: $name" >&2
            exit 1
        fi
        podman rm -f "$name" >/dev/null
    fi
    exit 0
fi
if [ "$#" -ne 0 ]; then
    echo "Usage: $0 [stop]" >&2
    exit 2
fi
if podman container exists "$name"; then
    echo "Container already exists; choose a free test environment: $name" >&2
    exit 1
fi
id=$(podman run -d --rm --label "$label=true" --name "$name" -p "127.0.0.1:$port:55555" "$image" --insecure)
# If startup fails, remove only the container created by this invocation.
cleanup() { podman rm -f "$id" >/dev/null 2>&1 || true; }
trap cleanup EXIT
# Wait until it accepts connections, so a test can connect at once.
for _ in $(seq 60); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        echo "http://127.0.0.1:$port"
        trap - EXIT
        exit 0
    fi
    sleep 0.5
done
echo "Databroker did not become ready on port $port" >&2
exit 1
