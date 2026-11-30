#!/usr/bin/env bash
# Download pinned llama.cpp b12535 and PDFium 8165 into runtime/<target>/.
# Usage: scripts/fetch-runtime.sh [linux-x64|macos-arm64|macos-x64]
# The model weights are NOT downloaded here; use `ocr-tool models download`.
set -euo pipefail

LLAMA_VERSION="b12535"
PDFIUM_TAG="chromium/8165"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${OUT_DIR:-$ROOT/runtime}"

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux) echo "linux-x64" ;;
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "macos-arm64" ;;
        *) echo "macos-x64" ;;
      esac
      ;;
    *) echo "unsupported" ;;
  esac
}

TARGET="${1:-$(detect_target)}"
LLAMA_BASE="https://github.com/ggml-org/llama.cpp/releases/download/$LLAMA_VERSION"
PDFIUM_BASE="https://github.com/bblanchon/pdfium-binaries/releases/download/$PDFIUM_TAG"

case "$TARGET" in
  linux-x64)
    GPU_URL="$LLAMA_BASE/llama-$LLAMA_VERSION-bin-ubuntu-vulkan-x64.tar.gz"
    CPU_URL="$LLAMA_BASE/llama-$LLAMA_VERSION-bin-ubuntu-x64.tar.gz"
    PDFIUM_URL="$PDFIUM_BASE/pdfium-linux-x64.tgz"
    GPU_SHA="35da5b8e8dad996ed0d7c423188a72eaf71511231487d7b1e94e7319900d7cc2"
    GPU_SIZE="37487740"
    CPU_SHA="5cc6b603996adfe38108d3c76e37308736b034c959ca1c0353cd82af8db305d5"
    CPU_SIZE="23899232"
    PDFIUM_SHA="ba7865e16c0271daab75256790be06c26272190afe6e2a70eae0bb39bb99089c"
    PDFIUM_SIZE="3951977"
    ;;
  macos-arm64)
    GPU_URL="$LLAMA_BASE/llama-$LLAMA_VERSION-bin-macos-arm64.tar.gz"
    CPU_URL="$GPU_URL"
    PDFIUM_URL="$PDFIUM_BASE/pdfium-mac-univ.tgz"
    GPU_SHA="3486ab83d0e561e1771b1eafc6719804d89fb74e81c47aab7c1a418c96e6b532"
    GPU_SIZE="17335652"
    CPU_SHA="$GPU_SHA"
    CPU_SIZE="$GPU_SIZE"
    PDFIUM_SHA="80d88c4bec1876e04448523b76d1a70ece00bbc33e15301419d4fb9d2f8cc895"
    PDFIUM_SIZE="7394247"
    ;;
  macos-x64)
    GPU_URL="$LLAMA_BASE/llama-$LLAMA_VERSION-bin-macos-x64.tar.gz"
    CPU_URL="$GPU_URL"
    PDFIUM_URL="$PDFIUM_BASE/pdfium-mac-univ.tgz"
    GPU_SHA="f2a73ce33821adec95fb123d2ac8776ac0f70fab47c64bb1a84ccdcf4f96cd67"
    GPU_SIZE="13109389"
    CPU_SHA="$GPU_SHA"
    CPU_SIZE="$GPU_SIZE"
    PDFIUM_SHA="80d88c4bec1876e04448523b76d1a70ece00bbc33e15301419d4fb9d2f8cc895"
    PDFIUM_SIZE="7394247"
    ;;
  *)
    echo "Unsupported target '$TARGET' (use linux-x64, macos-arm64 or macos-x64; Windows: fetch-runtime.ps1)" >&2
    exit 2
    ;;
esac

CACHE="$ROOT/.tmp/runtime-download"
TARGET_DIR="$OUT_DIR/$TARGET"
mkdir -p "$CACHE" "$TARGET_DIR"

download() {
  local url="$1" destination="$2"
  if [[ ! -f "$destination" ]]; then
    echo "  downloading $url"
    curl -fL --retry 3 --retry-delay 2 -o "$destination" "$url"
  fi
}

