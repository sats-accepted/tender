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

# Run the wallet CLI against the regtest harness
[positional-arguments]
wallet *args:
    scripts/regtest wallet "$@"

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
