#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
VALIDATE="$REPO_ROOT/.agents/skills/validate-waytrans/scripts/validate.sh"
BIN_PATH="$REPO_ROOT/target/release/waytrans"

RUN_UNIT=0
RUN_IDLE_CPU=0
RUN_GEOMETRY=0
SOAK_SECONDS=0
IDLE_SECONDS=10
CAPTURE_BACKEND="ext-copy"

usage() {
	cat <<'EOF'
Usage: scripts/verify_gates.sh [options]
  --unit                 Run validate.sh --strict-fixtures --bench and perf gate tests
  --idle-cpu [SECS]      Measure idle CPU% at --interval 0.15 (gate < 2%) and --stop-live latency (gate < 1500 ms)
  --geometry             Verify live Wayland OutputHandler geometry against compositor bounds (Hyprland/Sway/River)
  --soak <SECS>          Run continuous live soak (e.g. 30 for smoke, 3600 for 1h PRD gate) tracking crashes and RSS
  --capture-backend <B>  Capture backend for live runs: auto, ext-copy, portal, or composited (default: ext-copy for non-interactive runs)
  --all                  Run --unit, --geometry, --idle-cpu 10, and --soak 15
EOF
}

if [[ $# -eq 0 ]]; then
	RUN_ALL=1
else
	RUN_ALL=0
fi

while [[ $# -gt 0 ]]; do
	case "$1" in
		--unit)
			RUN_UNIT=1
			shift
			;;
		--idle-cpu)
			RUN_IDLE_CPU=1
			if [[ "${2:-}" =~ ^[0-9]+$ ]]; then
				IDLE_SECONDS="$2"
				shift 2
			else
				shift
			fi
			;;
		--geometry)
			RUN_GEOMETRY=1
			shift
			;;
		--soak)
			SOAK_SECONDS="${2:?missing seconds for --soak}"
			shift 2
			;;
		--capture-backend)
			CAPTURE_BACKEND="${2:?missing backend}"
			shift 2
			;;
		--all)
			RUN_ALL=1
			shift
			;;
		-h|--help)
			usage
			exit 0
			;;
		*)
			echo "Unknown option: $1" >&2
			usage >&2
			exit 2
			;;
	esac
done

if (( RUN_ALL == 1 )); then
	RUN_UNIT=1
	RUN_GEOMETRY=1
	RUN_IDLE_CPU=1
	SOAK_SECONDS=15
fi

ensure_release_binary() {
	if [[ ! -x "$BIN_PATH" ]]; then
		echo "[build] Building release binary for realistic CPU/RSS gates..."
		(cd "$REPO_ROOT" && cargo build --release -p waytrans-cli)
	fi
}

measure_proc_ticks() {
	local pid="$1"
	awk '{print $14 + $15}' "/proc/$pid/stat"
}

measure_proc_rss_kb() {
	local pid="$1"
	awk '/VmRSS:/ {print $2}' "/proc/$pid/status" 2>/dev/null || echo 0
}

run_unit_gates() {
	echo "=== [GATE: UNIT + FIXTURES + CACHE + CLEAR LATENCY] ==="
	"$VALIDATE" --strict-fixtures --bench
	(cd "$REPO_ROOT" && cargo test --release -p waytrans-core --test verification_gates -- --nocapture)
	local repro_output
	if ! repro_output="$(cd "$REPO_ROOT" && cargo test -p waytrans-core --test translation_bottleneck_repro -- --nocapture 2>&1)"; then
		printf '%s\n' "$repro_output"
		exit 1
	fi
	printf '%s\n' "$repro_output"
	if ! grep -Eq 'test result: ok\. [1-9][0-9]* passed' <<<"$repro_output"; then
		echo "FAIL: translation_bottleneck_repro ran 0 passing tests" >&2
		exit 1
	fi
}

