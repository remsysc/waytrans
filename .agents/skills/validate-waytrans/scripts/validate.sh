#!/usr/bin/env bash
set -euo pipefail

STRICT_FIXTURES=0
BENCH=0

for arg in "$@"; do
	case "$arg" in
		--strict-fixtures)
			STRICT_FIXTURES=1
			;;
		--bench)
			BENCH=1
			;;
		-h|--help)
			echo "Usage: $0 [--strict-fixtures] [--bench]"
			exit 0
			;;
		*)
			echo "Unknown option: $arg" >&2
			exit 2
			;;
	esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
cd "$REPO_ROOT"

echo "[1/5] Checking workspace targets..."
cargo check --workspace --all-targets

echo "[2/5] Checking Windows stub/backend crate..."
cargo check -p waytrans-windows

echo "[3/5] Running library unit tests..."
cargo test --workspace --lib

echo "[4/5] Running core integration tests..."
cargo test -p waytrans-core --tests

find_jpn_traineddata() {
	local candidates=(
		"${WAYTRANS_TESSDATA_FAST_DIR:-}"
		"${WAYTRANS_TESSDATA_DIR:-}"
		"${HOME:-}/.local/share/tessdata_fast"
		"${HOME:-}/.local/share/tessdata"
		"${TESSDATA_PREFIX:-}"
		"/usr/share/tessdata"
		"/usr/share/tesseract-ocr/5/tessdata"
		"/usr/share/tesseract-ocr/4.00/tessdata"
	)

	for dir in "${candidates[@]}"; do
		if [[ -n "$dir" && -f "$dir/jpn.traineddata" ]]; then
			local size
			size="$(wc -c < "$dir/jpn.traineddata")"
			if (( size > 100000 )); then
				echo "$dir/jpn.traineddata"
				return 0
			fi
		fi
	done
	return 1
}

echo "[5/5] Checking OCR fixture suite..."
if MODEL_PATH="$(find_jpn_traineddata)"; then
	echo "Found model: $MODEL_PATH"
	if (( BENCH == 1 )); then
		START_NS="$(date +%s%N)"
		cargo test -p waytrans-ocr --test fixtures_test -- --nocapture
		END_NS="$(date +%s%N)"
		ELAPSED_MS=$(( (END_NS - START_NS) / 1000000 ))
		echo "Fixture test elapsed: ${ELAPSED_MS} ms"
	else
		cargo test -p waytrans-ocr --test fixtures_test
	fi
else
	echo "SKIPPED: jpn.traineddata (>100KB) not found in standard tessdata directories."
	echo "Remediation: run 'waytrans --setup-models' or export WAYTRANS_TESSDATA_FAST_DIR."
	if (( STRICT_FIXTURES == 1 )); then
		exit 1
	fi
fi

echo "Validation complete."
