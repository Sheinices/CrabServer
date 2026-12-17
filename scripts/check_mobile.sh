#!/bin/sh
# Exercise the real Java JNI and Swift entry points on a macOS build host.
set -eu

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-"$PWD/target/mobile"}"
unset IPHONEOS_DEPLOYMENT_TARGET TVOS_DEPLOYMENT_TARGET
export MACOSX_DEPLOYMENT_TARGET="$(sw_vers -productVersion)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

cargo rustc --manifest-path mobile/Cargo.toml --locked --lib --features android \
    --crate-type cdylib --crate-type staticlib
libs="$CARGO_TARGET_DIR/debug"
javac --release 8 -encoding UTF-8 -d "$work" scripts/mobile/Context.java \
    mobile/android/org/crabserver/CrabServerKit.java scripts/mobile/Smoke.java
java -Xcheck:jni -Djava.library.path="$libs" -classpath "$work" Smoke "$work"

ln -s "$libs/libcrabserver_kit.a" "$work/libCrabServerKit.a"
xcrun swiftc -I mobile/ios/include -L "$work" scripts/mobile/Smoke.swift -o "$work/smoke"
"$work/smoke"
