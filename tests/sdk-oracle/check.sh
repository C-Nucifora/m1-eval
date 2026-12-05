#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

: "${1:?usage: check.sh /path/to/toolchain-target-inputs}"
sdk_root=$(cd "$1" && pwd)
cases_dir=$(cd "$(dirname "$0")" && pwd)
sdk="$sdk_root/sdk-01.04.00.0108"
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT

(cd "$sdk_root" && sha256sum --check "$cases_dir/sdk.sha256")
clang --target=powerpc-unknown-linux-gnu -mcpu=e500 -mspe -ffreestanding \
    -fno-pic -O2 -Wall -Werror -idirafter "$sdk/include" \
    -c "$cases_dir/cases.c" -o "$build/cases.o"
powerpc-linux-gnu-as -me500 -o "$build/start.o" "$cases_dir/start.s"
powerpc-linux-gnu-ld -m elf32ppc -static -e _start -o "$build/cases" \
    "$build/start.o" "$build/cases.o" --start-group "$sdk/lib/libecu.a" \
    "$sdk_root/vendor-runtime/libgcc.a" "$sdk/lib/libc.a" --end-group
qemu-ppc -cpu e500v2 "$build/cases" > "$build/actual.tsv"
diff -u "$cases_dir/expected.tsv" "$build/actual.tsv"

cc -std=c11 -O2 -Wall -Werror -idirafter "$sdk/include" \
    "$cases_dir/debounce.c" -o "$build/debounce"
"$build/debounce" > "$build/debounce.csv"
diff -u "$cases_dir/debounce.csv" "$build/debounce.csv"
