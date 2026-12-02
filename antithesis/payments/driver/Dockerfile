# syntax=docker/dockerfile:1.7
# The workload's driver and mock processor. Build context: antithesis/payments.

FROM rust:1-trixie AS build
WORKDIR /src/driver
COPY --chmod=755 sut/rustc-wrapper.sh /usr/local/bin/antithesis-rustc-wrapper
COPY driver/Cargo.toml driver/Cargo.lock* ./
COPY driver/src ./src
ENV RUSTC_WRAPPER=/usr/local/bin/antithesis-rustc-wrapper \
    ANTITHESIS_INSTRUMENT_DIR=/src/driver
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=drv-cargo-registry \
    --mount=type=cache,target=/src/driver/target,id=drv-target \
    cargo build --release --config 'build.target = "x86_64-unknown-linux-gnu"' \
 && mkdir -p /out /symbols \
 && cp target/x86_64-unknown-linux-gnu/release/driver target/x86_64-unknown-linux-gnu/release/processor /out/ \
 && cp /out/* /symbols/ && cp Cargo.lock /out/Cargo.lock
RUN for b in driver processor; do \
      nm /symbols/$b | grep -q ' T antithesis_load_libvoidstar' || { echo "$b: no libvoidstar shim"; exit 1; }; \
      readelf -S /symbols/$b | grep -q __sancov_guards || { echo "$b: no __sancov_guards"; exit 1; }; \
      readelf -S /symbols/$b | grep -q __sancov_pcs || { echo "$b: no __sancov_pcs"; exit 1; }; \
      [ "$(readelf -S /symbols/$b | grep -c debug_info)" -gt 0 ] || { echo "$b: no debug info"; exit 1; }; \
      echo "$b: instrumented"; \
    done

FROM debian:trixie-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl jq procps iproute2 \
 && rm -rf /var/lib/apt/lists/*

# The mock processor: no test template (only the driver container has one).
FROM runtime AS processor
COPY --from=build /out/processor /usr/local/bin/
COPY --from=build /symbols/processor /symbols/
CMD ["/usr/local/bin/processor"]

# The driver (default target).
FROM runtime AS driver
COPY --from=build /out/driver /usr/local/bin/
COPY --from=build /symbols/driver /symbols/
COPY --from=build /out/Cargo.lock /opt/driver/Cargo.lock
COPY --chmod=755 driver/first_start_workload driver/serial_driver_wait /opt/antithesis/test/v1/main/
CMD ["/usr/local/bin/driver"]
