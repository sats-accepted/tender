default:
    @just --list

# Run all checks: the commit gate, also run by the pre-commit hook
check:
    nix flake check
    @just audit

# Fast inner loop on the working tree, untracked files included: rustfmt, clippy and the tests
rust-check:
    cargo fmt --check
    @just lint
    @just test

# Advisories and yanked crates, which need the network; `nix flake check` covers the rest of deny.toml
audit:
    cargo deny check advisories

# Lint with clippy, both real and test builds
lint:
    cargo clippy --workspace --all-targets -- --deny warnings

# Run tests
test:
    cargo test --workspace

# Run tests matching a name (e.g. just test-one fee_limit)
test-one name:
    cargo test --workspace {{quote(name)}}

# Auto-fix lint issues
fix:
    cargo clippy --workspace --all-targets --fix --allow-dirty --allow-staged

# Regenerate the workspace-hack after a dependency or feature change
hakari:
    cargo hakari generate
    cargo hakari manage-deps -y

# Update flake inputs (all, or those named), then hold the build to its bar again: a crane bump can change how artifacts chain
update-flake *inputs:
    nix flake update {{inputs}}
    @just rebuilds crates/core/src/lib.rs
    @just rebuilds crates/cli/src/main.rs
    @just rebuilds specs/00-overview.md

# What a one-line edit to a file rebuilds: the flake checks it changes, and what each rebuilt derivation compiles
rebuilds file:
    #!/usr/bin/env bash
    set -euo pipefail
    file=$(cd {{quote(invocation_directory())}} && realpath -m --relative-to={{quote(justfile_directory())}} -- {{quote(file)}})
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
        echo "one it keeps (dependencies, features, profiles, edition, targets, patches) also rebuilds both deps derivations"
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
            # A package builds its member's closure; clippy and the tests add its dev-dependencies'.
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
        if [ "$(wc -l <<< "$crates")" -gt 1 ] || ! grep -qxF "$crates" <<< "$members"; then
            echo "    more than its own crate" >&2
            status=1
        fi
    done <<< "$built"
    exit "$status"

# Build the regtest network's images and load those Docker lacks; a tag is its configuration's hash
images:
    #!/usr/bin/env bash
    set -euo pipefail
    nix build .#regtest-images --out-link .regtest-images
    refs=$(cut -d= -f2 .regtest-images/images.env)
    while IFS= read -r -u 3 ref; do
        docker image inspect "$ref" > /dev/null 2>&1 || ".regtest-images/${ref%%:*}" | docker load
    done 3<<< "$refs"

# The e2e scenarios, each on a regtest network of its own in Docker; a filter picks some
e2e filter="": images
    cargo build -q -p wallet-daemon
    cargo test -p wallet-cli --test e2e -- --ignored {{quote(filter)}}

# Remove test networks over 30 minutes old (all of them with `all`) and slots nothing holds
e2e-clean which="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{which}}" in "" | all) ;; *) echo "e2e-clean takes all or nothing, not {{which}}" >&2; exit 1 ;; esac
    now=$(date +%s)
    older() { (( now - $1 > $2 )); }
    stale() { [ "{{which}}" = all ] || older "$1" 1800; }
    # Another session's run may be in progress; the age guard leaves it be. Another session
    # may also remove what was listed before it is reached, which is skipped.
    docker ps -a --filter label=wallet.regtest=test \
        --format '{{{{.Label "com.docker.compose.project"}} {{{{.Label "wallet.regtest.started"}}' |
        sort -u | while read -r project started; do
            if stale "$started"; then docker compose -p "$project" down -v -t 0 || true; fi
        done
    docker volume ls -q --filter label=wallet.regtest=test | while read -r volume; do
        started=$(docker volume inspect -f '{{{{index .Labels "wallet.regtest.started"}}' "$volume") || continue
        if stale "$started"; then docker volume rm "$volume" > /dev/null || true; fi
    done
    # Held while any container, running or not, is on it; a minute's grace, as a test
    # takes its slot before it starts a container.
    docker network ls -q --filter name=wallet-regtest-slot- --filter label=wallet.regtest=test | while read -r network; do
        started=$(docker network inspect -f '{{{{index .Labels "wallet.regtest.started"}}' "$network") || continue
        held=$(docker ps -aq --filter "network=$network" | wc -l)
        if [ "$held" = 0 ] && older "$started" 60; then docker network rm "$network" > /dev/null || true; fi
    done

