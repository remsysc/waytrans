#!/usr/bin/env bash
# waytrans Rust installer script
set -euo pipefail

PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
OLD_LIB_DIR="$PREFIX/lib/waytrans"
OCR_ENGINE="${WAYTRANS_OCR_ENGINE:-}"
AUTO_YES=0
SKIP_MODELS=0

usage() {
    cat <<'EOF'
Usage: ./install.sh [options]
  --ocr-engine <E>   OCR models to set up: meiki, onnx, tesseract, or all (default: meiki if onnxruntime is installed, else tesseract)
  -y, --yes          Non-interactive mode (accept defaults without prompting)
  --skip-models      Install the binary only without downloading OCR models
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

echo "=== Installing waytrans ==="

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

if [[ "$OCR_ENGINE" == "meiki" || "$OCR_ENGINE" == "onnx" || "$OCR_ENGINE" == "all" ]] && [ "$has_ort" -eq 0 ]; then
    echo "Warning: libonnxruntime.so not found in ldconfig cache (required for --ocr-engine meiki/onnx)."
    echo "  Arch/CachyOS: sudo pacman -S onnxruntime"
    echo ""
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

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
