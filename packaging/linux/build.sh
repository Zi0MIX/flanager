#!/bin/sh
# Build one deb and one rpm with nfpm. Run from the repository root:
#   packaging/linux/build.sh <version> <agent|desktop> <program> <output dir>
set -eu
version=$1 component=$2 PROGRAM=$3 out=$4
case $component in
    agent) name=flanager-agent ;;
    desktop) name=flanager ;;
    *) echo "unknown component: $component" >&2; exit 1 ;;
esac
VERSION=$version
MARKER=$(mktemp)
trap 'rm -f "$MARKER"' EXIT
export VERSION PROGRAM MARKER
mkdir -p "$out"
for format in deb rpm; do
    # How the updater recognizes this installation (flanager-update, installed.rs).
    echo "$format $version" >"$MARKER"
    nfpm package --config "packaging/linux/$component.yaml" --packager "$format" \
        --target "$out/$name-v$version-linux-x86_64.$format"
done
