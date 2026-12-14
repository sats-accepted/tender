#!/usr/bin/env bash
# bench-check.sh [runs] [file...]: time incremental `nix flake check` and `just rust-check` on comment probes.
set -euo pipefail

runs=${1-3}
if ! [[ $runs =~ ^[1-9][0-9]*$ ]]; then
    echo "usage: bench-check.sh [runs>=1] [file...]" >&2
    exit 1
fi
if [ "$#" -gt 0 ]; then
    shift
fi

repo_root=$(cd "$(dirname "$0")/.." && pwd)
if [ "$#" -gt 0 ]; then
    files=()
    for arg in "$@"; do
        files+=("$(realpath -m --relative-to="$repo_root" -- "$arg")")
    done
else
    files=("crates/api/src/lib.rs" "crates/node/src/lib.rs")
fi

cd "$repo_root"

for file in "${files[@]}"; do
    if [ ! -f "$file" ]; then
        echo "no such file: $file" >&2
        exit 1
    fi
    if ! git ls-files --error-unmatch -- "$file" > /dev/null 2>&1; then
        echo "$file is untracked; the flake only sees tracked files" >&2
        exit 1
    fi
    case "$file" in
        *.lock | *.json)
            echo "$file takes no comment line" >&2
            exit 1
            ;;
    esac
done

active_file=""
active_backup=""
log_file=$(mktemp)

restore_active() {
    if [ -n "$active_backup" ] && [ -f "$active_backup" ]; then
        if [ -n "$active_file" ]; then
            cp -p "$active_backup" "$active_file"
        fi
        rm -f "$active_backup"
    fi
    active_file=""
    active_backup=""
}

cleanup() {
    restore_active
    rm -f "$log_file"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

now_ms() {
    echo $(( $(date +%s%N) / 1000000 ))
}

time_cmd() {
    local start end status=0
    start=$(now_ms)
    "$@" > "$log_file" 2>&1 || status=$?
    end=$(now_ms)
    if [ "$status" -ne 0 ]; then
        echo "command failed ($status): $*" >&2
        cat "$log_file" >&2
        exit "$status"
    fi
    echo $(( end - start ))
}

summarize_ms() {
    local -n arr=$1
    local sorted=()
    mapfile -t sorted < <(printf '%s\n' "${arr[@]}" | sort -n)
    local n=${#sorted[@]}
    local p50_idx=$(( (n * 50 + 99) / 100 - 1 ))
    local p95_idx=$(( (n * 95 + 99) / 100 - 1 ))
    printf 'samples=%-3d min_ms=%-7d p50_ms=%-7d p95_ms=%-7d max_ms=%-7d' \
        "$n" "${sorted[0]}" "${sorted[$p50_idx]}" "${sorted[$p95_idx]}" "${sorted[$((n - 1))]}"
}

checks=".#checks.$(nix eval --impure --raw --expr builtins.currentSystem)"
drvs() { nix eval --json "$checks" --apply 'cs: builtins.mapAttrs (_: c: c.drvPath) cs'; }

echo "# incremental check timing benchmark (runs=$runs)"

before=$(drvs)
mapfile -t all_checks < <(jq -r --arg c "$checks" 'keys[] | "\($c).\(.)"' <<< "$before")
nix build --no-link --quiet "${all_checks[@]}"
just rust-check > "$log_file" 2>&1 || { cat "$log_file" >&2; exit 1; }

headers_ms=$(time_cmd just check-headers)
hygiene_ms=$(time_cmd just check-hygiene)
docs_ms=$(time_cmd just check-docs)
cached_nix_ms=$(time_cmd nix flake check)
echo "baseline check-headers_ms=$headers_ms check-hygiene_ms=$hygiene_ms check-docs_ms=$docs_ms cached_nix_flake_check_ms=$cached_nix_ms"

append_probe() {
    local file=$1 probe
    if [ -s "$file" ] && [ -n "$(tail -c 1 "$file")" ]; then
        printf '\n' >> "$file"
    fi
    case "$file" in
        *.rs) probe="// probe $(date +%s%N)" ;;
        *) probe="# probe $(date +%s%N)" ;;
    esac
    printf '%s\n' "$probe" >> "$file"
}

for file in "${files[@]}"; do
    nix_times=()
    rust_times=()
    changed_count=0
    drvs_count=0

    # Measure derivation reach on a separate untimed probe so timed runs include eval and instantiation.
    active_backup=$(mktemp)
    cp -p "$file" "$active_backup"
    active_file="$file"
    append_probe "$file"

    after=$(drvs)
    changed=$(jq -rn --argjson a "$before" --argjson b "$after" '$a | keys[] | select($a[.] != $b[.])')
    if [ -n "$changed" ]; then
        mapfile -t changed_list <<< "$changed"
        changed_count=${#changed_list[@]}
        targets=("${changed_list[@]/#/$checks.}")
        plan=$(nix build --dry-run "${targets[@]}" 2>&1)
        drvs_count=$(sed -n '/will be built/,/will be fetched/p' <<< "$plan" | grep -c '/nix/store/[^ ]*\.drv' || true)
        echo "# file=$file changed_checks($changed_count): ${changed_list[*]}"
    else
        echo "# file=$file changed_checks(0): none"
    fi
    restore_active

    for run in $(seq 1 "$runs"); do
        active_backup=$(mktemp)
        cp -p "$file" "$active_backup"
        active_file="$file"
        append_probe "$file"

        nix_ms=$(time_cmd nix flake check)
        rust_ms=$(time_cmd just rust-check)

        restore_active

        nix_times+=("$nix_ms")
        rust_times+=("$rust_ms")
        echo "  file=$file run=$run changed_checks=$changed_count drvs_built=$drvs_count nix_flake_check_ms=$nix_ms rust_check_ms=$rust_ms"
    done

    # Re-warm Cargo fingerprints on the restored file so the next file's run 1 only rebuilds its own edit.
    just rust-check > "$log_file" 2>&1 || { cat "$log_file" >&2; exit 1; }

    printf 'file=%-24s check=nix-flake-check %s changed_checks=%d drvs_built=%d\n' \
        "$file" "$(summarize_ms nix_times)" "$changed_count" "$drvs_count"
    printf 'file=%-24s check=rust-check      %s\n' \
        "$file" "$(summarize_ms rust_times)"
done
