FROM rust:1.94-bookworm AS build
WORKDIR /build
ARG WITH_GST=0
RUN mkdir -p /worker \
    && if [ "$WITH_GST" = 1 ]; then \
        apt-get update \
        && apt-get install -y --no-install-recommends \
            libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev pkg-config \
        && rm -rf /var/lib/apt/lists/*; \
    fi
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY vendor/ vendor/
COPY web/ web/
RUN cargo build --release --locked --bin crabserver
COPY gst/ gst/
RUN if [ "$WITH_GST" = 1 ]; then \
        cargo build --release --locked --manifest-path gst/Cargo.toml \
        && cp gst/target/release/crabserver-gst /worker/; \
    fi

FROM debian:bookworm-slim
ARG WITH_FFMPEG=1
ARG WITH_GST=0
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && if [ "$WITH_FFMPEG" = 1 ]; then apt-get install -y --no-install-recommends ffmpeg; fi \
    && if [ "$WITH_GST" = 1 ]; then \
        apt-get install -y --no-install-recommends \
            gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
            gstreamer1.0-plugins-ugly gstreamer1.0-libav; \
    fi \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 0700 -o 10001 -g 10001 /data
COPY --from=build /build/target/release/crabserver /usr/local/bin/crabserver
COPY --from=build /worker/ /usr/local/bin/
COPY LICENSE /usr/share/doc/crabserver/LICENSE
COPY vendor/librqbit-dht/NOTICE vendor/librqbit-dht/LICENSE-APACHE /usr/share/doc/crabserver/
COPY vendor/librqbit-dht/PATCH.md /usr/share/doc/crabserver/vendor/librqbit-dht/
COPY vendor/hls.js/LICENSE vendor/hls.js/README.md /usr/share/doc/crabserver/vendor/hls.js/
COPY vendor/swagger-ui/LICENSE vendor/swagger-ui/NOTICE vendor/swagger-ui/README.md \
     vendor/swagger-ui/swagger-ui-bundle.js.LICENSE.txt /usr/share/doc/crabserver/vendor/swagger-ui/
COPY vendor/librqbit-lsd/PATCH.md /usr/share/doc/crabserver/vendor/librqbit-lsd/
COPY vendor/librqbit-tracker-comms/PATCH.md /usr/share/doc/crabserver/vendor/librqbit-tracker-comms/
COPY vendor/streamforge-librqbit/PATCH.md vendor/streamforge-librqbit/LICENSE \
     vendor/streamforge-librqbit/STREAMFORGE-* /usr/share/doc/crabserver/vendor/streamforge-librqbit/
ENV CRAB_PATH=/data CRAB_IP=0.0.0.0 CRAB_LAN=true XDG_CACHE_HOME=/tmp/crabserver-cache
USER 10001:10001
RUN if [ "$WITH_FFMPEG" = 1 ]; then ffprobe -version > /dev/null; fi
EXPOSE 8090
VOLUME ["/data"]
ENTRYPOINT ["/usr/local/bin/crabserver"]
