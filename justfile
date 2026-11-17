default:
    @just --list

# Run all checks: the commit gate, also run by the pre-commit hook
check:
    nix flake check
    @just check-nix
    @just rust-check
    @just audit

# Fast inner loop on the working tree: the Rust part of `just check`, without the audit
rust-check:
    cargo fmt --check
    @just lint
    @just test

# Supply-chain audit: advisories, yanked crates, sources, licenses (policy in deny.toml)
audit:
    cargo deny check

# Check Nix code formatting and lint
check-nix:
    #!/usr/bin/env bash
    set -euo pipefail
    mapfile -t files < <(just nix-files)
    nixfmt --check "${files[@]}"
    for f in "${files[@]}"; do statix check "$f"; done
    deadnix --fail "${files[@]}"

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

# Build the regtest network's images and load those Docker lacks; a tag is its configuration's hash
images:
    #!/usr/bin/env bash
    set -euo pipefail
    nix build .#regtest-images --out-link .regtest-images
    refs=$(cut -d= -f2 .regtest-images/images.env)
    while IFS= read -r -u 3 ref; do
        docker image inspect "$ref" > /dev/null 2>&1 || ".regtest-images/${ref%%:*}" | docker load
    done 3<<< "$refs"

# Start bitcoind, electrs, the LSP and a payer on regtest under .regtest/, reusing their state
regtest-up:
    scripts/regtest up

# Stop the regtest network, keeping its state
regtest-down:
    scripts/regtest down

# Mine blocks on regtest
regtest-mine blocks="1":
    scripts/regtest mine {{quote(blocks)}}

# Send a regtest node (lsp or payer) on-chain sats and confirm them
regtest-fund node sats:
    scripts/regtest fund {{quote(node)}} {{quote(sats)}}

# Run ldk-server-cli against a regtest node (lsp or payer)
[positional-arguments]
regtest-cli node *args:
    scripts/regtest cli "$@"

# The e2e scenarios, each on a regtest network of its own in Docker; a filter picks some
e2e filter="": images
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

# This checkout's own regtest network in Docker, kept up until net-down: bitcoind, electrs,
# the LSP and a payer with a channel to it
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

# Run the wallet CLI against this checkout's network
[positional-arguments]
wallet *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build -q -p wallet-cli -p wallet-regtest
    bin="${CARGO_TARGET_DIR:-target}/debug"
    # Apart from eval, so a network that is not up stops the recipe.
    vars=$("$bin/wallet-regtest" env)
    eval "$vars"
    exec "$bin/wallet" "$@"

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
