#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
BIN_PATH="$REPO_ROOT/target/debug/waytrans"
RUN_DIR="${WAYTRANS_VERIFY_RUN_DIR:-/tmp/waytrans-verify-default}"
EVIDENCE_DIR="${WAYTRANS_VERIFY_EVIDENCE_DIR:-/tmp/waytrans-evidence-default}"

resolve_tessdata_env() {
	if [[ -z "${WAYTRANS_TESSDATA_FAST_DIR:-}" && -d "${HOME:-}/.local/share/tessdata_fast" ]]; then
		export WAYTRANS_TESSDATA_FAST_DIR="$HOME/.local/share/tessdata_fast"
	fi
	if [[ -z "${WAYTRANS_TESSDATA_DIR:-}" && -d "${HOME:-}/.local/share/tessdata" ]]; then
		export WAYTRANS_TESSDATA_DIR="$HOME/.local/share/tessdata"
	fi
}

is_pid_alive() {
	local pid="$1"
	[[ -n "$pid" && "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null
}

user_live_pid() {
	local user_cache="${XDG_CACHE_HOME:-${HOME:-}/.cache}/waytrans"
	local pid_file
	local pid
	local pid_files=()
	if [[ -n "${WAYTRANS_VERIFY_USER_PID_FILE:-}" ]]; then
		pid_files=("$WAYTRANS_VERIFY_USER_PID_FILE")
	else
		pid_files=("$user_cache/live.pid" "$user_cache/live.pid.lock")
	fi
	for pid_file in "${pid_files[@]}"; do
		if [[ -f "$pid_file" ]]; then
			pid="$(tr -d '[:space:]' < "$pid_file" || true)"
			if is_pid_alive "$pid"; then
				if [[ -r "/proc/$pid/comm" ]]; then
					local comm
					comm="$(tr -d '[:space:]' < "/proc/$pid/comm" || true)"
					if [[ "$comm" != *waytrans* ]]; then
						continue
					fi
				fi
				echo "$pid"
				return 0
			fi
		fi
	done
	return 1
}

find_jpn_model() {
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

cmd_build() {
	cd "$REPO_ROOT"
	cargo build -p waytrans-cli
	echo "Built: $BIN_PATH"
}

cmd_doctor() {
	resolve_tessdata_env
	local healthy=1

	if [[ -x "$BIN_PATH" ]]; then
		echo "binary: OK ($("$BIN_PATH" --version 2>&1 || true))"
	else
		echo "binary: MISSING ($BIN_PATH) - run '$0 build'"
		healthy=0
	fi

	for cmd in grim slurp wl-copy notify-send python3; do
		if command -v "$cmd" >/dev/null 2>&1; then
			echo "tool.$cmd: OK ($(command -v "$cmd"))"
		else
			echo "tool.$cmd: MISSING"
			if [[ "$cmd" == "python3" ]]; then
				healthy=0
			fi
		fi
	done

	local runtime_dir="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
	if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
		local sock="$runtime_dir/$WAYLAND_DISPLAY"
		if [[ -S "$sock" ]]; then
			echo "wayland: OK ($WAYLAND_DISPLAY at $sock)"
		else
			echo "wayland: WARNING ($WAYLAND_DISPLAY set, socket $sock not accessible from this shell)"
		fi
	else
		echo "wayland: WARNING (WAYLAND_DISPLAY is unset)"
	fi

	if [[ -x "$BIN_PATH" ]]; then
		local ext_copy_line
		ext_copy_line="$("$BIN_PATH" --doctor 2>/dev/null | grep -m1 '^ext-copy:' || true)"
		if [[ -n "$ext_copy_line" ]]; then
			echo "$ext_copy_line"
		else
			echo "ext-copy: UNKNOWN (waytrans --doctor did not report ext-copy)"
		fi
	fi

	if model_path="$(find_jpn_model)"; then
		echo "tessdata: OK ($model_path)"
	else
		echo "tessdata: MISSING (jpn.traineddata not found)"
	fi

	local tesseract_lib
	if tesseract_lib="$(python3 - <<'PY'
import ctypes
for name in ("libtesseract.so.5", "libtesseract.so"):
    try:
        ctypes.CDLL(name)
        print(name)
        break
    except OSError:
        pass
PY
)" && [[ -n "$tesseract_lib" ]]; then
		echo "libtesseract: OK ($tesseract_lib)"
	else
		echo "libtesseract: MISSING (libtesseract.so.5 / libtesseract.so not found)"
	fi

	local pid
	if pid="$(user_live_pid)"; then
		echo "user_live_session: ACTIVE (pid=$pid) - live capture tests will refuse overlap"
	elif [[ -e "${XDG_CACHE_HOME:-${HOME:-}/.cache}/waytrans/live.pid" ]]; then
		echo "user_live_session: IDLE (stale pid file)"
	else
		echo "user_live_session: IDLE"
	fi

	echo "run_dir: $RUN_DIR"
	echo "evidence_dir: $EVIDENCE_DIR"
	(( healthy == 1 ))
}

cmd_run_cli() {
	resolve_tessdata_env
	local out_dir=""
	while [[ $# -gt 0 ]]; do
		case "$1" in
			--out)
				out_dir="$2"
				shift 2
				;;
			--)
				shift
				break
				;;
			*)
				echo "Unknown option for run-cli: $1" >&2
				exit 2
				;;
		esac
	done

	if [[ -z "$out_dir" || $# -eq 0 ]]; then
		echo "Usage: $0 run-cli --out <DIR> -- <waytrans-args...>" >&2
		exit 2
	fi

	if [[ ! -x "$BIN_PATH" ]]; then
		echo "Binary not found at $BIN_PATH. Run '$0 build' first." >&2
		exit 1
	fi

	mkdir -p "$RUN_DIR/cache" "$RUN_DIR/config" "$out_dir"
	printf '%q ' "$BIN_PATH" "$@" > "$out_dir/command.txt"
	printf '\n' >> "$out_dir/command.txt"

	set +e
	XDG_CACHE_HOME="$RUN_DIR/cache" \
	XDG_CONFIG_HOME="$RUN_DIR/config" \
		"$BIN_PATH" "$@" > "$out_dir/stdout.txt" 2> "$out_dir/stderr.txt"
	local rc=$?
	set -e

	echo "$rc" > "$out_dir/exit_code.txt"
	echo "run-cli exit=$rc out=$out_dir"
}

cmd_mock_llm() {
	local port=""
	local delay_ms="0"
	local translation="Mock translation"
	local log_file=""

	while [[ $# -gt 0 ]]; do
		case "$1" in
			--port)
				port="$2"
				shift 2
				;;
			--delay-ms)
				delay_ms="$2"
				shift 2
				;;
			--translation)
				translation="$2"
				shift 2
				;;
			--log)
				log_file="$2"
				shift 2
				;;
			*)
				echo "Unknown option for mock-llm: $1" >&2
				exit 2
				;;
		esac
	done

	if [[ -z "$port" || -z "$log_file" ]]; then
		echo "Usage: $0 mock-llm --port <PORT> --delay-ms <MS> --translation <TEXT> --log <FILE>" >&2
		exit 2
	fi

	mkdir -p "$RUN_DIR" "$(dirname "$log_file")"
	: > "$log_file"

	python3 -u - "$port" "$delay_ms" "$translation" "$log_file" <<'PY' &
import http.server
import json
import re
import sys
import time

port = int(sys.argv[1])
delay_ms = int(sys.argv[2])
translation = sys.argv[3]
log_path = sys.argv[4]

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length).decode("utf-8", errors="replace")
        try:
            data = json.loads(raw)
        except (json.JSONDecodeError, TypeError):
            data = {}
        messages = data.get("messages", []) if isinstance(data, dict) else []
        text = "".join(message.get("content", "") for message in messages if isinstance(message, dict) and isinstance(message.get("content"), str))
        match = re.search(r"Lines to translate \((\d+)\):", text)
        count = max(1, int(match.group(1))) if match else 1
        with open(log_path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"ts": time.time(), "path": self.path, "body": raw}) + "\n")
        if delay_ms > 0:
            time.sleep(delay_ms / 1000.0)
        payload = {
            "choices": [
                {"message": {"content": json.dumps({"translations": [translation] * count})}}
            ]
        }
        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def log_message(self, format, *args):
        return

