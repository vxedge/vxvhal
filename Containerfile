# vxvhal as a container payload: the static musl build on an empty base, with the default mapping.
# Built from a checkout with protoc and an x86-64 musl C compiler:
#   cargo build --release --target x86_64-unknown-linux-musl
#   podman build -t vxvhal -f Containerfile .
# The databroker defaults to the same node (127.0.0.1:55555): place the vehicle's signal plane on the
# node that runs vxvhal, as a gateway ECU hosts both, or override KUKSA_ANDROID_VHAL_DATABROKER.
FROM scratch
ARG TARGET=x86_64-unknown-linux-musl
ARG SOURCE=https://github.com/vxedge/vxvhal
LABEL org.opencontainers.image.source=$SOURCE \
      org.opencontainers.image.licenses=Apache-2.0
COPY target/${TARGET}/release/vxvhal /vxvhal
COPY mappings/default.yaml /etc/vxvhal/mapping.yaml
# Listen on every interface of the container's own network namespace, as before the
# configuration names changed: the runtime decides what can reach it.
ENV KUKSA_ANDROID_VHAL_LISTEN=0.0.0.0:9300 \
    KUKSA_ANDROID_VHAL_MAPPING=/etc/vxvhal/mapping.yaml
USER 65532:65532
ENTRYPOINT ["/vxvhal"]
