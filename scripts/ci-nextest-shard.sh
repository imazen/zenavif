#!/usr/bin/env bash
set -euo pipefail

scope=$1
shard=$2
profile=$3
features=${4:-}
cargo_args=()
if [[ -n $features ]]; then
    cargo_args+=(--features "$features")
fi

# Cargo's explicit --test selection also matches feature-disabled targets.
# Use the resolved feature set to select the same targets as an unsharded run.
targets=$(cargo metadata --locked --format-version 1 "${cargo_args[@]}" |
    jq -r --arg scope "$scope" --arg shard "$shard" '
        . as $graph
        | (if $scope == "workspace" then .workspace_members else .workspace_default_members end) as $members
        | .packages[]
        | select(.id as $id | $members | index($id))
        | .id as $id
        | ($graph.resolve.nodes[] | select(.id == $id) | .features) as $enabled
        | .targets[]
        | select(.test and (((.["required-features"] // []) - $enabled) | length == 0))
        | select(.kind == ["test"] and ((.name | test("^[a-m]")) == ($shard == "1")))
        | .name')
[[ -n $targets ]]

if [[ $scope == workspace ]]; then
    cargo_args+=(--workspace)
fi
if [[ $shard == 1 ]]; then
    cargo_args+=(--lib)
fi
while IFS= read -r target; do
    cargo_args+=(--test "$target")
done <<< "$(sort -u <<< "$targets")"

cargo nextest run --locked --profile "$profile" "${cargo_args[@]}"
