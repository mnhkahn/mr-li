#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
BUILD_DIR="$SCRIPT_DIR/build"
OUT_APK="$BUILD_DIR/mrli-xgimi-launcher.apk"
KEYSTORE="${MR_LI_XGIMI_KEYSTORE:-$REPO_ROOT/.data/xgimi-launcher.keystore}"

find_java_home() {
    if [[ -n "${JAVA_HOME:-}" && -x "$JAVA_HOME/bin/javac" ]]; then
        echo "$JAVA_HOME"
        return 0
    fi
    for cand in \
        /usr/local/opt/openjdk \
        /opt/homebrew/opt/openjdk \
        "/Applications/Android Studio.app/Contents/jbr/Contents/Home"
    do
        if [[ -x "$cand/bin/javac" ]]; then
            echo "$cand"
            return 0
        fi
    done
    if command -v javac >/dev/null 2>&1 && /usr/libexec/java_home >/dev/null 2>&1; then
        /usr/libexec/java_home
        return 0
    fi
    echo "错误：未找到 JDK（javac）。请安装 OpenJDK（brew install openjdk）或设置 JAVA_HOME。" >&2
    return 1
}

find_sdk() {
    for cand in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Library/Android/sdk"; do
        if [[ -n "$cand" && -d "$cand/build-tools" && -d "$cand/platforms" ]]; then
            echo "$cand"
            return 0
        fi
    done
    echo "错误：未找到 Android SDK（需要 build-tools 和 platforms）。请设置 ANDROID_HOME。" >&2
    return 1
}

JAVA_HOME="$(find_java_home)"
export JAVA_HOME
export PATH="$JAVA_HOME/bin:$PATH"

ANDROID_SDK="$(find_sdk)"
BUILD_TOOLS_VER="$(ls -1 "$ANDROID_SDK/build-tools" | sort -V | tail -n 1)"
PLATFORM_VER="$(ls -1 "$ANDROID_SDK/platforms" | grep '^android-' | sort -V | tail -n 1)"
BUILD_TOOLS="$ANDROID_SDK/build-tools/$BUILD_TOOLS_VER"
ANDROID_JAR="$ANDROID_SDK/platforms/$PLATFORM_VER/android.jar"

if [[ ! -f "$ANDROID_JAR" ]]; then
    echo "错误：缺少 $ANDROID_JAR" >&2
    exit 1
fi

echo "==> 使用 JDK: $JAVA_HOME"
echo "==> 使用 Android SDK: $ANDROID_SDK (build-tools $BUILD_TOOLS_VER, $PLATFORM_VER)"

rm -rf "$BUILD_DIR"
mkdir -p "$BUILD_DIR/gen" "$BUILD_DIR/classes" "$BUILD_DIR/dex"

# 1. Compile and link Android resources
"$BUILD_TOOLS/aapt2" compile --dir "$SCRIPT_DIR/res" -o "$BUILD_DIR/res.zip"
"$BUILD_TOOLS/aapt2" link \
    -I "$ANDROID_JAR" \
    --manifest "$SCRIPT_DIR/AndroidManifest.xml" \
    --java "$BUILD_DIR/gen" \
    -o "$BUILD_DIR/unaligned.apk" \
    "$BUILD_DIR/res.zip"

# 2. Compile Java 8 sources (compatible with Android 5.0+ / XGIMI Android 8-9)
JAVA_FILES=()
while IFS= read -r f; do
    JAVA_FILES+=("$f")
done < <(find "$BUILD_DIR/gen" "$SCRIPT_DIR/src" -name '*.java' | sort)

"$JAVA_HOME/bin/javac" \
    --release 8 \
    -encoding UTF-8 \
    -classpath "$ANDROID_JAR" \
    -d "$BUILD_DIR/classes" \
    "${JAVA_FILES[@]}"

# 3. Convert .class to classes.dex via d8
CLASS_FILES=()
while IFS= read -r f; do
    CLASS_FILES+=("$f")
done < <(find "$BUILD_DIR/classes" -name '*.class' | sort)

"$BUILD_TOOLS/d8" \
    --min-api 21 \
    --lib "$ANDROID_JAR" \
    --output "$BUILD_DIR/dex" \
    "${CLASS_FILES[@]}"

# 4. Pack classes.dex into APK
/usr/bin/python3 - "$BUILD_DIR/unaligned.apk" "$BUILD_DIR/dex/classes.dex" <<'PY'
import sys, zipfile
apk_path, dex_path = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(apk_path, "a", compression=zipfile.ZIP_DEFLATED) as zf:
    zf.write(dex_path, "classes.dex")
PY

# 5. Zipalign
"$BUILD_TOOLS/zipalign" -f -p 4 "$BUILD_DIR/unaligned.apk" "$BUILD_DIR/aligned.apk"

# 6. Ensure persistent local debug keystore (keeps signature consistent across upgrades)
mkdir -p "$(dirname "$KEYSTORE")"
if [[ ! -f "$KEYSTORE" ]]; then
    echo "==> 生成本地签名密钥：$KEYSTORE"
    "$JAVA_HOME/bin/keytool" -genkeypair -v \
        -keystore "$KEYSTORE" \
        -storepass mrli1234 \
        -keypass mrli1234 \
        -alias mrli \
        -keyalg RSA \
        -keysize 2048 \
        -validity 10000 \
        -dname "CN=Mr.Li, OU=Home, O=Mr.Li, L=Beijing, S=Beijing, C=CN" >/dev/null 2>&1
fi

# 7. Sign & verify (v1 + v2 for full Android 8/9 compatibility)
"$BUILD_TOOLS/apksigner" sign \
    --ks "$KEYSTORE" \
    --ks-key-alias mrli \
    --ks-pass pass:mrli1234 \
    --key-pass pass:mrli1234 \
    --v1-signing-enabled true \
    --v2-signing-enabled true \
    --out "$OUT_APK" \
    "$BUILD_DIR/aligned.apk"

"$BUILD_TOOLS/apksigner" verify --verbose "$OUT_APK" >/dev/null

SIZE_BYTES="$(stat -f%z "$OUT_APK" 2>/dev/null || stat -c%s "$OUT_APK")"
echo "==> 构建成功：$OUT_APK (${SIZE_BYTES} bytes)"