server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
server.serve_forever()
PY
	local pid=$!
	echo "$pid" > "$RUN_DIR/mock-llm.pid"

	local ready=0
	for _ in $(seq 1 30); do
		if ! is_pid_alive "$pid"; then
			echo "mock-llm exited prematurely" >&2
			exit 1
		fi
		if python3 -c "import socket; s=socket.create_connection(('127.0.0.1', $port), 0.1); s.close()" 2>/dev/null; then
			ready=1
			break
		fi
		sleep 0.1
	done

	if (( ready == 0 )); then
		echo "mock-llm failed to listen on 127.0.0.1:$port" >&2
		exit 1
	fi
	echo "mock-llm ready pid=$pid port=$port"
}

cmd_start_live() {
	resolve_tessdata_env
	local log_file=""
	while [[ $# -gt 0 ]]; do
		case "$1" in
			--log)
				log_file="$2"
				shift 2
				;;
			--)
				shift
				break
				;;
			*)
				echo "Unknown option for start-live: $1" >&2
				exit 2
				;;
		esac
	done

	if [[ -z "$log_file" ]]; then
		echo "Usage: $0 start-live --log <FILE> -- [extra-args...]" >&2
		exit 2
	fi

	if [[ ! -x "$BIN_PATH" ]]; then
		echo "Binary not found at $BIN_PATH. Run '$0 build' first." >&2
		exit 1
	fi

	if [[ "${WAYTRANS_VERIFY_ALLOW_SHARED_DISPLAY:-0}" != "1" ]]; then
		local existing_pid
		if existing_pid="$(user_live_pid)"; then
			echo "Refusing to start verification live session while user session pid=$existing_pid is active." >&2
			exit 1
		fi
	fi

	mkdir -p "$RUN_DIR/cache" "$RUN_DIR/config" "$(dirname "$log_file")"
	env -u RUST_LOG WAYTRANS_CAPTURE_BACKEND="${WAYTRANS_CAPTURE_BACKEND:-ext-copy}" \
	XDG_CACHE_HOME="$RUN_DIR/cache" \
	XDG_CONFIG_HOME="$RUN_DIR/config" \
		"$BIN_PATH" --live --no-tray -V "$@" > "$log_file" 2>&1 &
	local pid=$!
	echo "$pid" > "$RUN_DIR/waytrans-live.pid"

	local pid_file="$RUN_DIR/cache/waytrans/live.pid"
	for _ in $(seq 1 80); do
		if ! is_pid_alive "$pid"; then
			echo "waytrans live exited before readiness. Log tail:" >&2
			tail -n 20 "$log_file" >&2 || true
			exit 1
		fi
		if [[ -f "$pid_file" ]] && grep -q "Live capture backend:" "$log_file"; then
			local recorded
			recorded="$(tr -d '[:space:]' < "$pid_file" || true)"
			if [[ "$recorded" == "$pid" ]]; then
				echo "start-live ready pid=$pid"
				return 0
			fi
		fi
		sleep 0.1
	done

	echo "Timed out waiting for $pid_file and Live capture backend:" >&2
	tail -n 20 "$log_file" >&2 || true
	exit 1
}

