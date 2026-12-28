#!/bin/sh
# Builds the original C TailRTC library and a small host on it, then runs the
# Rust viewer against that host over loopback UDP.
# Needs cmake, a C compiler and OpenSSL 3 headers.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../../.." && pwd)
out="$root/target/c-interop"

cmake -S "$root/tailrtc" -B "$out/tailrtc" -DCMAKE_BUILD_TYPE=Release \
    -DTAILRTC_CRYPTO_BACKEND=openssl -DTAILRTC_BUILD_TESTS=OFF >/dev/null
cmake --build "$out/tailrtc" >/dev/null
cc -O2 -Wall -Wextra -I"$root/tailrtc/include" "$here/c_host.c" \
    "$out/tailrtc/libtailrtc.a" -lssl -lcrypto -lpthread -lm -o "$out/c_host"

cd "$root"
GOSHVIEW_C_HOST="$out/c_host" cargo test -p goshview-rtc --test interop_c -- --ignored --nocapture
