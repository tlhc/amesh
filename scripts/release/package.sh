#!/bin/sh
set -eu

tag=$1
os=$2
arch=$3
binary=$4
notices=$5
output=$6
name=amesh-$tag-$os-$arch
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p "$stage/$name/docs" "$output"
install -m 755 "$binary" "$stage/$name/amesh"
cp LICENSE "$stage/$name/"
cp "$notices" "$stage/$name/THIRD-PARTY-NOTICES"
cp docs/protocol-design.md docs/demo.svg docs/mesh.svg docs/collab.svg docs/amesh-mark.png "$stage/$name/docs/"
sed 's|docs/collab\.png|docs/collab.svg|g' README.md > "$stage/$name/README.md"
COPYFILE_DISABLE=1 tar -czf "$output/$name.tar.gz" -C "$stage" "$name"
mkdir "$stage/check"
tar -xzf "$output/$name.tar.gz" -C "$stage/check"
test "$("$stage/check/$name/amesh" --version)" = "amesh ${tag#v}"
