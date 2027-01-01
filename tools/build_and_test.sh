#!/usr/bin/env bash
# Runs the host tests, then builds the APK. Linux, or WSL2 on Windows.
#   tools/build_and_test.sh          tests and APK
#   tools/build_and_test.sh test     only the tests
#   tools/build_and_test.sh apk      only the APK
# The tests have parts, which GitHub runs at the same time:
#   tools/build_and_test.sh host|device|lazy
# Needs rustup. With g++ and the Vulkan headers and loader, the GPU tests also
# compare a Vulkan device with the reference. The APK needs JDK 17 or newer and
# an Android SDK in ANDROID_HOME (default ~/Android/Sdk) with the packages
#   platforms;android-35 build-tools;34.0.0 cmake;3.22.1 ndk;28.2.13676358
set -euo pipefail
cd "$(dirname "$0")/.."
what=${1:-all}
case $what in
all | test | apk | host | device | lazy) ;;
*) echo "Use: all, test, apk, host, device or lazy" >&2; exit 2 ;;
esac
# Whether this part of the tests was asked for.
part() { [[ $what = all || $what = test || $what = "$1" ]]; }
[ "$(uname -s)" = Linux ] || { echo "This needs Linux, or WSL2 on Windows." >&2; exit 1; }
command -v rustup >/dev/null || { echo "Install rustup first: https://rustup.rs" >&2; exit 1; }
rust=1.85.1
logs=target/build-and-test
mkdir -p "$logs"
rustup toolchain install "$rust" --profile minimal
failed=0
# Name, then the command. The last lines are shown if it fails.
step() {
    local name=$1
    shift
    echo "== $name"
    if "$@" >"$logs/$name.log" 2>&1; then
        echo "   passed"
    else
        echo "   FAILED, see $logs/$name.log"
        tail -n 40 "$logs/$name.log"
        failed=1
    fi
}
if part host; then
    step workspace-tests cargo "+$rust" test --offline --workspace --no-fail-fast --features emulator-cli/replay-submit
fi
if part device || part lazy; then
    if g++ -std=c++17 -O1 -I native/gpu-lab/src tools/draw-run/draw_run.cpp \
        native/gpu-lab/src/draw_device.cpp -lvulkan -o "$logs/draw_run" 2>"$logs/draw-run.log"; then
        gpu=(cargo "+$rust" test --offline -p emulator-gpu --lib)
        tool=EMU_DRAW_RUN=$PWD/$logs/draw_run
        if part device; then
            step gpu-checked env "$tool" "${gpu[@]}"
        fi
        if part lazy; then
            step gpu-lazy env "$tool" EMU_DRAW_LAZY=1 "${gpu[@]}"
            # Twice with one file: the second run starts with the pipelines of the first.
            rm -f "$logs/pipelines"
            for run in gpu-vertices gpu-vertices-again; do
                step "$run" env "$tool" EMU_DRAW_CACHE="$PWD/$logs/pipelines" \
                    "${gpu[@]}" vertex_programs_on_a_device_agree
            done
            step pipelines-kept test -s "$logs/pipelines"
        fi
    elif [ "$what" = device ] || [ "$what" = lazy ]; then
        cat "$logs/draw-run.log" >&2
        echo "The device tests need g++ and the Vulkan development files." >&2
        exit 1
    else
        echo "== GPU device tests SKIPPED: need g++ and the Vulkan development files"
    fi
fi
if [ "$failed" = 1 ]; then
    echo "Some tests failed. No APK was built. Logs: $logs"
    exit 1
fi
if [ "$what" = all ] || [ "$what" = apk ]; then
    export ANDROID_HOME=${ANDROID_HOME:-$HOME/Android/Sdk}
    export ANDROID_SDK_ROOT=$ANDROID_HOME
    [ -d "$ANDROID_HOME" ] || { echo "No Android SDK in $ANDROID_HOME" >&2; exit 1; }
    signer=8e9ada22866d3aa7d5420ca5d2dd2d03c9657f1ed21472190ee0212e972a159a
    rustup target add --toolchain "$rust" aarch64-linux-android x86_64-linux-android
    step apk bash android/gradlew -p android --max-workers=2 --console=plain \
        :gpu-lab:testDebugUnitTest :gpu-lab:assembleDebug
    [ "$failed" = 0 ] || exit 1
    apk=android/gpu-lab/build/outputs/apk/debug/gpu-lab-debug.apk
    echo "APK: $apk"
    certificates=$("$ANDROID_HOME/build-tools/34.0.0/apksigner" verify --print-certs "$apk")
    if ! grep -q "$signer" <<<"$certificates"; then
        echo "WARNING: signed with another key than the releases. It cannot update an"
        echo "installed release, and removing that one deletes its data on the phone."
        [ "${EMU_RELEASE_KEY:-}" != required ] || exit 1
    fi
fi
echo "Done."
