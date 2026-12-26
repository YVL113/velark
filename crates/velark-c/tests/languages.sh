#!/usr/bin/env bash
# Build the library and use it from C and C++, all on loopback.
# Run it at the root of the repository.
set -euo pipefail

cargo build --locked --release -p velark-c --features kit
crate=$PWD/crates/velark-c
built=${CARGO_TARGET_DIR:-$PWD/target}/release
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
case $(uname -s) in
Darwin) library=libvelark_c.dylib ;;
Linux) library=libvelark_c.so ;;
*) library=velark_c.dll ;;
esac
cp "$built/$library" "$work"
cd "$work"
export LD_LIBRARY_PATH=$work DYLD_LIBRARY_PATH=$work
strict=(-Wall -Wextra -Wpedantic -Werror "-I$crate/include")

echo "== C"
"${CC:-cc}" -std=c99 "${strict[@]}" "$crate/examples/echo.c" "$library" -o echo.exe
./echo.exe
"${CC:-cc}" -std=c99 "${strict[@]}" "$crate/examples/room.c" "$library" -o room.exe
./room.exe

echo "== C++"
cat > header.cpp <<'CPP'
#include "velark_kit.h"
static_assert(sizeof(void *) != 8 || sizeof(velark_event) == 72, "the layout that Rust has");
static_assert(sizeof(void *) != 8 || sizeof(velark_kit_event) == 136, "this one too");
int main() { return velark_abi() == VELARK_ABI ? 0 : 1; }
CPP
"${CXX:-c++}" -std=c++11 "${strict[@]}" header.cpp "$library" -o header.exe
./header.exe
