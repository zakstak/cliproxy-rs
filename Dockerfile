# syntax=docker/dockerfile:1

# Build stage. The Rust toolchain and the image's C compiler and linker are all the build
# needs: TLS is rustls on ring, whose C and assembly parts build with `cc`, as zstd and
# the bundled SQLite do.
FROM rust:1-bookworm AS build
WORKDIR /src
# Only what the build reads, so documentation edits do not invalidate the cached build.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY ui/dist ui/dist
# On small machines pass --build-arg BUILD_JOBS=1; the final link needs about 2 GB of memory.
ARG BUILD_JOBS
RUN cargo build --release --locked -p cliproxy ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} \
 && install -m 0755 target/release/cliproxy /usr/local/bin/cliproxy

# Runtime stage. The binary links glibc, so a slim Debian base is the smallest image
# that runs it unchanged.
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 cliproxy \
 && useradd --system --uid 10001 --gid 10001 --home-dir /data --shell /usr/sbin/nologin cliproxy \
 && mkdir -p /data \
 && chown cliproxy:cliproxy /data
COPY --from=build /usr/local/bin/cliproxy /usr/local/bin/cliproxy
USER cliproxy
# Config and credentials live in /data; mount a volume there. No VOLUME instruction:
# some hosts, Railway among them, refuse to build a Dockerfile that has one.
WORKDIR /data
EXPOSE 8317
ENTRYPOINT ["cliproxy"]
CMD ["--config", "/data/config.yaml"]
