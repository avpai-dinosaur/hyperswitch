# syntax=docker/dockerfile:1.7
# Hyperswitch router, scheduler and drainer, built with Antithesis coverage
# instrumentation and the SUT assertion patch. Build context: the staging copy made by
# scripts/build.sh (the repository with antithesis.patch applied).

FROM rust:1-trixie AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends libpq-dev libssl-dev pkg-config protobuf-compiler libprotobuf-dev binutils \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# The context is a staging copy of the repository with antithesis.patch already applied
# (scripts/build.sh), synced by checksum so unchanged files keep their mtimes and cargo
# only recompiles crates whose sources changed.
COPY . .
RUN install -m 755 antithesis/payments/sut/rustc-wrapper.sh /usr/local/bin/antithesis-rustc-wrapper
ENV CARGO_INCREMENTAL=0 \
    CARGO_NET_RETRY=10 \
    RUSTC_WRAPPER=/usr/local/bin/antithesis-rustc-wrapper
# release-fast: the project's no-LTO release profile (compile-time instrumentation
# doesn't survive LTO). Only Hyperswitch's own crates are instrumented (see the wrapper).
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=hs-cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=hs-cargo-git \
    --mount=type=cache,target=/src/target,id=hs-target \
    cargo build --profile release-fast \
      --config 'build.target = "x86_64-unknown-linux-gnu"' \
      --config 'profile.release-fast.debug = "line-tables-only"' \
      -p router -p drainer --features drainer/v1 \
      --bin router --bin scheduler --bin drainer \
 && mkdir -p /out /symbols \
 && for b in router scheduler drainer; do \
      cp target/x86_64-unknown-linux-gnu/release-fast/$b /out/ && cp /out/$b /symbols/; \
    done
# Instrumentation check: runtime shim linked, sancov sections present, debug info present.
RUN for b in router scheduler drainer; do \
      nm /symbols/$b | grep -q ' T antithesis_load_libvoidstar' || { echo "$b: no libvoidstar shim"; exit 1; }; \
      readelf -S /symbols/$b | grep -q __sancov_guards || { echo "$b: no __sancov_guards"; exit 1; }; \
      readelf -S /symbols/$b | grep -q __sancov_pcs || { echo "$b: no __sancov_pcs"; exit 1; }; \
      [ "$(readelf -S /symbols/$b | grep -c debug_info)" -gt 0 ] || { echo "$b: no debug info"; exit 1; }; \
      echo "$b: instrumented"; \
    done
# Keep the images small (the simulation's disks are RAM-backed): the runtime copies drop
# everything not loaded at run time (build ids and sancov sections stay), and the copies in
# /symbols, which Antithesis symbolizes with, keep their debug info zlib-compressed.
RUN strip --strip-all /out/router /out/scheduler /out/drainer \
 && for b in router scheduler drainer; do objcopy --compress-debug-sections=zlib-gabi /symbols/$b; done \
 && for b in router scheduler drainer; do \
      [ "$(readelf -n /out/$b | grep 'Build ID')" = "$(readelf -n /symbols/$b | grep 'Build ID')" ] || { echo "$b: build id changed"; exit 1; }; \
      readelf -S /out/$b | grep -q __sancov_guards || { echo "$b: stripped sancov"; exit 1; }; \
    done

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tzdata libpq5 libssl3t64 curl jq procps \
      postgresql-client redis-tools iproute2 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/ /usr/local/bin/
COPY --from=build /symbols/ /symbols/
COPY --chmod=755 antithesis/payments/sut/supervise.sh /usr/local/bin/supervise
COPY antithesis/payments/sut/hyperswitch.toml antithesis/payments/sut/drainer.toml /local/config/
COPY antithesis/payments/sut/superposition_seed.toml /local/config/superposition_seed.toml
ENV TZ=Etc/UTC RUST_MIN_STACK=6291456
WORKDIR /local
