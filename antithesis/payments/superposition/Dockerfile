# syntax=docker/dockerfile:1.7
# Superposition (Hyperswitch's config service) with the seed already applied at
# image build time, so setup doesn't spend minutes seeding. The router can't start
# without it reachable. Build context: the repository root.
FROM ghcr.io/juspay/superposition-demo:0.113.0
RUN (apt-get update || true) && apt-get install -y --no-install-recommends jq && rm -rf /var/lib/apt/lists/*
COPY scripts/seed_superposition.sh /seed/seed.sh
COPY antithesis/payments/sut/superposition_seed.toml /seed/superposition_seed.toml
COPY --chmod=755 antithesis/payments/superposition/bake.sh antithesis/payments/superposition/start.sh /seed/
RUN /seed/bake.sh
CMD ["/seed/start.sh"]
