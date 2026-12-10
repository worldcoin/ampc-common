#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: bench-or-tree.sh [--rows N,N,...] [--samples N] [--encoding binius-wiedemann]

Benchmark three local operators on synthetic no-match galleries in release mode.
  --rows       Comma-separated gallery sizes (default: 10000,15000,50000,100000,1500000,2000000)
  --samples    Measured trials per size after one warmup (default: 11)
  --encoding   Binius BinaryField128b limbs in a Wiedemann tower (default: binius-wiedemann)

OR_TREE_ROWS and OR_TREE_SAMPLES also supply defaults. Command-line options take precedence.
EOF
}

export OR_TREE_ROWS=${OR_TREE_ROWS-10000,15000,50000,100000,1500000,2000000}
export OR_TREE_SAMPLES=${OR_TREE_SAMPLES-11}
while (( $# )); do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --rows) export OR_TREE_ROWS="${2:?--rows requires a comma-separated list}" ;;
        --samples) export OR_TREE_SAMPLES="${2:?--samples requires a positive integer}" ;;
        --encoding)
            if [[ ${2-} != binius-wiedemann ]]; then
                echo 'Supported encoding: binius-wiedemann' >&2
                exit 2
            fi ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift 2
done

cd -- "$(dirname -- "$0")/.."
exec cargo test --locked --release -p ampc-actor-utils --test binary_tower -- --test-threads=1 --nocapture
