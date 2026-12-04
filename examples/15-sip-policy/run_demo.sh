#!/usr/bin/env sh
set -eu

example_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
manifest="$example_dir/../Cargo.toml"
profile=--release
standalone_only=false
while [ "$#" -gt 0 ]; do
    case $1 in
        --debug) profile=--profile=dev ;;
        --standalone-only) standalone_only=true ;;
        *) echo "usage: $0 [--debug] [--standalone-only]" >&2; exit 2 ;;
    esac
    shift
done

run_example() {
    cargo run --locked --quiet "$profile" --manifest-path "$manifest" \
        -p sip-policy-examples "$@"
}

if "$standalone_only"; then
    run_example --no-default-features --bin policy-standalone
else
    for example in policy-standalone policy-endpoint policy-registrar policy-proxy; do
        run_example --bin "$example"
    done
fi
