#!/bin/sh
set -eu

tag=$1
os=$2
arch=$3
binary=$4
notices=$5
output=$6
name=amesh-$tag-$os-$arch
case $os in windows) program=amesh.exe ;; *) program=amesh ;; esac
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p "$stage/$name/docs" "$stage/check" "$output"
install -m 755 "$binary" "$stage/$name/$program"
cp LICENSE "$stage/$name/"
cp "$notices" "$stage/$name/THIRD-PARTY-NOTICES"
cp docs/protocol-design.md docs/demo.svg docs/mesh.svg docs/collab.svg docs/amesh-mark.png "$stage/$name/docs/"
sed 's|docs/collab\.png|docs/collab.svg|g' README.md > "$stage/$name/README.md"
if [ "$os" = windows ]; then
    python -c 'import shutil, sys; shutil.make_archive(sys.argv[1], "zip", sys.argv[2], sys.argv[3])' \
        "$output/$name" "$stage" "$name"
    python -m zipfile -e "$output/$name.zip" "$stage/check"
else
    COPYFILE_DISABLE=1 tar -czf "$output/$name.tar.gz" -C "$stage" "$name"
    tar -xzf "$output/$name.tar.gz" -C "$stage/check"
fi
test "$("$stage/check/$name/$program" --version)" = "amesh ${tag#v}"