# Start this checkout's own regtest network in Docker, LSP and payer connected, until net-down
net-up: images
    cargo run -q -p wallet-regtest -- up

# Take this checkout's network down for good, with the wallet's state on it
net-down:
    cargo run -q -p wallet-regtest -- down

# Mine blocks on this checkout's network
net-mine blocks="1":
    cargo run -q -p wallet-regtest -- mine {{quote(blocks)}}

# Send a node (lsp or payer) on-chain sats and confirm them
net-fund node sats:
    cargo run -q -p wallet-regtest -- fund {{quote(node)}} {{quote(sats)}}

# Run ldk-server-cli against a node (lsp or payer) on this checkout's network
[positional-arguments]
net-cli node *args:
    cargo run -q -p wallet-regtest -- cli "$@"

# Run bitcoin-cli against this checkout's network
[positional-arguments]
net-bitcoin-cli *args:
    cargo run -q -p wallet-regtest -- bitcoin-cli "$@"

# Run the wallet CLI against this checkout's network
[positional-arguments]
wallet *args:
    @just on-net wallet-cli wallet "$@"

# Run the wallet's daemon against this checkout's network, until Ctrl-C
[positional-arguments]
walletd *args:
    @just on-net wallet-daemon walletd "$@"

# Build a package's binary and run it with this checkout's network in its environment
[private]
[positional-arguments]
on-net package binary *args:
    #!/usr/bin/env bash
    set -euo pipefail
    package="$1" binary="$2"; shift 2
    cargo build -q -p "$package" -p wallet-regtest
    bin="${CARGO_TARGET_DIR:-target}/debug"
    # Apart from eval, so a network that is not up stops the recipe.
    vars=$("$bin/wallet-regtest" env)
    eval "$vars"
    exec "$bin/$binary" "$@"

# Format code
fmt:
    cargo fmt
    @just fmt-nix

# Format Nix code
fmt-nix:
    just nix-files | xargs -d '\n' nixfmt

# Tracked and untracked Nix files that exist, ignored ones excluded
[private]
nix-files:
    @git ls-files -co --exclude-standard '*.nix' | while read -r f; do [ ! -e "$f" ] || echo "$f"; done

# Untracked files a worktree links from the main checkout: one plan tracks them all
wt_links := ".claude/settings.local.json .isolate PLAN.md"

# Worktree at .worktrees/<branch> (branch reused, else made from base), local files linked, direnv allowed
wt branch base="HEAD":
    #!/usr/bin/env bash
    set -euo pipefail
    branch="{{branch}}"; base="{{base}}"
    case "$branch" in *..*|-*) echo "invalid branch name: $branch" >&2; exit 1;; esac
    main="$(git rev-parse --path-format=absolute --git-common-dir)"; main="${main%/.git}"
    dir="$main/.worktrees/$branch"
    if [ -e "$dir" ]; then echo "worktree already exists at $dir" >&2; exit 1; fi
    if git show-ref --verify --quiet "refs/heads/$branch"; then
        git worktree add "$dir" "$branch"
    else
        git worktree add -b "$branch" "$dir" "$base"
    fi
    for f in {{wt_links}}; do
        [ -e "$main/$f" ] || continue
        mkdir -p "$dir/$(dirname "$f")"
        ln -s "$main/$f" "$dir/$f"
    done
    if command -v direnv > /dev/null; then direnv allow "$dir"; fi
    echo "worktree ready: cd $dir"

# List worktrees
wt-list:
    @git worktree list

# Remove the worktree at .worktrees/<branch>; deletes the branch too if merged
wt-rm branch:
    #!/usr/bin/env bash
    set -euo pipefail
    branch="{{branch}}"
    case "$branch" in *..*|-*) echo "invalid branch name: $branch" >&2; exit 1;; esac
    main="$(git rev-parse --path-format=absolute --git-common-dir)"; main="${main%/.git}"
    dir="$main/.worktrees/$branch"
    for f in {{wt_links}}; do
        if [ -L "$dir/$f" ]; then rm "$dir/$f"; fi
    done
    git worktree remove "$dir"
    echo "removed worktree $dir"
    if git branch -d "$branch" 2> /dev/null; then
        echo "deleted branch $branch"
    else
        echo "branch $branch kept (unmerged); force-delete with: git branch -D $branch"
    fi
