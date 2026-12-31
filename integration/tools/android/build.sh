#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
FSX_CHECKOUTS=${FSX_CHECKOUTS:-"$ROOT_DIR/../.."}
FRIZ_DIR=$(realpath -e -- "${FRIZ_DIR:-"$FSX_CHECKOUTS/friz"}")
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT_DIR/target"}
FRIZ_TARGET_DIR=${FRIZ_CARGO_TARGET_DIR:-"$CARGO_TARGET_DIR"}
TARGET=${ANDROID_TARGET:-aarch64-linux-android}
MODE=${1:-build}

case "$MODE" in
check | build) ;;
*)
	echo "usage: build.sh [check|build]" >&2
	exit 2
	;;
esac

if ! rustup target list --installed | grep -qx "$TARGET"; then
	echo "Rust target $TARGET is not installed; run: rustup target add $TARGET" >&2
	exit 1
fi

build_one() {
	local repo=$1
	shift
	if [[ "$MODE" == "check" ]]; then
		(cd -- "$repo" && cargo check --target "$TARGET" --no-default-features "$@")
	elif [[ "$TARGET" == aarch64-linux-android ]] && command -v cargo-ndk >/dev/null 2>&1; then
		(cd -- "$repo" && cargo ndk -t arm64-v8a build --release --no-default-features "$@")
	else
		local linker_var="CARGO_TARGET_${TARGET^^}_LINKER"
		linker_var=${linker_var//-/_}
		if [[ -z "${!linker_var:-}" ]]; then
			echo "Install cargo-ndk or set $linker_var to the Android linker" >&2
			return 1
		fi
		(cd -- "$repo" && cargo build --release --target "$TARGET" --no-default-features "$@")
	fi
}

build_one "$FSX_CHECKOUTS/tree" --locked --bin tree
build_one "$FSX_CHECKOUTS/twig" --locked --bin twig
build_one "$FSX_CHECKOUTS/unearth" --locked --bin unearth
build_one "$FSX_CHECKOUTS/copy" --locked --bin copy-rs
CARGO_TARGET_DIR="$FRIZ_TARGET_DIR" build_one "$FRIZ_DIR" --locked --bin friz

if [[ "$MODE" == "build" ]]; then
	echo "Android binaries built for $TARGET."
	echo "fsx: $CARGO_TARGET_DIR/$TARGET/release/{tree,unearth,twig,copy-rs}"
	echo "friz: $FRIZ_TARGET_DIR/$TARGET/release/friz"
fi
