# Binaries are cross-compiled on the host beforehand (see build.sh); BuildKit sets TARGETARCH per platform and builds only the stage it selects
from scratch as build-amd64
copy target/x86_64-unknown-linux-musl/release/docker-exporter /

from scratch as build-arm64
copy target/aarch64-unknown-linux-musl/release/docker-exporter /

from build-${TARGETARCH}
expose 9417
entrypoint [ "/docker-exporter" ]