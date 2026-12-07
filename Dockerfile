# syntax=docker/dockerfile:1

# The Rust toolchain of the build. The project's minimum supported version (1.92) is what
# CI checks; the released binaries are built with a recent compiler.
ARG RUST_VERSION=1.100.1

# --- Stage 1: GraphBLAS, compiled once -------------------------------------------------------
# By far the slowest part of the build (tens of minutes with the full kernel set). It lives in its
# own stage, and the only files it copies in are the two scripts below, so Docker reuses this layer
# until the pinned GraphBLAS commit or the build flags change: editing Rust code never recompiles it.
# (`scripts/build-graphblas.sh` uses the same CMake flags as `sys/build.rs`; a test keeps them equal.)
FROM rust:${RUST_VERSION}-bookworm AS graphblas
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libgomp1 \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY scripts/fetch-graphblas.sh scripts/fetch-graphblas.sh
RUN scripts/fetch-graphblas.sh
COPY scripts/build-graphblas.sh scripts/build-graphblas.sh
# Full kernels and OpenMP, deliberately not `--compact`: this is what makes GraphBLAS fast.
RUN scripts/build-graphblas.sh /src/third_party/GraphBLAS /opt/graphblas \
 && grep -qx 'graphblas_kernels: full' /opt/graphblas/cactusdb-graphblas-build.txt \
 && grep -qx 'openmp: on' /opt/graphblas/cactusdb-graphblas-build.txt

# --- Stage 2: the server ---------------------------------------------------------------------
FROM rust:${RUST_VERSION}-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends clang libgomp1 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=graphblas /opt/graphblas /opt/graphblas
# `sys/build.rs` links this prebuilt installation instead of compiling GraphBLAS again.
ENV CACTUSDB_GRAPHBLAS_PREFIX=/opt/graphblas
WORKDIR /src
COPY . .
# The base image already is the toolchain we want; without this, rustup would read
# `rust-toolchain.toml` ("stable") and download another one into the build.
RUN rm -f rust-toolchain.toml
# The cache mounts keep downloaded crates and compiled dependencies between local builds, so a
# rebuild after a source change compiles only what changed.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p cactusdb-server --features vendored,openmp \
 && mkdir -p /out \
 && cp target/release/cactusdb /out/cactusdb \
 && strip /out/cactusdb \
 && /out/cactusdb build-info | tee /out/build-info.txt \
 && grep -qx 'graphblas_kernels: full' /out/build-info.txt \
 && grep -qx 'openmp: on' /out/build-info.txt

# The operating system layer shared by both profiles: the binary, a non-root user, /data.
FROM debian:bookworm-slim AS base
RUN apt-get update \
 && apt-get install -y --no-install-recommends libgomp1 ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin cactusdb \
 && mkdir -p /data /etc/cactusdb \
 && chown cactusdb /data
COPY --from=build /out/cactusdb /usr/local/bin/cactusdb
COPY --from=build /out/build-info.txt /etc/cactusdb/build-info.txt
USER cactusdb
VOLUME /data
EXPOSE 7687 7474
ENV RUST_LOG=info
HEALTHCHECK --interval=15s --timeout=5s --start-period=20s CMD ["cactusdb", "healthcheck"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["cactusdb"]
CMD ["serve"]

# The development profile. Declared before the production one so that the production profile is
# the last stage, and therefore what an untargeted `docker build` produces.
FROM base AS dev
COPY docker/cactusdb.dev.toml /etc/cactusdb/cactusdb.toml
ENV CACTUSDB_CONFIG=/etc/cactusdb/cactusdb.toml
LABEL io.cactusdb.profile="dev" \
      org.opencontainers.image.description="CactusDB development image: NO authentication, NO TLS. Not for production."

FROM base AS runtime
COPY docker/cactusdb.toml /etc/cactusdb/cactusdb.toml
ENV CACTUSDB_CONFIG=/etc/cactusdb/cactusdb.toml
LABEL io.cactusdb.profile="production"
