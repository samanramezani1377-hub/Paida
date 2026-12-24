#!/usr/bin/env bash
# Puts one report file on the "reports" branch, so it can be read with git.
# usage: publish.sh <file> <name>   (needs GH_TOKEN with contents: write)
set -euo pipefail
file=$(realpath "$1")
name=$2
dir=$(mktemp -d)
url="https://x-access-token:${GH_TOKEN}@github.com/${GITHUB_REPOSITORY}.git"
for attempt in 1 2 3 4 5; do
  rm -rf "$dir"
  if ! git clone -q --depth 1 --branch reports "$url" "$dir"; then
    git init -q -b reports "$dir"
    git -C "$dir" remote add origin "$url"
  fi
  cp "$file" "$dir/$name"
  git -C "$dir" add -A
  if git -C "$dir" diff --cached --quiet; then exit 0; fi
  git -C "$dir" -c user.name=github-actions \
    -c "user.email=41898282+github-actions[bot]@users.noreply.github.com" \
    commit -q -m "$name from run $GITHUB_RUN_ID"
  if git -C "$dir" push -q origin reports; then exit 0; fi
  sleep $((attempt * 3))
done
exit 1
