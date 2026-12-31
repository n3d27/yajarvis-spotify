#!/bin/sh
# Сборка dist/jarvis-plugin-arm64.zip (plugin.json + spotify-plugin + модуль звука Android) под aarch64.
# Нужно: rustup с целью aarch64-unknown-linux-musl; zig в PATH (для C-зависимостей и модуля ALSA); zip.
set -eu
cd "$(dirname "$0")/.."
TARGET=aarch64-unknown-linux-musl
MODULE=libasound_module_pcm_jarvis.so
LIMIT=$((4 * 1024 * 1024))

SHIM=$(mktemp -d)
trap 'rm -rf "$SHIM"' EXIT
if command -v zig >/dev/null 2>&1; then
    # cc-rs делит CC по пробелам, а путь к репозиторию может их содержать:
    # кладём обёртки в каталог без пробелов.
    cp scripts/zcc.sh "$SHIM/zcc"
    cp scripts/zar.sh "$SHIM/zar"
    chmod 755 "$SHIM/zcc" "$SHIM/zar"
    export CC_aarch64_unknown_linux_musl="$SHIM/zcc"
    export AR_aarch64_unknown_linux_musl="$SHIM/zar"
fi
# Не вшивать в бинарник локальные пути сборщика (они попадают в сообщения о панике).
CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
# CARGO_ENCODED_RUSTFLAGS разделяет флаги символом 0x1f, поэтому пробелы в путях не ломают сборку.
SEP=$(printf '\037')
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$CARGO_HOME_DIR=/cargo${SEP}--remap-path-prefix=$PWD=/src${SEP}--remap-path-prefix=$HOME=/home"
cargo build --release --target "$TARGET"

BIN="target/$TARGET/release/spotify-plugin"
check_elf() {
    # ELF: магия 7f 45 4c 46, e_machine (смещение 18, little-endian) = 0xB7 (183, AArch64).
    magic=$(dd if="$1" bs=1 count=4 2>/dev/null | od -An -tx1 | tr -d ' \n')
    machine=$(dd if="$1" bs=1 skip=18 count=2 2>/dev/null | od -An -tx1 | tr -d ' \n')
    [ "$magic" = "7f454c46" ] || { echo "не ELF: $1" >&2; exit 1; }
    [ "$machine" = "b700" ] || { echo "не aarch64 (e_machine=$machine): $1" >&2; exit 1; }
}
check_elf "$BIN"
echo "ELF aarch64 OK"

command -v zig >/dev/null 2>&1 || { echo "нужен zig для сборки $MODULE" >&2; exit 1; }
cat > "$SHIM/alsa.c" << 'EOF'
int snd_pcm_ioplug_create(void) { return 0; }
int snd_pcm_ioplug_delete(void) { return 0; }
int snd_pcm_ioplug_set_param_list(void) { return 0; }
int snd_pcm_ioplug_set_param_minmax(void) { return 0; }
EOF
cat > "$SHIM/alsa.map" << 'EOF'
ALSA_0.9 {
  global:
    snd_pcm_ioplug_create;
    snd_pcm_ioplug_delete;
    snd_pcm_ioplug_set_param_list;
    snd_pcm_ioplug_set_param_minmax;
  local: *;
};
EOF
zig cc -target aarch64-linux-gnu.2.34 -fPIC -shared -Wl,-soname,libasound.so.2 \
    -Wl,--version-script="$SHIM/alsa.map" "$SHIM/alsa.c" -o "$SHIM/libasound.so.2"

rm -rf dist
mkdir -p dist/pkg
zig cc -target aarch64-linux-gnu.2.34 -Wall -Wextra -Werror -fPIC -DPIC -shared -Oz -s \
    extras/android/sink.c "$SHIM/libasound.so.2" -o "dist/pkg/$MODULE"
check_elf "dist/pkg/$MODULE"
cp plugin.json dist/pkg/
cp "$BIN" dist/pkg/spotify-plugin
chmod 755 dist/pkg/spotify-plugin
chmod 644 "dist/pkg/$MODULE"
(cd dist/pkg && zip -q -X ../jarvis-plugin-arm64.zip plugin.json spotify-plugin "$MODULE")
rm -rf dist/pkg

SIZE=$(wc -c < dist/jarvis-plugin-arm64.zip | tr -d ' ')
echo "dist/jarvis-plugin-arm64.zip: $SIZE байт"
[ "$SIZE" -le "$LIMIT" ] || { echo "архив больше 4 МБ" >&2; exit 1; }
# Без этого файла в релизе YaJarvis не обновляет плагин сам.
(cd dist && shasum -a 256 jarvis-plugin-arm64.zip > SHA256SUMS)
unzip -l dist/jarvis-plugin-arm64.zip
