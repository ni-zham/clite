#!/usr/bin/env bash
# Build release archives of clite-rust (and, where it can be built, clite-desktop).
#
#   scripts/package.sh                      the host target only
#   scripts/package.sh --target T [...]     these Rust targets (repeatable)
#   scripts/package.sh --all                Linux, Windows and macOS, each one this machine
#                                           can build; the rest are skipped with a reason
#   scripts/package.sh --no-desktop         leave clite-desktop out
#   scripts/package.sh --require-desktop    fail when clite-desktop does not build
#   scripts/package.sh --out DIR            where the archives go (default: dist/)
#
# One archive per target: clite-rust-<version>-<target>.tar.gz (Linux, macOS) or .zip
# (Windows), holding the binaries, README.md, ROADMAP.md and LICENSE. The dashboard is inside
# the clite-rust binary. A SHA256SUMS file lists every archive.
#
# Nothing is signed and nothing is uploaded: the archives stay in the output folder.
#
# Cross-compiling needs the target's standard library (`rustup target add <T>`) and a linker
# and C compiler for it (rusqlite builds SQLite from source): for Windows the MinGW-w64
# toolchain, for macOS an osxcross SDK or `cargo zigbuild`. A target whose tools are missing
# is skipped, never half-built. clite-desktop needs the target's system webview libraries,
# so it is only built for the host, or for the other macOS architecture on a Mac.
#
# Runs with bash on Linux, macOS and Windows (Git Bash, MSVC toolchain): the Release workflow
# in .github/workflows/release.yml calls it once per target on a native runner.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

out="$root/dist"
desktop=1
targets=()
host="$(rustc -vV | sed -n 's/^host: //p')"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target) targets+=("$2"); shift 2 ;;
        --all)
            # On a Windows host with the MSVC toolchain, build the MSVC target; elsewhere the
            # MinGW one, which can be cross-compiled.
            windows=x86_64-pc-windows-gnu
            [[ "$host" == *-windows-msvc ]] && windows=x86_64-pc-windows-msvc
            targets+=(x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu "$windows"
                      x86_64-apple-darwin aarch64-apple-darwin); shift ;;
        --no-desktop) desktop=0; shift ;;
        --require-desktop) desktop=2; shift ;;
        --out) out="$2"; shift 2 ;;
        -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
        *) echo "unknown argument: $1 (try --help)" >&2; exit 2 ;;
    esac
done
[[ ${#targets[@]} -eq 0 ]] && targets=("$host")
mkdir -p "$out"
out="$(cd "$out" && pwd)"
target_dir="${CARGO_TARGET_DIR:-$root/target}"

version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ -n "$version" ]] || { echo "could not read the workspace version from Cargo.toml" >&2; exit 1; }

# True when the host's own toolchain builds this target without a cross compiler: the other
# macOS architecture on a Mac (Apple clang builds both), another MSVC target on Windows.
same_family() {
    [[ "$1" == "$host" ]] && return 0
    [[ "$1" == *-apple-darwin && "$host" == *-apple-darwin ]] && return 0
    [[ "$1" == *-windows-msvc && "$host" == *-windows-msvc ]] && return 0
    return 1
}

# sha256sum where it exists (Linux, Git Bash), else shasum (macOS); same output format.
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -- "$@"
    else
        shasum -a 256 -- "$@"
    fi
}

# Zip DIR (relative to the current folder) into ARCHIVE: zip, else 7-Zip (Windows runners),
# else PowerShell's Compress-Archive.
make_zip() {
    local archive="$1" dir="$2"
    if command -v zip >/dev/null 2>&1; then
        zip -qr "$archive" "$dir"
    elif command -v 7z >/dev/null 2>&1; then
        7z a -tzip -bso0 -bsp0 "$(native_path "$archive")" "$dir"
    elif command -v powershell >/dev/null 2>&1; then
        powershell -NoProfile -Command \
            "Compress-Archive -Path '$(native_path "$dir")' -DestinationPath '$(native_path "$archive")'"
    else
        echo "no zip tool found (zip, 7z or powershell)" >&2
        return 1
    fi
}

# A path as native Windows programs expect it under Git Bash; unchanged elsewhere.
native_path() {
    if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else echo "$1"; fi
}

# The C compiler cc-rs would use for a target, by its usual name.
c_compiler() {
    case "$1" in
        x86_64-pc-windows-gnu) echo x86_64-w64-mingw32-gcc ;;
        *-windows-msvc) echo cl ;;
        aarch64-unknown-linux-gnu) echo aarch64-linux-gnu-gcc ;;
        x86_64-apple-darwin) echo o64-clang ;;
        aarch64-apple-darwin) echo oa64-clang ;;
        *) echo cc ;;
    esac
}

# Why a target cannot be built here, or nothing when it can.
missing() {
    local target="$1"
    [[ "$target" == "$host" ]] && return 0
    if ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
        echo "its standard library is not installed (rustup target add $target)"
        return 0
    fi
    same_family "$target" && return 0
    local cc
    cc="$(c_compiler "$target")"
    if ! command -v "$cc" >/dev/null 2>&1; then
        echo "no C compiler/linker for it ($cc not found)"
    fi
}

built=()
skipped=()
for target in "${targets[@]}"; do
    reason="$(missing "$target")"
    if [[ -n "$reason" ]]; then
        echo "skip $target: $reason"
        skipped+=("$target: $reason")
        continue
    fi
    echo "build $target"
    env_args=()
    if ! same_family "$target"; then
        cc="$(c_compiler "$target")"
        upper="$(echo "$target" | tr 'a-z-' 'A-Z_')"
        env_args+=("CC_${target//-/_}=$cc" "CARGO_TARGET_${upper}_LINKER=$cc")
    fi
    # The ${a[@]+...} form keeps an empty array working under `set -u` in bash 3.2 (macOS).
    env ${env_args[@]+"${env_args[@]}"} cargo build --release --locked -p clite-cli --target "$target"
    bins=(clite-rust)
    if [[ $desktop -ge 1 ]] && same_family "$target"; then
        if cargo build --release --locked -p clite-desktop --features window --target "$target"; then
            bins+=(clite-desktop)
        elif [[ $desktop -eq 2 ]]; then
            echo "clite-desktop did not build for $target" >&2
            exit 1
        else
            echo "clite-desktop did not build for $target (system webview libraries missing?); packaging without it"
        fi
    fi

    exe=""
    [[ "$target" == *windows* ]] && exe=".exe"
    name="clite-rust-$version-$target"
    stage="$(mktemp -d)"
    mkdir -p "$stage/$name"
    for bin in "${bins[@]}"; do
        cp "$target_dir/$target/release/$bin$exe" "$stage/$name/"
    done
    cp README.md "$stage/$name/"
    cp ROADMAP.md LICENSE "$stage/$name/"
    if [[ "$target" == *windows* ]]; then
        archive="$out/$name.zip"
        rm -f "$archive"
        (cd "$stage" && make_zip "$archive" "$name")
    else
        archive="$out/$name.tar.gz"
        tar -C "$stage" -czf "$archive" "$name"
    fi
    rm -rf "$stage"
    built+=("$archive")
    echo "wrote $archive"
done

if [[ ${#built[@]} -gt 0 ]]; then
    (cd "$out" && sha256 "${built[@]##*/}" > SHA256SUMS)
    echo "checksums in $out/SHA256SUMS"
fi
for line in "${skipped[@]+"${skipped[@]}"}"; do
    echo "not built: $line"
done
[[ ${#built[@]} -gt 0 ]]
