#!/bin/sh
# RUSTC_WRAPPER for the Antithesis build: adds Antithesis coverage instrumentation
# (flags from /docs/reference/sdk/rust/instrumentation/) to the crates under
# $ANTITHESIS_INSTRUMENT_DIR only (Hyperswitch's own crates, or the driver).
# Dependencies, build scripts and proc-macros (host builds, no --target) compile normally.
rustc="$1"; shift
case "$CARGO_MANIFEST_DIR" in
  "${ANTITHESIS_INSTRUMENT_DIR:-/src/crates}"*)
    case " $* " in
      *" --crate-name build_script_"*|*"--crate-type proc-macro"*) ;;
      *" --target x86_64-unknown-linux-gnu "*|*" --target=x86_64-unknown-linux-gnu "*)
        exec "$rustc" "$@" \
          -Ccodegen-units=1 \
          -Cpasses=sancov-module \
          -Cllvm-args=-sanitizer-coverage-level=3 \
          -Cllvm-args=-sanitizer-coverage-trace-pc-guard \
          -Cllvm-args=-sanitizer-coverage-pc-table \
          -Clink-args=-Wl,--build-id ;;
    esac ;;
esac
exec "$rustc" "$@"
