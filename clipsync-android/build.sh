#!/usr/bin/env bash
# Build the Android app: cross-compile the Rust engine, drop the .so into jniLibs, then Gradle.
#
# Gradle deliberately does NOT drive cargo. Keeping the two steps explicit means a Rust change is
# a visible rebuild rather than a stale .so silently shipping — the Android equivalent of the
# desktop trap where an un-rebuilt frontend looks like "the fix didn't work".
#
# Usage: bash clipsync-android/build.sh [install]
set -euo pipefail
cd "$(dirname "$0")/.."

export JAVA_HOME="${JAVA_HOME:-$HOME/Library/Java/JavaVirtualMachines/amazon-corretto-21.jdk/Contents/Home}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/29.0.14206865}"
GRADLE="${GRADLE:-$HOME/Library/Android/gradle/gradle-8.11.1/bin/gradle}"
ADB="$ANDROID_HOME/platform-tools/adb"
export PATH="$JAVA_HOME/bin:$HOME/.cargo/bin:$PATH"

echo "== 1/3 cross-compile the engine =="
cargo ndk -t arm64-v8a build --release -p clipsync-jni

echo "== 2/3 stage libclipsync_jni.so =="
mkdir -p clipsync-android/app/src/main/jniLibs/arm64-v8a
cp target/aarch64-linux-android/release/libclipsync_jni.so \
   clipsync-android/app/src/main/jniLibs/arm64-v8a/
ls -lh clipsync-android/app/src/main/jniLibs/arm64-v8a/libclipsync_jni.so | awk '{print "   .so:", $5}'

echo "== 3/3 gradle assembleRelease =="
cd clipsync-android
"$GRADLE" --no-daemon assembleRelease

APK=app/build/outputs/apk/release/app-release.apk
ls -lh "$APK" | awk '{print "   APK:", $5, $NF}'

if [ "${1:-}" = "install" ]; then
  echo "== install on the connected device =="
  "$ADB" install -r "$APK"
  "$ADB" shell am start -n com.clipsync.android/.MainActivity
fi
