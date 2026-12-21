#!/usr/bin/env bash
# rebuilds.sh <file>: what a one-line edit to the file rebuilds, held to the build's bar.
set -euo pipefail
file=$(realpath -m -- "${1:?usage: rebuilds.sh <file>}")
cd "$(dirname "$0")/.."
file=$(realpath -m --relative-to=. -- "$file")
if [ ! -f "$file" ]; then
    echo "no such file: $file" >&2
    exit 1
fi
if ! git ls-files --error-unmatch -- "$file" > /dev/null 2>&1; then
    echo "$file is untracked, so the flake cannot see it: an edit rebuilds nothing"
    exit 0
fi
# A fresh probe each run, so its derivations are never already built.
case "$file" in
    *.rs) probe="// probe $(date +%s%N)" ;;
    *.lock | *.json) echo "$file takes no comment line; edit it for real and compare by hand" >&2; exit 1 ;;
    *) probe="# probe $(date +%s%N)" ;;
esac
# crane's dummy source, which the deps derivations build from, drops what this probe adds.
if [ "$(basename "$file")" = Cargo.toml ]; then
    echo "a comment stands in only for an edit crane drops: a comment, a lint or package metadata;"
    echo "one it keeps (dependencies, features, profiles, edition, targets, patches) also rebuilds the dev deps derivation"
fi
checks=".#checks.$(nix eval --impure --raw --expr builtins.currentSystem)"
drvs() { nix eval --json "$checks" --apply 'cs: builtins.mapAttrs (_: c: c.drvPath) cs'; }
before=$(drvs)
# Everything built first, so what nix then plans to build is the edit's doing alone.
mapfile -t all < <(jq -r --arg c "$checks" 'keys[] | "\($c).\(.)"' <<< "$before")
nix build --no-link --quiet "${all[@]}"
backup=$(mktemp)
cp -p "$file" "$backup"
trap 'cp -p "$backup" "$file"; rm -f "$backup"' EXIT
echo "$probe" >> "$file"
after=$(drvs)
changed=$(jq -rn --argjson a "$before" --argjson b "$after" '$a | keys[] | select($a[.] != $b[.])')
if [ -z "$changed" ]; then
    echo "an edit to $file changes no check"
    exit 0
fi
mapfile -t changed <<< "$changed"
echo "an edit to $file changes: ${changed[*]}"
status=0
# What the edit may reach. A member's file: fmt and the checks of every member built on it,
# by cargo's graph. A build input: anything. Any other file: nothing.
case "$file" in
    Cargo.toml | */Cargo.toml | *.nix | clippy.toml | deny.toml | .config/*) ;;
    *)
        reach=$(cargo metadata --format-version 1 --no-deps | jq -r --arg abs "$PWD/$file" '
            [.packages[] | {name, dir: (.manifest_path | rtrimstr("Cargo.toml")),
                deps: [.dependencies[] | select(.path) | {dir: "\(.path)/", dev: (.kind == "dev")}]}] as $ws
            | ([$ws[] | select(.dir as $d | $abs | startswith($d))] | max_by(.dir | length) | .name) as $own
            | if $own == null then empty else
                def on(dev): [$ws[] | {key: .name,
                    value: [.deps[] | select(.dev == dev) | .dir as $d | $ws[] | select(.dir == $d) | .name]}]
                    | from_entries;
                on(false) as $g | on(true) as $dev
                | def up($s): ([$ws[].name | select(. as $n | $g[$n] | any(. as $d | $s | index($d)))] + $s | unique) as $n
                    | if $n == $s then $s else up($n) end;
                up([$own]) as $r
                | $r[], ($ws[].name | select(. as $n | ($r | index($n)) or ($dev[$n] | any(. as $d | $r | index($d)))) | "\(.)+dev"), "fmt"
              end')
        # A check without dev-dependencies builds its member's closure; clippy and the tests add its dev-dependencies'.
        owners=$(nix eval --json "$checks" --apply 'cs: builtins.mapAttrs (n: c: if c ? member then c.member + (if c.devDependencies or false then "+dev" else "") else n) cs')
        for c in "${changed[@]}"; do
            if ! grep -qxF "$(jq -r --arg c "$c" '.[$c]' <<< "$owners")" <<< "$reach"; then
                echo "  $c should not change" >&2
                status=1
            fi
        done
        ;;
esac
targets=("${changed[@]/#/$checks.}")
plan=$(nix build --dry-run "${targets[@]}" 2>&1)
built=$(sed -n '/will be built/,/will be fetched/p' <<< "$plan" | grep -o '/nix/store/[^ ]*\.drv') || {
    echo "nix plans to build nothing for changed checks:" >&2
    echo "$plan" >&2
    exit 1
}
nix build --no-link --quiet "${targets[@]}"
members=$(cargo metadata --format-version 1 --no-deps | jq -r '.packages[].name')
wide=$(nix eval --json "$checks" --apply 'cs: map (c: c.drvPath) (builtins.filter (c: c.compilesMembers or false) (builtins.attrValues cs))')
while read -r drv; do
    log=$(nix log "$drv" 2> /dev/null) || {
        echo "  no build log for $drv" >&2
        status=1
        continue
    }
    # Cargo colours the stored log, as the builder runs on a pty.
    crates=$(sed 's/\x1b\[[0-9;]*m//g' <<< "$log" | awk '$1 == "Compiling" || $1 == "Checking" { print $2 }' | sort -u)
    if [ -z "$crates" ]; then
        # A cargo run that finishes having compiled nothing took stale artifacts as fresh.
        if sed 's/\x1b\[[0-9;]*m//g' <<< "$log" | grep -q '^ *Finished '; then
            echo "  $drv compiles nothing" >&2
            status=1
        fi
        continue
    fi
    name=$(basename "$drv" .drv)
    echo "  ${name#*-} compiles: $(paste -sd ' ' <<< "$crates")"
    if grep -qvxF -f <(echo "$members") <<< "$crates" || {
        [ "$(wc -l <<< "$crates")" -gt 1 ] && ! jq -e --arg d "$drv" 'any(. == $d)' <<< "$wide" > /dev/null
    }; then
        echo "    more than its own crate" >&2
        status=1
    fi
done <<< "$built"
exit "$status"
