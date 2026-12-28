#!/usr/bin/env bash
# waytrans Rust installer script
set -euo pipefail

PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
OLD_LIB_DIR="$PREFIX/lib/waytrans"
OCR_ENGINE="${WAYTRANS_OCR_ENGINE:-}"
AUTO_YES=0
SKIP_MODELS=0
ALLOW_STALE=0
CHECK_GIT_ONLY=0

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
    cat <<'EOF'
Usage: ./install.sh [options]
  --ocr-engine <E>   OCR models to set up: meiki, onnx, tesseract, or all (default: meiki if onnxruntime is installed, else tesseract)
  -y, --yes          Non-interactive mode (accept defaults without prompting)
  --skip-models      Install the binary only without downloading OCR models
  --allow-stale      Continue even when the git checkout is behind its upstream
  --check-git-only   Run only the git checkout freshness check and exit
  -h, --help         Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --ocr-engine)
            OCR_ENGINE="${2:?missing value for --ocr-engine}"
            shift 2
            ;;
        -y|--yes)
            AUTO_YES=1
            shift
            ;;
        --skip-models)
            SKIP_MODELS=1
            shift
            ;;
        --allow-stale)
            ALLOW_STALE=1
            shift
            ;;
        --check-git-only)
            CHECK_GIT_ONLY=1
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

check_git_checkout() {
    if git -C "$SCRIPT_DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        local branch head_sha upstream compare_ref behind
        branch="$(git -C "$SCRIPT_DIR" rev-parse --abbrev-ref HEAD)"
        head_sha="$(git -C "$SCRIPT_DIR" rev-parse --short HEAD)"
        upstream="$(git -C "$SCRIPT_DIR" rev-parse --abbrev-ref --symbolic-full-name '@{u}' 2>/dev/null || true)"
        echo "Git checkout: branch=$branch commit=$head_sha upstream=${upstream:-none}"
        if [[ "$branch" == "test" || "$branch" == "main" ]] && [[ -n "$upstream" ]] && [[ "${upstream##*/}" != "$branch" ]]; then
            if [ "$ALLOW_STALE" -eq 0 ]; then
                echo "Error: branch $branch tracks $upstream instead of origin/$branch." >&2
                echo "  Fix: git branch --set-upstream-to=origin/$branch $branch && git pull --ff-only" >&2
                echo "  Or pass --allow-stale to continue." >&2
                exit 1
            fi
        fi
        compare_ref=""
        if [[ -n "$upstream" ]]; then
            compare_ref="$upstream"
        elif [[ "$branch" == "test" || "$branch" == "main" ]] && git -C "$SCRIPT_DIR" rev-parse --verify "origin/$branch" >/dev/null 2>&1; then
            compare_ref="origin/$branch"
        fi
        if [[ -n "$compare_ref" ]]; then
            behind="$(git -C "$SCRIPT_DIR" rev-list --count "HEAD..$compare_ref" 2>/dev/null || echo 0)"
            if [ "$behind" -gt 0 ] && [ "$ALLOW_STALE" -eq 0 ]; then
                echo "Error: HEAD ($head_sha) is $behind commit(s) behind $compare_ref." >&2
                echo "  Fix: git pull --ff-only" >&2
                echo "  Or pass --allow-stale to continue." >&2
                exit 1
            fi
        fi
    fi
    if [ "$CHECK_GIT_ONLY" -eq 1 ]; then
        exit 0
    fi
}

echo "=== Installing waytrans ==="
check_git_checkout

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: cargo (Rust toolchain) is required to build waytrans."
    echo "  Arch/CachyOS: sudo pacman -S rust"
    exit 1
fi

missing=()
for cmd in grim slurp tesseract wl-copy; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        missing+=("$cmd")
    fi
done

has_ort=0
if (ldconfig -p 2>/dev/null || /sbin/ldconfig -p 2>/dev/null || /usr/sbin/ldconfig -p 2>/dev/null) | grep -q 'libonnxruntime\.so' \
    || [ -e /usr/lib/libonnxruntime.so ] \
    || [ -e /usr/lib64/libonnxruntime.so ] \
    || [ -e /usr/local/lib/libonnxruntime.so ]; then
    has_ort=1
fi

if [ ${#missing[@]} -gt 0 ]; then
    echo "Warning: The following runtime tools are not currently installed:"
    for m in "${missing[@]}"; do
        echo "   - $m"
    done
    echo ""
fi

if [ -z "$OCR_ENGINE" ]; then
    if [ "$has_ort" -eq 1 ]; then
        OCR_ENGINE="meiki"
    else
        OCR_ENGINE="tesseract"
    fi
fi

if [ "$has_ort" -eq 0 ]; then
    echo "Warning: libonnxruntime.so not found in ldconfig cache; neural OCR (meiki/onnx) is disabled and auto mode falls back to tesseract."
    echo "  Arch/CachyOS: sudo pacman -S onnxruntime-cpu"
    echo ""
fi

echo "Building release binary (waytrans-cli)..."
cargo build --release -p waytrans-cli --manifest-path "$SCRIPT_DIR/Cargo.toml"

mkdir -p "$BIN_DIR"
rm -rf "$OLD_LIB_DIR"
# Atomic replace avoids ETXTBSY if waytrans is currently running
cp "$SCRIPT_DIR/target/release/waytrans" "$BIN_DIR/waytrans.tmp"
chmod +x "$BIN_DIR/waytrans.tmp"
mv -f "$BIN_DIR/waytrans.tmp" "$BIN_DIR/waytrans"

INSTALLED_VER="$("$BIN_DIR/waytrans" --version 2>/dev/null || echo "waytrans")"
echo "Installed $INSTALLED_VER to $BIN_DIR/waytrans"

if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
    echo "Note: Make sure $BIN_DIR is added to your PATH in your shell config."
fi

setup_models_for() {
    local engine="$1"
    case "$engine" in
        meiki|onnx|tesseract)
            "$BIN_DIR/waytrans" --setup-models --ocr-engine "$engine"
            ;;
        all)
            "$BIN_DIR/waytrans" --setup-models --ocr-engine tesseract
            "$BIN_DIR/waytrans" --setup-models --ocr-engine onnx
            "$BIN_DIR/waytrans" --setup-models --ocr-engine meiki
            ;;
        *)
            echo "Error: unsupported --ocr-engine '$engine' (use meiki, onnx, tesseract, or all)" >&2
            exit 2
            ;;
    esac
}

if [ "$SKIP_MODELS" -eq 0 ]; then
    if [ "$AUTO_YES" -eq 1 ]; then
        setup_models_for "$OCR_ENGINE"
    else
        read -rp "Download Japanese OCR models for '$OCR_ENGINE' now? [Y/n]: " setup_choice || setup_choice="y"
        if [[ "$setup_choice" =~ ^[Yy]?$ ]]; then
            setup_models_for "$OCR_ENGINE"
        fi
    fi
fi

echo ""
echo "=== Installation Finished ==="
echo "Recommended Hyprland keybinds (~/.config/hypr/custom/keybinds.lua):"
echo "  hl.bind(\"SUPER + ALT + J\", hl.dsp.exec_cmd(HOME .. \"/.local/bin/waytrans -s ja -t en\"))"
echo "  hl.bind(\"SUPER + ALT + L\", hl.dsp.exec_cmd(HOME .. \"/.local/bin/waytrans --live -s ja -t en --ocr-engine ${OCR_ENGINE}\"))"
echo "  # Text-hooker / Ren'Py mode (zero OCR): waytrans --live --input clipboard -s ja -t en"
echo ""