cmd_stop_live() {
	resolve_tessdata_env
	local out_dir=""
	while [[ $# -gt 0 ]]; do
		case "$1" in
			--out)
				out_dir="$2"
				shift 2
				;;
			*)
				echo "Unknown option for stop-live: $1" >&2
				exit 2
				;;
		esac
	done

	if [[ -z "$out_dir" ]]; then
		echo "Usage: $0 stop-live --out <DIR>" >&2
		exit 2
	fi

	cmd_run_cli --out "$out_dir" -- --stop-live

	if [[ -f "$RUN_DIR/waytrans-live.pid" ]]; then
		local live_pid
		live_pid="$(tr -d '[:space:]' < "$RUN_DIR/waytrans-live.pid" || true)"
		for _ in $(seq 1 20); do
			if ! is_pid_alive "$live_pid"; then
				echo "stop-live confirmed pid=$live_pid exited"
				return 0
			fi
			sleep 0.1
		done
		echo "stop-live failed: pid=$live_pid still alive" >&2
		exit 1
	fi
}

cmd_cleanup() {
	if [[ -d "$RUN_DIR" ]]; then
		for pid_file in "$RUN_DIR"/*.pid; do
			[[ -e "$pid_file" ]] || continue
			local pid
			pid="$(tr -d '[:space:]' < "$pid_file" || true)"
			if is_pid_alive "$pid"; then
				kill -TERM "$pid" 2>/dev/null || true
				for _ in $(seq 1 20); do
					is_pid_alive "$pid" || break
					sleep 0.1
				done
				if is_pid_alive "$pid"; then
					kill -KILL "$pid" 2>/dev/null || true
				fi
			fi
		done
		rm -rf "$RUN_DIR"
	fi
	echo "Cleanup finished. Evidence preserved at: $EVIDENCE_DIR"
}

subcommand="${1:-}"
if [[ -z "$subcommand" ]]; then
	echo "Usage: $0 <build|doctor|run-cli|mock-llm|start-live|stop-live|cleanup> ..." >&2
	exit 2
fi
shift

case "$subcommand" in
	build) cmd_build "$@" ;;
	doctor) cmd_doctor "$@" ;;
	run-cli) cmd_run_cli "$@" ;;
	mock-llm) cmd_mock_llm "$@" ;;
	start-live) cmd_start_live "$@" ;;
	stop-live) cmd_stop_live "$@" ;;
	cleanup) cmd_cleanup "$@" ;;
	*)
		echo "Unknown subcommand: $subcommand" >&2
		exit 2
		;;
esac
