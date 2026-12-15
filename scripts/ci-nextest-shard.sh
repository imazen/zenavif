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

# Cargo's named selectors can include test-disabled or feature-disabled targets.
# Check both conditions before splitting the test harnesses by target name.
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
        | .kind[0] as $kind
        | if $kind == "bin" or $kind == "example" or $kind == "test" or $kind == "bench" then
            select((.name | test("^[a-m]")) == ($shard == "1"))
            | ["--" + $kind, .name] | @tsv
          else
            select($shard == "1") | "--lib"
          end')
[[ -n $targets ]]

if [[ $scope == workspace ]]; then
    cargo_args+=(--workspace)
fi
while IFS=$'\t' read -r selector target; do
    cargo_args+=("$selector")
    if [[ -n $target ]]; then
        cargo_args+=("$target")
    fi
done <<< "$(sort -u <<< "$targets")"

cargo nextest run --locked --profile "$profile" "${cargo_args[@]}"
