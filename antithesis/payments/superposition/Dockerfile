# syntax=docker/dockerfile:1.7
# Superposition (Hyperswitch's config service) with the seed already applied at
# image build time, so setup doesn't spend minutes seeding. The router can't start
# without it reachable. Build context: the repository root.
FROM ghcr.io/juspay/superposition-demo:0.113.0 AS seeded
RUN (apt-get update || true) && apt-get install -y --no-install-recommends jq && rm -rf /var/lib/apt/lists/*
COPY scripts/seed_superposition.sh /seed/seed.sh
COPY antithesis/payments/sut/superposition_seed.toml /seed/superposition_seed.toml
COPY --chmod=755 antithesis/payments/superposition/bake.sh antithesis/payments/superposition/start.sh /seed/
RUN /seed/bake.sh
# The demo image ships a build toolchain; drop what the service doesn't run (Postgres runs
# with JIT off; /usr/lib/cargo holds Ubuntu 25.10's coreutils and stays), then flatten, so the image fits the simulation's RAM-backed disk.
RUN rm -rf /usr/lib/llvm-20 /usr/lib/gcc /usr/include /usr/share/doc /usr/share/man \
      /usr/lib/x86_64-linux-gnu/libclang* /usr/lib/x86_64-linux-gnu/libLLVM* \
      /usr/lib/x86_64-linux-gnu/lib*san.so* /usr/lib/postgresql/*/lib/llvmjit* /usr/lib/postgresql/*/lib/bitcode \
      /app/target /app/crates /var/cache/apt /var/lib/apt/lists \
 && find /usr/lib/x86_64-linux-gnu -maxdepth 1 -name '*.a' -delete \
 && for conf in /etc/postgresql/*/main/postgresql.conf; do echo "jit = off" >> "$conf"; done

FROM scratch
COPY --from=seeded / /
ENV PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
WORKDIR /app
CMD ["/seed/start.sh"]
