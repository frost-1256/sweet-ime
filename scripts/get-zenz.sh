#!/bin/sh
# Downloads a zenz model (by Miwa Keita, CC BY-SA 4.0) from Hugging Face and
# converts it for Sweet IME. Optional: without it Sweet IME converts with the
# dictionary lattice only.
#
#   get-zenz.sh [model] [output] [file]
#
# model:  Miwa-Keita/zenz-v3.1-xsmall (default, ~100 MB, fastest) or
#         Miwa-Keita/zenz-v3.1-small (~380 MB, more accurate, ~4x slower)
# output: the Sweet IME data directory for the current platform
# file:   a GPT-2 .gguf file in the repository to convert instead of the
#         safetensors model, such as ggml-model-Q8_0.gguf
set -eu

model=${1:-Miwa-Keita/zenz-v3.1-xsmall}
case $model in
    */*/* | */ | /* | *..* | *[!A-Za-z0-9._/-]*)
        echo "invalid model repository name: $model" >&2
        exit 1
        ;;
    */*) ;;
    *)
        echo "invalid model repository name: $model" >&2
        exit 1
        ;;
esac
file=${3:-}
case $(uname -s) in
    Darwin) data="$HOME/Library/Application Support/SweetIME" ;;
    *) data="${XDG_DATA_HOME:-$HOME/.local/share}/sweet-ime" ;;
esac
out=${2:-"$data/zenz.swz"}

here=$(cd "$(dirname "$0")" && pwd)
tool=
for t in "$here/../MacOS/sweet-zenz-pack" "$here/../../bin/sweet-zenz-pack" "$here/../target/release/sweet-zenz-pack" "$(command -v sweet-zenz-pack || true)"; do
    if [ -n "$t" ] && [ -x "$t" ]; then
        tool=$t
        break
    fi
done
if [ -z "$tool" ]; then
    echo "sweet-zenz-pack not found" >&2
    exit 1
fi

# Pinned commit revisions and SHA-256 hashes for built-in models.
pinned_rev() {
    case $1 in
        Miwa-Keita/zenz-v3.1-xsmall) echo "a728931c8b4867a53ca33d1ff3fe7360b0f15cd5" ;;
        Miwa-Keita/zenz-v3.1-small) echo "344612e331bf3ba752a9bfef6633c93c6b933ebb" ;;
        haruuuuu-1256/sweet-zenz-v1-small-gguf) echo "834fef186f409e1e256b8798dc2d5991a96b2a46" ;;
        haruuuuu-1256/sweet-zenz-v1.2-small-gguf) echo "a95969b5333420bde1fc2d4a2a4afe4494575ad1" ;;
        *) echo "main" ;;
    esac
}

pinned_sha256() {
    case "$1:$2" in
        Miwa-Keita/zenz-v3.1-xsmall:config.json) echo "f793a49ae5da26a64d24c832e63fa0418181e91e4e3df8f5586a0156a70b93dc" ;;
        Miwa-Keita/zenz-v3.1-xsmall:vocab.json) echo "67fd752abb091e649a9bb08bcb2b52b27cd6e3893ff5ee6e391e5555c0a90e0f" ;;
        Miwa-Keita/zenz-v3.1-xsmall:merges.txt) echo "dde8cf4cc72f4d6eb7461a1c7dde6847916f0ad405395238aaf67501e2803ca7" ;;
        Miwa-Keita/zenz-v3.1-xsmall:model.safetensors) echo "83d614498cd4cffead7c030539e37e802559db25843e8caf7a551e8549653210" ;;
        Miwa-Keita/zenz-v3.1-small:config.json) echo "1d8a326f5f6d20036467e37391239bf32d23e8a52c651242c6518bc5b85b17cd" ;;
        Miwa-Keita/zenz-v3.1-small:vocab.json) echo "67fd752abb091e649a9bb08bcb2b52b27cd6e3893ff5ee6e391e5555c0a90e0f" ;;
        Miwa-Keita/zenz-v3.1-small:merges.txt) echo "dde8cf4cc72f4d6eb7461a1c7dde6847916f0ad405395238aaf67501e2803ca7" ;;
        Miwa-Keita/zenz-v3.1-small:model.safetensors) echo "e167291de8e276ec30c5753a58fa5de39222a3829ff3ff433d347499f17b5e8f" ;;
        haruuuuu-1256/sweet-zenz-v1-small-gguf:ggml-model-Q8_0.gguf) echo "d9a7f0f50ab9a8ba9961db9044e96ed5053c3b37525210fb080dba5b595c4a48" ;;
        haruuuuu-1256/sweet-zenz-v1.2-small-gguf:ggml-model-Q8_0.gguf) echo "1d2c4ce15ef2d097e7ede009457164d2173b74b4646c5141c1c48e720fe1776f" ;;
        *) echo "" ;;
    esac
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "sha256sum or shasum not found" >&2
        return 1
    fi
}

echo "The model is licensed under CC BY-SA 4.0:"
echo "  https://huggingface.co/$model"
tmp=$(mktemp -d)
out_tmp=""
trap 'rm -rf "$tmp" "$out_tmp"' EXIT
if [ -n "$file" ]; then
    case $file in
        *[!A-Za-z0-9._-]* | .gguf) echo "not a .gguf file name: $file" >&2; exit 1 ;;
        *.gguf) ;;
        *) echo "not a .gguf file name: $file" >&2; exit 1 ;;
    esac
    files=$file
    source="$tmp/$file"
else
    files="config.json vocab.json merges.txt model.safetensors"
    source=$tmp
fi
rev=$(pinned_rev "$model")
for f in $files; do
    echo "downloading $f"
    curl -q -g -fsSL --retry 3 --tlsv1.2 --proto '=https' --proto-redir '=https' \
        --max-time 900 --max-filesize 500000000 \
        -o "$tmp/$f" "https://huggingface.co/$model/resolve/$rev/$f"
    want=$(pinned_sha256 "$model" "$f")
    if [ -n "$want" ]; then
        got=$(sha256_file "$tmp/$f")
        if [ "$got" != "$want" ]; then
            echo "SHA-256 mismatch for $f: expected $want, got $got" >&2
            exit 1
        fi
    else
        echo "warning: no pinned SHA-256 checksum for $model ($f)" >&2
    fi
done
out_dir=$(dirname "$out")
mkdir -p "$out_dir"
out_tmp=$(mktemp "$out_dir/.zenz.swz.XXXXXX")
"$tool" "$source" "$out_tmp"
mv -f "$out_tmp" "$out"
out_tmp=""
echo "installed $out"
