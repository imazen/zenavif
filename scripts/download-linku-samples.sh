#!/bin/bash
set -euo pipefail
shopt -s nullglob

VECTORS_DIR="${1:-tests/vectors/link-u}"
LINKU_REPO="https://github.com/link-u/avif-sample-images.git"

sha256_tool() {
    if command -v sha256sum >/dev/null 2>&1; then
        echo "sha256sum"
    else
        echo "shasum -a 256"
    fi
}

SHA_CMD="$(sha256_tool)"

verify_existing() {
    local dir="$1"
    local expected_sha="${2:-}"
    [ -d "$dir" ] || return 1
    [ -f "$dir/.complete" ] && [ -f "$dir/.manifest" ] || return 1
    local got_sha
    got_sha=$(head -n 1 "$dir/.complete")
    if [ -n "$expected_sha" ] && [ "$got_sha" != "$expected_sha" ]; then
        return 1
    fi
    (cd "$dir" && $SHA_CMD -c .manifest >/dev/null 2>&1)
}

if verify_existing "$VECTORS_DIR" "${LINKU_SHA:-}"; then
    COUNT=$(find "$VECTORS_DIR" -maxdepth 1 \( -name '*.avif' -o -name '*.avifs' \) | wc -l | tr -d ' ')
    echo "link-u samples verified in $VECTORS_DIR ($COUNT files)"
    exit 0
fi

if [ -d "$VECTORS_DIR" ] && [ -z "${LINKU_SHA:-}" ] && [ "$(find "$VECTORS_DIR" -maxdepth 1 -name '*.avif' 2>/dev/null | wc -l)" -gt 100 ]; then
    echo "link-u samples already present in $VECTORS_DIR ($(find "$VECTORS_DIR" -maxdepth 1 -name '*.avif' | wc -l) files)"
    exit 0
fi

echo "Downloading link-u/avif-sample-images..."
rm -rf "$VECTORS_DIR"
mkdir -p "$VECTORS_DIR"

TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT

if [ -n "${LINKU_SHA:-}" ]; then
    git init -q "$TMPDIR/link-u"
    git -C "$TMPDIR/link-u" remote add origin "$LINKU_REPO"
    git -C "$TMPDIR/link-u" fetch -q --depth 1 origin "$LINKU_SHA"
    git -C "$TMPDIR/link-u" checkout -q --detach FETCH_HEAD
    RESOLVED_SHA=$(git -C "$TMPDIR/link-u" rev-parse HEAD)
    if [ "$RESOLVED_SHA" != "$LINKU_SHA" ]; then
        echo "ERROR: fetched link-u commit '$RESOLVED_SHA', expected '$LINKU_SHA'" >&2
        exit 1
    fi
else
    git clone -q --depth=1 "$LINKU_REPO" "$TMPDIR/link-u"
    RESOLVED_SHA=$(git -C "$TMPDIR/link-u" rev-parse HEAD)
fi

src_files=("$TMPDIR/link-u/"*.avif "$TMPDIR/link-u/"*.avifs)
if [ "${#src_files[@]}" -le 100 ]; then
    echo "ERROR: expected >100 AVIF files in upstream checkout, found ${#src_files[@]}" >&2
    exit 1
fi

for f in "${src_files[@]}"; do
    cp -- "$f" "$VECTORS_DIR/"
done

dst_files=("$VECTORS_DIR/"*.avif "$VECTORS_DIR/"*.avifs)
if [ "${#dst_files[@]}" -ne "${#src_files[@]}" ]; then
    echo "ERROR: copied ${#dst_files[@]} files, expected ${#src_files[@]}" >&2
    exit 1
fi

(cd "$VECTORS_DIR" && $SHA_CMD -- *.avif *.avifs > .manifest)
printf '%s\n' "$RESOLVED_SHA" > "$VECTORS_DIR/.complete"
echo "Downloaded ${#dst_files[@]} AVIF files to $VECTORS_DIR ($RESOLVED_SHA)"