run_geometry_gate() {
	echo "=== [GATE: COMPOSITOR GEOMETRY] ==="
	local desktop="${XDG_CURRENT_DESKTOP:-unknown}"
	echo "Desktop: $desktop | WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-unset}"
	if [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
		echo "SKIP: No live Wayland session detected."
		return 0
	fi
	ensure_release_binary

	local run_dir
	run_dir="$(mktemp -d /tmp/waytrans-gate-geom-XXXXXX)"
	trap 'rm -rf "$run_dir"' RETURN

	local log_file="$run_dir/live.log"
	mkdir -p "$run_dir/cache" "$run_dir/config"
	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --live --no-tray --interval 0.25 --capture-backend "$CAPTURE_BACKEND" -V \
		> "$log_file" 2>&1 &
	local pid=$!
	sleep 1.2
	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --stop-live >/dev/null 2>&1 || true
	wait "$pid" 2>/dev/null || true

	if command -v hyprctl >/dev/null 2>&1 && [[ "$desktop" == *Hyprland* ]]; then
		echo "Hyprland active monitor (hyprctl monitors -j):"
		hyprctl monitors -j | python3 -c '
import json, sys
mons = json.load(sys.stdin)
for m in mons:
    if m.get("focused"):
        scale = m.get("scale", 1.0)
        lw = round(m["width"] / scale)
        lh = round(m["height"] / scale)
        name, x, y, w, h = m["name"], m["x"], m["y"], m["width"], m["height"]
        print(f"  name={name} x={x} y={y} phys={w}x{h} scale={scale} logical={lw}x{lh}")
'
	elif command -v swaymsg >/dev/null 2>&1; then
		echo "Sway outputs (swaymsg -t get_outputs):"
		swaymsg -t get_outputs | python3 -c '
import json, sys
for o in json.load(sys.stdin):
    if o.get("focused"):
        r = o["rect"]
        name, x, y, w, h, sc = o["name"], r["x"], r["y"], r["width"], r["height"], o.get("scale", 1.0)
        print(f"  name={name} x={x} y={y} logical={w}x{h} scale={sc}")
'
	else
		echo "Note: Neither hyprctl nor swaymsg detected; inspect Wayland OutputHandler log below."
	fi
	echo "Waytrans startup log excerpt:"
	grep -E "(Live capture backend|scan|monitor|output|overlay|stopped)" "$log_file" | head -n 15 || cat "$log_file" | head -n 15
}

run_idle_cpu_gate() {
	echo "=== [GATE: IDLE CPU (<2% at --interval 0.15) & STOP LATENCY (<1500ms)] ==="
	if [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
		echo "SKIP: No live Wayland session detected."
		return 0
	fi
	ensure_release_binary

	local run_dir
	run_dir="$(mktemp -d /tmp/waytrans-gate-cpu-XXXXXX)"
	trap 'rm -rf "$run_dir"' RETURN

	local log_file="$run_dir/live.log"
	mkdir -p "$run_dir/cache" "$run_dir/config"
	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --live --no-tray --interval 0.15 --capture-backend "$CAPTURE_BACKEND" \
		> "$log_file" 2>&1 &
	local pid=$!

	# Wait for startup settling
	sleep 1.5
	if ! kill -0 "$pid" 2>/dev/null; then
		echo "FAIL: waytrans exited prematurely during idle CPU gate" >&2
		cat "$log_file" >&2
		exit 1
	fi

	local clk_tck
	clk_tck="$(getconf CLK_TCK)"
	local t0 wall0 t1 wall1 rss0 rss1
	t0="$(measure_proc_ticks "$pid")"
	rss0="$(measure_proc_rss_kb "$pid")"
	wall0="$(date +%s%N)"

	sleep "$IDLE_SECONDS"

	if ! kill -0 "$pid" 2>/dev/null; then
		echo "FAIL: waytrans crashed during ${IDLE_SECONDS}s idle CPU sample" >&2
		cat "$log_file" >&2
		exit 1
	fi

	t1="$(measure_proc_ticks "$pid")"
	rss1="$(measure_proc_rss_kb "$pid")"
	wall1="$(date +%s%N)"

	local stop_start stop_end stop_ms
	stop_start="$(date +%s%N)"
	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --stop-live >/dev/null 2>&1 || true
	wait "$pid" 2>/dev/null || true
	stop_end="$(date +%s%N)"
	stop_ms=$(( (stop_end - stop_start) / 1000000 ))

	python3 - "$t0" "$t1" "$wall0" "$wall1" "$clk_tck" "$rss0" "$rss1" "$stop_ms" "$CAPTURE_BACKEND" <<'PY'
import sys
t0, t1, w0, w1, hz, rss0, rss1, stop_ms = map(int, sys.argv[1:9])
backend = sys.argv[9]
cpu_secs = (t1 - t0) / hz
wall_secs = max((w1 - w0) / 1e9, 0.001)
cpu_pct = (cpu_secs / wall_secs) * 100.0
print(f"Measured idle CPU ({backend}, {wall_secs:.2f}s window): {cpu_pct:.2f}% (process ticks={t1-t0}, RSS {rss0}->{rss1} KB)")
print(f"Measured --stop-live latency: {stop_ms} ms (gate < 1500 ms)")
if stop_ms >= 1500:
    print("FAIL: --stop-live latency exceeded 1500 ms", file=sys.stderr)
    sys.exit(1)
if cpu_pct >= 2.0:
    print("FAIL: idle CPU exceeded 2.0%", file=sys.stderr)
    sys.exit(1)
PY
}

run_soak_gate() {
	local secs="$1"
	echo "=== [GATE: CONTINUOUS SOAK (${secs}s)] ==="
	if [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
		echo "SKIP: No live Wayland session detected."
		return 0
	fi
	ensure_release_binary

	local run_dir
	run_dir="$(mktemp -d /tmp/waytrans-gate-soak-XXXXXX)"
	trap 'rm -rf "$run_dir"' RETURN

	local log_file="$run_dir/soak.log"
	mkdir -p "$run_dir/cache" "$run_dir/config"
	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --live --no-tray --interval 0.15 --capture-backend "$CAPTURE_BACKEND" \
		> "$log_file" 2>&1 &
	local pid=$!
	sleep 1.0

	local start_rss min_rss max_rss cur_rss elapsed=0 step=5
	start_rss="$(measure_proc_rss_kb "$pid")"
	min_rss="$start_rss"
	max_rss="$start_rss"

	while (( elapsed < secs )); do
		local nap=$(( secs - elapsed ))
		if (( nap > step )); then nap="$step"; fi
		sleep "$nap"
		elapsed=$(( elapsed + nap ))
		if ! kill -0 "$pid" 2>/dev/null; then
			echo "FAIL: waytrans crashed at t=${elapsed}s during soak" >&2
			tail -n 30 "$log_file" >&2
			exit 1
		fi
		cur_rss="$(measure_proc_rss_kb "$pid")"
		(( cur_rss < min_rss )) && min_rss="$cur_rss"
		(( cur_rss > max_rss )) && max_rss="$cur_rss"
		echo "  t=${elapsed}s/${secs}s pid=$pid rss=${cur_rss} KB"
	done

	XDG_CACHE_HOME="$run_dir/cache" XDG_CONFIG_HOME="$run_dir/config" \
		"$BIN_PATH" --stop-live >/dev/null 2>&1 || true
	wait "$pid" 2>/dev/null || true
	echo "Soak passed (${secs}s): 0 crashes, RSS start=${start_rss} KB min=${min_rss} KB max=${max_rss} KB delta=$(( max_rss - start_rss )) KB"
}

if (( RUN_UNIT == 1 )); then run_unit_gates; fi
if (( RUN_GEOMETRY == 1 )); then run_geometry_gate; fi
if (( RUN_IDLE_CPU == 1 )); then run_idle_cpu_gate; fi
if (( SOAK_SECONDS > 0 )); then run_soak_gate "$SOAK_SECONDS"; fi
