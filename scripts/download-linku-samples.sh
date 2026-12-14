#!/bin/bash
set -euo pipefail
shopt -s nullglob dotglob

count_avif_files() {
    local dir="$1"
    # Match tests/linku_corpus.rs extension discovery: include regular files, dotfiles, symlinks, and dirs.
    find "$dir" -mindepth 1 -maxdepth 1 \( -name '*.avif' -o -name '*.avifs' \) -exec printf '%.0s1' {} + | wc -c | tr -d ' '
}

VERIFY_ONLY=0
if [ "${1:-}" = "--verify-only" ]; then
    VERIFY_ONLY=1
    shift
fi

normalize_dir_path() {
    local _outvar="$1"
    local p="$2"
    while :; do
        case "$p" in
            /) break ;;
            */) p="${p%/}" ;;
            */.) p="${p%/.}" ;;
            .) break ;;
            *) break ;;
        esac
        [ -n "$p" ] || { p="/"; break; }
    done
    printf -v "$_outvar" '%s' "$p"
}

reject_symlink_path() {
    local cur
    normalize_dir_path cur "$1"
    while [ -n "$cur" ] && [ "$cur" != "." ] && [ "$cur" != "/" ]; do
        # Allow standard macOS/Unix top-level symlinks (/var -> /private/var, /tmp -> /private/tmp, /etc -> /private/etc)
        case "$cur" in
            /var|/tmp|/etc) break ;;
        esac
        if [ -L "$cur" ]; then
            echo "ERROR: refusing symlink destination component $cur" >&2
            exit 1
        fi
        case "$cur" in
            */*) normalize_dir_path cur "${cur%/*}" ;;
            *) break ;;
        esac
    done
}

normalize_dir_path VECTORS_DIR "${1:-tests/vectors/link-u}"
reject_symlink_path "$VECTORS_DIR"
LINKU_REPO="${LINKU_REPO:-https://github.com/link-u/avif-sample-images.git}"

sha256_cmd() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

verify_manifest_checksums() {
    local dir="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        if sha256sum --help 2>&1 | grep -q -- '--strict'; then
            (cd "$dir" && sha256sum -c --strict .manifest >/dev/null 2>&1)
        else
            (cd "$dir" && sha256sum -c .manifest >/dev/null 2>&1)
        fi
    else
        (cd "$dir" && shasum -a 256 -c .manifest >/dev/null 2>&1)
    fi
}

verify_existing() {
    local dir="$1"
    local expected_sha="${2:-}"
    [ -d "$dir" ] || return 1
    [ -f "$dir/.complete" ] && [ -f "$dir/.manifest" ] || return 1

    # .complete must be a single line: "<resolved_sha> <count> <manifest_sha256>"
    if [ "$(wc -l < "$dir/.complete" | tr -d ' ')" -ne 1 ]; then
        return 1
    fi
    local complete_line
    complete_line=$(cat "$dir/.complete")
    if ! printf '%s\n' "$complete_line" | LC_ALL=C grep -Eq '^[0-9a-f]{40,64} [1-9][0-9]* [0-9a-f]{64}$'; then
        return 1
    fi

    local got_sha got_count got_manifest_sha extra=""
    read -r got_sha got_count got_manifest_sha extra <<< "$complete_line"
    [ -z "$extra" ] || return 1

    if [ -n "$expected_sha" ] && [ "$got_sha" != "$expected_sha" ]; then
        return 1
    fi
    if [ "$got_count" -le 100 ]; then
        return 1
    fi

    local disk_count
    disk_count=$(count_avif_files "$dir")
    if [ "$disk_count" -ne "$got_count" ]; then
        return 1
    fi

    local manifest_lines
    manifest_lines=$(wc -l < "$dir/.manifest" | tr -d ' ')
    if [ "$manifest_lines" -ne "$got_count" ]; then
        return 1
    fi

    local actual_manifest_sha
    actual_manifest_sha=$(cd "$dir" && sha256_cmd -- .manifest | awk '{print $1}')
    if [ "$actual_manifest_sha" != "$got_manifest_sha" ]; then
        return 1
    fi

    # Confirm every line in .manifest is "<64-hex>  <filename>.avif[s]" (or " *")
    # with no path separators, CRs, duplicate names, or missing trailing newline.
    if LC_ALL=C grep -Eqv '^[0-9a-f]{64} [ *][^/]+\.avifs?$' "$dir/.manifest"; then
        return 1
    fi
    awk -v expected="$got_count" '
        /\r/ { bad=1; exit }
        {
            fname = substr($0, 67)
            if (fname == "" || seen[fname]++) { bad=1; exit }
        }
        END { if (bad || NR != expected) exit 1 }
    ' "$dir/.manifest" || return 1

    verify_manifest_checksums "$dir"
}

if verify_existing "$VECTORS_DIR" "${LINKU_SHA:-}"; then
    disk_count=$(count_avif_files "$VECTORS_DIR")
    echo "link-u samples verified in $VECTORS_DIR ($disk_count files)"
    exit 0
fi

if [ "$VERIFY_ONLY" -eq 1 ]; then
    exit 1
fi

echo "Downloading link-u/avif-sample-images..."
mkdir -p "$VECTORS_DIR"

TMPDIR=$(mktemp -d)
tmp_file=""
tmp_manifest=""
tmp_complete=""
trap 'rm -rf "$TMPDIR"; rm -f "${tmp_file:-}" "${tmp_manifest:-}" "${tmp_complete:-}"' EXIT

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

# Clear only our own marker files before copying; never delete $VECTORS_DIR or unrelated files.
rm -f "$VECTORS_DIR/.complete" "$VECTORS_DIR/.manifest"

manifest_names=()
for f in "${src_files[@]}"; do
    name="${f##*/}"
    dest="$VECTORS_DIR/$name"
    if [ -L "$dest" ] || [ -d "$dest" ]; then
        echo "ERROR: refusing to overwrite existing symlink or directory at $dest" >&2
        exit 1
    fi
    # Copy to a fresh temp file and rename so pre-existing hardlinks are replaced, not modified in place.
    tmp_file=$(mktemp "$VECTORS_DIR/.tmp.XXXXXX")
    cp -- "$f" "$tmp_file"
    mv -f -- "$tmp_file" "$dest"
    tmp_file=""
    manifest_names+=("$name")
done

disk_count=$(count_avif_files "$VECTORS_DIR")
if [ "$disk_count" -ne "${#src_files[@]}" ]; then
    echo "ERROR: $VECTORS_DIR contains $disk_count AVIF files after copying ${#src_files[@]} upstream files; refusing to write manifest or completion marker" >&2
    exit 1
fi

tmp_manifest=$(mktemp "$VECTORS_DIR/.manifest.XXXXXX")
tmp_complete=$(mktemp "$VECTORS_DIR/.complete.XXXXXX")

(cd "$VECTORS_DIR" && sha256_cmd -- "${manifest_names[@]}" > "${tmp_manifest##*/}")
MANIFEST_SHA=$(cd "$VECTORS_DIR" && sha256_cmd -- "${tmp_manifest##*/}" | awk '{print $1}')
printf '%s %s %s\n' "$RESOLVED_SHA" "${#src_files[@]}" "$MANIFEST_SHA" > "$tmp_complete"

mv -f "$tmp_manifest" "$VECTORS_DIR/.manifest"
tmp_manifest=""
mv -f "$tmp_complete" "$VECTORS_DIR/.complete"
tmp_complete=""
echo "Downloaded ${#src_files[@]} AVIF files to $VECTORS_DIR ($RESOLVED_SHA)"