# Verify a cached or freshly downloaded archive against the pinned size and
# SHA-256 before it is unpacked. A mismatch deletes the file and stops the
# script: the runtime never ships an archive that is not byte-for-byte pinned.
# Keep in sync with crates/ocr-app/src/runtime.rs.
verify_pin() {
  local archive="$1" expected_sha="$2" expected_size="$3" actual_size actual_sha
  actual_size="$(wc -c < "$archive" | tr -d '[:space:]')"
  if [[ "$actual_size" != "$expected_size" ]]; then
    rm -f "$archive"
    echo "runtime archive $archive has size $actual_size, expected $expected_size (pinned in crates/ocr-app/src/runtime.rs); deleted it" >&2
    exit 1
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual_sha="$(sha256sum "$archive" | awk '{print $1}')"
  else
    actual_sha="$(shasum -a 256 "$archive" | awk '{print $1}')"
  fi
  actual_sha="$(printf '%s' "$actual_sha" | tr 'A-F' 'a-f')"
  if [[ "$actual_sha" != "$expected_sha" ]]; then
    rm -f "$archive"
    echo "runtime archive $archive has SHA-256 $actual_sha, expected $expected_sha (pinned in crates/ocr-app/src/runtime.rs); deleted it" >&2
    exit 1
  fi
  echo "  verified $(basename "$archive")"
}

# llama.cpp release tarballs may nest everything under a top-level directory
# (e.g. llama-b12535/), so extract into a scratch directory and copy the
# directory that actually contains llama-server.
extract_llama() {
  local archive="$1" destination="$2" temp server
  temp="$(mktemp -d "${TMPDIR:-/tmp}/ocr-llama.XXXXXX")"
  tar -xzf "$archive" -C "$temp"
  server="$(find "$temp" -type f -name llama-server | head -n 1 || true)"
  if [[ -z "$server" ]]; then
    echo "llama-server missing in $archive" >&2
    rm -rf "$temp"
    exit 1
  fi
  mkdir -p "$destination"
  cp -R "$(dirname "$server")/." "$destination/"
  chmod +x "$destination/llama-server"
  rm -rf "$temp"
}

GPU_ARCHIVE="$CACHE/$(basename "$GPU_URL")"
CPU_ARCHIVE="$CACHE/$(basename "$CPU_URL")"
PDFIUM_ARCHIVE="$CACHE/$(basename "$PDFIUM_URL")"

echo "ocr-tool runtime: $TARGET -> $TARGET_DIR"
download "$GPU_URL" "$GPU_ARCHIVE"
download "$CPU_URL" "$CPU_ARCHIVE"
download "$PDFIUM_URL" "$PDFIUM_ARCHIVE"
verify_pin "$GPU_ARCHIVE" "$GPU_SHA" "$GPU_SIZE"
verify_pin "$CPU_ARCHIVE" "$CPU_SHA" "$CPU_SIZE"
verify_pin "$PDFIUM_ARCHIVE" "$PDFIUM_SHA" "$PDFIUM_SIZE"

mkdir -p "$TARGET_DIR/llama-vulkan" "$TARGET_DIR/llama-cpu" "$TARGET_DIR/pdfium"
echo "  extracting Vulkan/Metal build"
extract_llama "$GPU_ARCHIVE" "$TARGET_DIR/llama-vulkan"
echo "  extracting CPU build"
if [[ "$GPU_URL" == "$CPU_URL" ]]; then
  cp -R "$TARGET_DIR/llama-vulkan/." "$TARGET_DIR/llama-cpu/"
else
  extract_llama "$CPU_ARCHIVE" "$TARGET_DIR/llama-cpu"
fi

for dir in "$TARGET_DIR/llama-vulkan" "$TARGET_DIR/llama-cpu"; do
  if [[ ! -x "$dir/llama-server" ]]; then
    chmod +x "$dir/llama-server" 2>/dev/null || true
  fi
  [[ -x "$dir/llama-server" ]] || { echo "llama-server missing in $dir" >&2; exit 1; }
done

echo "  extracting PDFium"
tar -xzf "$PDFIUM_ARCHIVE" -C "$TARGET_DIR/pdfium"
if [[ ! -f "$TARGET_DIR/pdfium/lib/libpdfium.so" && ! -f "$TARGET_DIR/pdfium/lib/libpdfium.dylib" ]]; then
  echo "PDFium library not found under $TARGET_DIR/pdfium" >&2
  exit 1
fi

echo "Runtime ready: $TARGET_DIR"
