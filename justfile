default:
    @just --list

# Run all checks: the full hermetic validation and merge gate
check:
    @just parallel check-headers check-hygiene check-core-graph check-lightning-features audit check-docs
    nix flake check

# Warm and pin devShell and crane dependency closures in .gcroots/ so Nix GC keeps them
warm:
    mkdir -p .gcroots
    nix develop --profile .gcroots/dev-shell --command true
    nix develop .#fork --profile .gcroots/fork-shell --command true
    nix build .#deps-dev --out-link .gcroots/deps-dev
    nix build .#deps-release --out-link .gcroots/deps-release

# Run the recipes at once, then print each one's output in order; exits with the first failure's status
[private]
[positional-arguments]
parallel +recipes:
    #!/usr/bin/env bash
    set -euo pipefail
    logs=$(mktemp -d)
    # Background jobs ignore Ctrl-C, so they are waited for before their logs are removed.
    trap 'wait; rm -rf "$logs"' EXIT
    pids=()
    for recipe in "$@"; do
        just "$recipe" > "$logs/$recipe" 2>&1 &
        pids+=($!)
    done
    status=0 failed=() i=0
    for recipe in "$@"; do
        code=0
        wait "${pids[i++]}" || code=$?
        cat "$logs/$recipe" >&2
        [ "$code" -eq 0 ] && continue
        failed+=("$recipe")
        [ "$status" -ne 0 ] || status=$code
    done
    [ "$status" -eq 0 ] || echo "failed: ${failed[*]}" >&2
    exit "$status"

# Fast local commit gate, run by the pre-commit hook (saves `nix flake check` for `just check`)
pre-commit:
    #!/usr/bin/env bash
    set -euo pipefail
    logs=$(mktemp -d)
    # Background jobs ignore Ctrl-C, so they are waited for before their logs are removed.
    trap 'wait; rm -rf "$logs"' EXIT
    names=() pids=()
    job() {
        local name=$1
        shift
        "$@" > "$logs/$name" 2>&1 &
        names+=("$name") pids+=($!)
    }
    hakari() { cargo hakari generate --diff && cargo hakari manage-deps --dry-run && cargo hakari verify; }
    for recipe in check-headers check-hygiene check-hooks check-core-graph check-embedder-graph \
        check-lightning-features check-core-build web-check check-nix check-docs; do
        job "$recipe" just "$recipe"
    done
    job hakari hakari
    job deny cargo deny --offline check --hide-inclusion-graph bans licenses sources
    # These share the workspace's target dir, so they run one after another.
    failed=()
    cargo fmt --check && just lint \
        && cargo clippy --locked -p tender-node --no-default-features --features storage-vss --lib -- --deny warnings \
        && just test || failed+=(rust)
    for i in "${!pids[@]}"; do
        wait "${pids[i]}" && continue
        failed+=("${names[i]}")
        printf '\n==> pre-commit: %s failed\n' "${names[i]}" >&2
        cat "$logs/${names[i]}" >&2
    done
    [ "${#failed[@]}" -eq 0 ] || { echo "pre-commit: failed: ${failed[*]}" >&2; exit 1; }

# Check Nix formatting and lints, matching flake checks.nix
check-nix:
    #!/usr/bin/env bash
    set -euo pipefail
    mapfile -t files < <(just nix-files)
    [ "${#files[@]}" -gt 0 ] || exit 0
    nixfmt --check "${files[@]}"
    for f in "${files[@]}"; do statix check "$f"; done
    deadnix --fail "${files[@]}"

# Lint the git hooks and test commit-msg, matching flake checks.hooks
check-hooks:
    shellcheck .githooks/* nix/commit-msg-test.sh
    nix/commit-msg-test.sh

# Fast inner loop on the working tree, untracked files included: rustfmt, clippy and the tests
rust-check:
    cargo fmt --check
    @just lint
    @just test

# Compile the web page and its tests in a copy of its sources, and run the tests under Node
web-check:
    #!/usr/bin/env bash
    set -euo pipefail
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    cp -r crates/web/page/. "$dir"
    rm -rf "$dir/build"
    tsc -b "$dir/tsconfig.test.json"
    shopt -s nullglob
    tests=("$dir"/build/*.test.js)
    if [ "${#tests[@]}" -eq 0 ]; then echo "error: tsc wrote no tests to $dir/build" >&2; exit 1; fi
    node --test "${tests[@]}"

# Capture desktop and mobile Chromium screenshots of tender web's key states into `out`
web-shots out=".drafts/web-shots":
    #!/usr/bin/env bash
    set -euo pipefail
    chromium="${CHROMIUM:-$(command -v chromium || command -v google-chrome || true)}"
    if [ -z "$chromium" ]; then
        echo "error: chromium or google-chrome not found in PATH; install one or set CHROMIUM=/path/to/chromium" >&2
        exit 1
    fi
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    cp -r crates/web/page/. "$dir"
    rm -rf "$dir/build"
    tsc -b "$dir/tsconfig.json"
    node nix/web-shots.mjs "$dir" "{{out}}" "$chromium"

# Run headless Chromium DOM and event wiring tests for the web page
web-browser-check:
    #!/usr/bin/env bash
    set -euo pipefail
    chromium="${CHROMIUM:-$(command -v chromium || command -v google-chrome || true)}"
    if [ -z "$chromium" ]; then
        echo "error: chromium or google-chrome not found in PATH; install one or set CHROMIUM=/path/to/chromium" >&2
        exit 1
    fi
    resolved=$(command -v "$chromium" 2>/dev/null || true)
    if [ -z "$resolved" ] || [ ! -f "$resolved" ] || [ ! -x "$resolved" ]; then
        echo "error: CHROMIUM is not an executable file: $chromium" >&2
        exit 1
    fi
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    cp -r crates/web/page/. "$dir"
    rm -rf "$dir/build"
    tsc -b "$dir/tsconfig.json"
    WEB_PAGE_DIR="$dir" CHROMIUM="$resolved" node --test nix/web-browser-check.mjs

# Rewrite the web page's fixtures from tender-api's types
web-fixtures:
    TENDER_WEB_FIXTURES=write cargo test -p tender-web page_fixtures

# Advisories and yanked crates, which need the network; `nix flake check` covers the rest of deny.toml
audit:
    cargo deny check advisories

# Fail when docs/index.html links a file, spec section, page id or commit that is gone, or fetches anything
check-docs:
    #!/usr/bin/env bash
    set -euo pipefail
    page=docs/index.html
    failed=0
    fail() { echo "$page: $*" >&2; failed=1; }
    # GitHub's heading anchors: lowercased, punctuation dropped, spaces to hyphens, repeats numbered.
    anchors() {
        sed -n 's/^#\{1,6\} //p' "$1" | tr '[:upper:]' '[:lower:]' | sed 's/[^a-z0-9 _-]//g; s/ /-/g' |
            awk '{ n = seen[$0]++; print (n ? $0 "-" n : $0) }'
    }
    # Ids of elements, not of text inside comments.
    ids=$(sed -zE 's/<!--([^-]|-[^-])*-->//g' "$page" | grep -aoiE '(^|[[:space:]])id="[^"]*"' |
        sed -E 's/^[[:space:]]*id="//I; s/"$//' || true)
    # Links are written href="...", so the scan below sees every one.
    if grep -niE "href[[:space:]]*=[[:space:]]*'|href[[:space:]]+=|href=[^\"]" "$page" >&2; then
        fail "write each link as href=\"...\""
    fi
    # Captured first, so a failing docs-links stops the recipe instead of checking nothing.
    links=$(just docs-links)
    while read -r href; do
        case "$href" in
            "" | "#") fail "an empty link: $href" ;;
            http://* | https://* | mailto:*) ;;
            \#*) grep -qxF "${href#\#}" <<< "$ids" || fail "no id for $href" ;;
            *)
                path=$(realpath -m --relative-to=. "docs/${href%%#*}")
                if [ -z "$(git ls-files -- "$path")" ]; then fail "$href: $path is not in git"; continue; fi
                [ "$href" = "${href%%#*}" ] && continue
                case "$path" in
                    *.md) anchors "$path" | grep -qxF "${href#*#}" || fail "$href: no such section in $path" ;;
                    *) fail "$href: a fragment only names a Markdown section" ;;
                esac
                ;;
        esac
    done < <(cut -f2 <<< "$links")
    while read -r commit; do
        git merge-base --is-ancestor "$commit" HEAD 2> /dev/null || fail "commit $commit is not in this history"
    done < <(grep -o '<code [^>]*class="commit"[^>]*>[0-9a-f]*</code>' "$page" | sed 's/<[^>]*>//g')
    # Readable offline: no scripts, stylesheets, media or frames, SVG references only to ids, and
    # CSS urls only to ids.
    if grep -niE "<(script|link|img|image|feimage|iframe|object|embed|video|audio|source)\\b|<use\\b[^>]*href=\"[^#]|\\b(src|poster)=|url\\([[:space:]]*[\"']?[^\"'#[:space:]]|image-set\\(|@import" "$page" >&2; then
        fail "fetches something; it must be self-contained"
    fi
    exit "$failed"

# Fail when a module, as staged, does not open with a //! comment naming a spec that specs/ holds
check-headers:
    #!/usr/bin/env bash
    set -euo pipefail
    failed=0
    fail() { echo "$1: $2" >&2; failed=1; }
    # Captured first, so a failing listing stops the recipe instead of checking nothing.
    listed=$(git ls-files 'crates/*.rs')
    # cargo hakari generates the workspace-hack, and crates/ldk-engine carries upstream MIT/Apache-2.0 headers at line 1.
    files=$(grep -vE '^crates/(workspace-hack|ldk-engine)/' <<< "$listed" || true)
    [ -n "$files" ] || { echo "check-headers: no module to check" >&2; exit 1; }
    while IFS= read -r file; do
        # Captured first: sed quits early, and pipefail would fail on git's SIGPIPE.
        blob=$(git cat-file blob ":$file")
        header=$(sed -n '/^\/\/!/!q; s/^\/\/!//; p' <<< "$blob" | tr '\n' ' ')
        if [ -z "$header" ]; then fail "$file" "opens with no //! comment"; continue; fi
        specs=$(grep -oiE '\bspecs? +[0-9]{2}( *,( *(and|or))? *[0-9]{2}| +(and|or) +[0-9]{2})*\b' <<< "$header" | grep -oE '[0-9]{2}' | sort -u || true)
        if [ -z "$specs" ]; then fail "$file" "its //! comment names no spec"; continue; fi
        for spec in $specs; do
            [ -n "$(git ls-files "specs/$spec-*.md")" ] || fail "$file" "names spec $spec, which specs/ lacks"
        done
    done <<< "$files"
    exit "$failed"

# Fail when a tracked file, as staged, holds a home path or a private key, or a recipe or the regtest harness selects mainnet
check-hygiene:
    #!/usr/bin/env bash
    set -euo pipefail
    failed=0
    # git grep exits 1 for no match and 128 when it fails (seen on a bad regex): only 1 is clean.
    grepped() {
        local label=$1 status=0
        shift
        git grep -nI --cached "$@" >&2 || status=$?
        case $status in
            0) echo "check-hygiene: $label, above" >&2; failed=1 ;;
            1) ;;
            *) echo "check-hygiene: git grep for $label failed" >&2; exit "$status" ;;
        esac
    }
    # A pathspec that matches nothing also exits 1, so each path must hold a tracked file.
    found() {
        local label=$1 flags=$2 pattern=$3
        shift 3
        for path in "$@"; do
            [ -n "$(git ls-files -- "$path")" ] || { echo "check-hygiene: $path holds no tracked file" >&2; exit 1; }
        done
        grepped "$label" "$flags" -e "$pattern" -- "$@"
    }
    # Each pattern is written so it does not match its own text here.
    found "a home path" -E '(^|[^A-Za-z0-9_.-])/(home|Users)/[A-Za-z_]' .
    found "a private key" -E 'BEGIN ([A-Z]+ )*PRIVATE KEY( BLOCK)?-----|[xyz]prv[1-9A-HJ-NP-Za-km-z]{100,}' .
    # AGENTS.md, Networks: no recipe creates, reads or restores a mainnet seed.
    found "mainnet in a recipe or the harness" -iE \
        'Network::Bitcoi[n]\b|Network::from_[a-z_]+\([[:space:]]*"(bitcoi[n]|mainne[t]|mai[n])"|"(bitcoi[n]|mainne[t]|mai[n])"\.parse::<(::)?([a-z0-9_]+::)*Network>|(^|[^[:alnum:]_-])-{1,2}mainne[t]([^[:alnum:]_-]|$)|(^|[^a-z])(-{1,2}chain|network)"?[[:space:]]*[=:, ][[:space:]]*"?(bitcoi[n]|mainne[t]|mai[n])"?([^:[:alnum:]_-]|$)|(^|[^a-z-])chain"?[[:space:]]*[=:][[:space:]]*"?(bitcoi[n]|mainne[t]|mai[n])"?([^:[:alnum:]_-]|$)' \
        justfile nix .githooks crates/regtest
    exit "$failed"

# Fail when tender-core's normal dependency graph holds tokio or bitreq (spec 01, External evidence: bitcoin-payment-instructions' std and http features)
check-core-graph:
    #!/usr/bin/env bash
    set -euo pipefail
    # The workspace-hack pulls LDK Node and tokio in here; outside this workspace it is an empty stub.
    graph=$(cargo tree --locked -p tender-core -e normal --target all --prune tender-workspace-hack --prefix none --format '{p}')
    grep -q '^tender-core ' <<< "$graph" || { echo "check-core-graph: cargo tree did not list tender-core" >&2; exit 1; }
    found=$(grep -E '^(bitreq|tokio) ' <<< "$graph" | sort -u || true)
    [ -z "$found" ] || { printf 'check-core-graph: tender-core pulls in\n%s\n' "$found" >&2; exit 1; }

# Fail when an app embedding tender-node as README says resolves lightning twice, gets compact-graph unasked or turns on the parser's std; needs the network
check-embedder-graph:
    #!/usr/bin/env bash
    set -euo pipefail
    root={{quote(justfile_directory())}}
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    graph() { cargo tree --quiet "${offline[@]}" --manifest-path "$dir/Cargo.toml" --target all --prefix none "$@"; }
    for features in '"storage-vss"' '"storage-vss", "compact-graph"'; do
        just embedder-app "$dir" "tender-node = { path = \"$root/crates/node\", default-features = false, features = [$features] }"
        offline=()
        if cargo metadata --offline --format-version 1 --manifest-path "$dir/Cargo.toml" > /dev/null 2>&1; then offline=(--offline); fi
        duplicated=$(graph -e normal --format '{p}' -d --depth 0)
        found=$(grep -E '^lightning(-[a-z-]+)? ' <<< "$duplicated" | sort -u || true)
        [ -z "$found" ] || { printf 'check-embedder-graph: with [%s], the app resolves twice\n%s\n' "$features" "$found" >&2; exit 1; }
        invoice=$(graph -e normal --format '{p}' -i lightning-invoice --depth 0)
        grep -q 'github.com/amackillop/rust-lightning' <<< "$invoice" \
            || { printf 'check-embedder-graph: lightning-invoice is not the fork LDK Node pins\n%s\n' "$invoice" >&2; exit 1; }
        lightning=$(graph -e features -i lightning)
        grep -q '^lightning v' <<< "$lightning" || { echo 'check-embedder-graph: cargo tree did not list lightning' >&2; exit 1; }
        asked=$([[ $features == *compact-graph* ]] && echo yes || echo no)
        got=$(grep -q '^lightning feature "compact-graph"' <<< "$lightning" && echo yes || echo no)
        [ "$asked" = "$got" ] || { printf 'check-embedder-graph: with [%s], lightning has compact-graph: %s\n' "$features" "$got" >&2; exit 1; }
        # The workspace-hack's hand-kept lightning line stands in for this graph, which has no hack.
        kept=$(cargo metadata --locked --format-version 1 --no-deps --manifest-path "$root/Cargo.toml" \
            | jq -r '.packages[] | select(.name == "tender-workspace-hack") | .dependencies[]
                | select(.name == "lightning") | .features[]')
        kept=$(grep -qx 'dnssec' <<< "$kept" && echo yes || echo no)
        dnssec=$(grep -q '^lightning feature "dnssec"' <<< "$lightning" && echo yes || echo no)
        [ "$kept" = "$dnssec" ] \
            || { printf "check-embedder-graph: with [%s], lightning has dnssec: %s, the workspace-hack's line: %s\n" "$features" "$dnssec" "$kept" >&2; exit 1; }
        parser=$(graph -e features -i bitcoin-payment-instructions)
        ! grep -q '^bitcoin-payment-instructions feature "std"' <<< "$parser" \
            || { printf 'check-embedder-graph: with [%s], the app turns on bitcoin-payment-instructions std, see README, Embedding\n' "$features" >&2; exit 1; }
    done

# Fail unless every member builds lightning alike on every target, which hakari's verify skips (spec 00, External evidence)
check-lightning-features:
    #!/usr/bin/env bash
    set -euo pipefail
    metadata=$(cargo metadata --locked --format-version 1 --no-deps)
    # The feature sets below are the union over targets, which hides a lightning one target drops.
    for p in tender-node tender-workspace-hack; do
        targets=$(jq -r --arg p "$p" '.packages[] | select(.name == $p) | .dependencies[]
            | select(.name == "lightning") | .target // "every target"' <<< "$metadata")
        [ -n "$targets" ] || { echo "check-lightning-features: $p has no lightning dependency" >&2; exit 1; }
        [ "$(sort -u <<< "$targets")" = 'every target' ] \
            || { printf 'check-lightning-features: %s depends on lightning for\n%s\n' "$p" "$targets" >&2; exit 1; }
    done
    names=$(jq -r '.packages[].name' <<< "$metadata")
    [ -n "$names" ] || { echo 'check-lightning-features: cargo metadata listed no member' >&2; exit 1; }
    mapfile -t members <<< "$names"
    sets=
    for m in "${members[@]}"; do
        features=$(cargo tree --locked -p "$m" -e normal,features -i lightning --target all --prefix none \
            | sed -n 's/^lightning feature "\([^"]*\)".*/\1/p' | sort -u | paste -sd ' ')
        [ -n "$features" ] || { echo "check-lightning-features: $m builds lightning with no feature" >&2; exit 1; }
        [[ " $features " != *" compact-graph "* ]] \
            || { echo "check-lightning-features: $m builds lightning with compact-graph: $features" >&2; exit 1; }
        [[ " $features " != *" _test_utils "* ]] \
            || { echo "check-lightning-features: $m builds lightning with _test_utils: $features" >&2; exit 1; }
        sets+="$m: $features"$'\n'
    done
    sets=${sets%$'\n'}
    [ "$(cut -d: -f2- <<< "$sets" | sort -u | wc -l)" -eq 1 ] \
        || { printf 'check-lightning-features: members build lightning differently\n%s\n' "$sets" >&2; exit 1; }

# Fail when tender-core does not compile with only its own features, as an app outside this workspace builds it; needs the network
check-core-build:
    #!/usr/bin/env bash
    set -euo pipefail
    root={{quote(justfile_directory())}}
    dir="$root/target/core-build-src"
    # Not tender-node: LDK Node turns on features tender-core needs, which would hide their absence.
    just embedder-app "$dir" "tender-core = { path = \"$root/crates/core\" }"
    offline=()
    if cargo metadata --offline --format-version 1 --manifest-path "$dir/Cargo.toml" > /dev/null 2>&1; then offline=(--offline); fi
    CARGO_TARGET_DIR="$root/target/core-build" cargo check --quiet "${offline[@]}" --manifest-path "$dir/Cargo.toml" --lib

# Write to `dir` an app outside this workspace with one `dependency`, its root patched as README, Embedding says
[private]
embedder-app dir dependency:
    #!/usr/bin/env bash
    set -euo pipefail
    root={{quote(justfile_directory())}}
    dir={{quote(dir)}}
    # README, Embedding: the app's root carries every [patch.crates-io] entry but the workspace-hack's.
    patches=$(sed -n '/^\[patch\.crates-io\]$/,/^\[/p' "$root/Cargo.toml" | grep -vE '^(\[|#|tender-workspace-hack )')
    mkdir -p "$dir/src"
    new=$(mktemp -d)
    trap 'rm -rf "$new"' EXIT
    : > "$new/lib.rs"
    printf '%s\n' '[package]' 'name = "embedder"' 'version = "0.0.0"' 'edition = "2024"' 'publish = false' \
        '' '[workspace]' '' '[dependencies]' {{quote(dependency)}} \
        '' '[patch.crates-io]' "$patches" > "$new/Cargo.toml"
    # Cargo rechecks a source with a newer mtime, so an unchanged file is not rewritten.
    update() { cmp -s "$1" "$2" || cp "$1" "$2"; }
    update "$new/lib.rs" "$dir/src/lib.rs"
    update "$new/Cargo.toml" "$dir/Cargo.toml"
    # Seeded so the app resolves the versions this workspace locks.
    update "$root/Cargo.lock" "$dir/Cargo.lock"

# Each link on docs/index.html, after the id of the last section or heading before it ("top" if none)
[private]
docs-links:
    @awk '{ \
        lc = tolower($0); off = 0; \
        while (match(substr(lc, off + 1), /<(section|h[1-6])([[:space:]][^>]*)?[[:space:]]id="[^"]*"|href="[^"]*"/)) { \
            tok = substr($0, off + RSTART, RLENGTH); off += RSTART + RLENGTH - 1; \
            val = tok; sub(/"$/, "", val); sub(/.*"/, "", val); \
            if (tolower(substr(tok, 1, 5)) == "href=") print sec "\t" val; else sec = val; \
        } \
    }' sec=top docs/index.html

# What a sync of docs/index.html must read: per section, the linked files changed since its stamp, and their commits
docs-stale:
    #!/usr/bin/env bash
    set -euo pipefail
    page=docs/index.html
    stamp=$(sed -n 's/.*id="checked-against"[^>]*>\([0-9a-f]*\)<.*/\1/p' "$page")
    if ! git rev-parse -q --verify "${stamp:-none}^{commit}" > /dev/null; then
        echo "$page: no element with id=\"checked-against\" names a commit, so every section is due"
        exit 0
    fi
    links=$(just docs-links)
    declare -A changed log
    while read -r path; do changed[$path]=1; done < <(git diff --name-only "$stamp"..HEAD)
    report="" section=""
    declare -A shown
    while IFS=$'\t' read -r sec href; do
        case "$href" in "" | \#* | *:*) continue ;; esac
        path=$(realpath -m --relative-to=. "docs/${href%%#*}")
        [ -n "${changed[$path]+set}" ] || continue
        [ "$sec" = "$section" ] || { report+="#$sec"$'\n'; section=$sec; shown=(); }
        [ -z "${shown[$path]+set}" ] || continue
        shown[$path]=1
        [ -n "${log[$path]+set}" ] || log[$path]=$(git log --format='    %h %s' "$stamp"..HEAD -- "$path")
        report+="  $path"$'\n'"${log[$path]}"$'\n'
    done <<< "$links"
    [ -z "$report" ] || printf 'Changed since %s, the stamp of %s:\n%s' "$stamp" "$page" "$report"

# Lint with clippy, both real and test builds
lint:
    cargo clippy --workspace --all-targets -- --deny warnings
    cargo clippy --workspace --all-targets --features tender-node/storage-vss -- --deny warnings
    cargo clippy -p tender-daemon --features fault-injection --all-targets -- --deny warnings

[private]
[positional-arguments]
_cargo-test *args:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp=$(mktemp -d "$(git rev-parse --path-format=absolute --git-common-dir)/t.XXXX")
    trap 'rm -rf "$tmp"' EXIT
    TMPDIR="$tmp" cargo test --workspace --features tender-node/storage-vss "$@"

# Run tests
test:
    @just _cargo-test

# Run tests matching a name (e.g. just test-one fee_limit)
test-one name:
    @just _cargo-test {{quote(name)}}

# Benchmark SqliteStore + tender namespace scaling at P = 100, 1_000, 5_000
bench-store:
    cargo test --release -p tender-node bench::store_scaling -- --ignored --nocapture --test-threads=1

# Benchmark hot-path HTTP handlers, hex decoding, and BOLT11 parse/re-encode overhead
bench-api:
    cargo test --release -p tender-daemon bench::hot_path -- --ignored --nocapture --test-threads=1

# Run both Rust performance benchmark suites
bench: bench-store bench-api

# Time incremental `nix flake check` and `just rust-check` on comment probes (default: crates/api and crates/node)
[no-cd]
[positional-arguments]
bench-check runs="3" *files:
    @{{quote(justfile_directory())}}/nix/bench-check.sh "$@"

# Run tests on a random proptest seed, or the one given, with more cases (e.g. just test-explore 100000)
test-explore cases="10000" seed="":
    #!/usr/bin/env bash
    set -euo pipefail
    cases={{quote(cases)}} seed={{quote(seed)}}
    seed=${seed:-$(od -An -N8 -tu8 /dev/urandom | tr -d ' ')}
    # proptest keeps its default for a value past u32 or u64, and libtest hides the warning (config.rs parse_or_warn).
    within() { [[ $1 =~ ^(0|[1-9][0-9]*)$ ]] && { ((${#1} < ${#2})) || [[ ${#1} -eq ${#2} && ! $1 > $2 ]]; }; }
    within "$cases" 4294967295 && ((cases > 0)) || { echo "test-explore: cases is 1 to 4294967295" >&2; exit 1; }
    within "$seed" 18446744073709551615 || { echo "test-explore: seed is 0 to 18446744073709551615" >&2; exit 1; }
    echo "test-explore: replay with just test-explore $cases $seed"
    PROPTEST_RNG_SEED=$seed PROPTEST_CASES=$cases just _cargo-test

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
[no-cd]
rebuilds file:
    @{{quote(justfile_directory())}}/nix/rebuilds.sh {{quote(file)}}

# Build tenderd and tender for a network the harness does not run, as .bin/tenderd/bin/tenderd and .bin/tender/bin/tender
binaries:
    mkdir -p .bin
    nix build .#tenderd --out-link .bin/tenderd
    nix build .#tender --out-link .bin/tender

# Build the regtest network's images and load those Docker lacks; a tag is its configuration's hash
images:
    #!/usr/bin/env bash
    set -euo pipefail
    nix build .#regtest-images --out-link .regtest-images
    refs=$(cut -d= -f2 .regtest-images/images.env)
    while IFS= read -r -u 3 ref; do
        docker image inspect "$ref" > /dev/null 2>&1 || ".regtest-images/${ref%%:*}" | docker load
    done 3<<< "$refs"

# The e2e scenarios, each on a regtest network of its own in Docker, `threads` at once; a filter picks some
e2e filter="" threads="4": images
    cargo build -q -p tender-cli -p tender-daemon
    cargo test -p tender-e2e --test e2e -- --ignored --skip faults:: --test-threads={{quote(threads)}} {{quote(filter)}}

# Run the scenarios that fail or hold store calls (spec 01, Failure modes) against a tenderd built with fault-injection
e2e-faults filter="faults::" threads="4": images
    cargo build -q -p tender-cli
    cargo build -q -p tender-daemon --features fault-injection --target-dir target/faults
    TENDER_E2E_TENDERD={{quote(justfile_directory() / "target/faults/debug/tenderd")}} cargo test -p tender-e2e --test e2e -- --ignored --test-threads={{quote(threads)}} {{quote(filter)}}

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
    docker ps -a --filter label=tender.regtest=test \
        --format '{{{{.Label "com.docker.compose.project"}} {{{{.Label "tender.regtest.started"}}' |
        sort -u | while read -r project started; do
            if stale "$started"; then docker compose -p "$project" down -v --remove-orphans -t 0 || true; fi
        done
    docker volume ls -q --filter label=tender.regtest=test | while read -r volume; do
        started=$(docker volume inspect -f '{{{{index .Labels "tender.regtest.started"}}' "$volume") || continue
        if stale "$started"; then docker volume rm "$volume" > /dev/null || true; fi
    done
    # Held while any container, running or not, is on it; a minute's grace, as a test
    # takes its slot before it starts a container.
    docker network ls -q --filter name=tender-regtest-slot- --filter label=tender.regtest=test | while read -r network; do
        started=$(docker network inspect -f '{{{{index .Labels "tender.regtest.started"}}' "$network") || continue
        held=$(docker ps -aq --filter "network=$network" | wc -l)
        if [ "$held" = 0 ] && older "$started" 60; then docker network rm "$network" > /dev/null || true; fi
    done

# Start this checkout's own regtest network in Docker, LSP and payer connected and the RGS server on their gossip, until net-down, replacing a stopped one and its wallet; `just tenderd init` once then creates its wallet. With seconds, a miner makes a block that often; without, any miner is removed
[positional-arguments]
net-up *seconds: images
    cargo run -q -p tender-regtest -- up "$@"

# Take this checkout's network down for good, with the wallet's state on it
net-down:
    cargo run -q -p tender-regtest -- down

# Stop this checkout's LSP on purpose: net-up keeps the network and leaves it stopped
net-stop service:
    cargo run -q -p tender-regtest -- stop {{quote(service)}}

# Start this checkout's stopped LSP; its published ports may change, so restart what was using them
net-start service: images
    cargo run -q -p tender-regtest -- start {{quote(service)}}

# Mine blocks on this checkout's network
net-mine blocks="1":
    cargo run -q -p tender-regtest -- mine {{quote(blocks)}}

# Pay a quoted invoice from the payer, or a quoted address from the harness's wallet, which takes sats and needs a block
[positional-arguments]
net-pay text *sats:
    cargo run -q -p tender-regtest -- pay "$@"

# Send a node (lsp or payer) on-chain sats and confirm them
net-fund node sats:
    cargo run -q -p tender-regtest -- fund {{quote(node)}} {{quote(sats)}}

# Run ldk-server-cli against a node (lsp or payer) on this checkout's network
[positional-arguments]
net-cli node *args:
    cargo run -q -p tender-regtest -- cli "$@"

# Run bitcoin-cli against this checkout's network
[positional-arguments]
net-bitcoin-cli *args:
    cargo run -q -p tender-regtest -- bitcoin-cli "$@"

# Run the CLI against this checkout's network
[positional-arguments]
tender *args:
    @just on-net tender-cli tender "$@"

# Serve the web page against this checkout's network, until Ctrl-C
[positional-arguments]
web *args:
    @just on-net tender-cli tender web "$@"

# Run the wallet's daemon against this checkout's network, until Ctrl-C
[positional-arguments]
tenderd *args:
    @just on-net tender-daemon tenderd "$@"

# Build a package's binary and run it with this checkout's network in its environment
[private]
[positional-arguments]
on-net package binary *args:
    #!/usr/bin/env bash
    set -euo pipefail
    package="$1" binary="$2"; shift 2
    cargo build -q -p "$package" -p tender-regtest
    bin="${CARGO_TARGET_DIR:-target}/debug"
    # Apart from eval, so a network that is not up stops the recipe.
    vars=$("$bin/tender-regtest" env)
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

# Untracked files linked from main, plus the lines of main's untracked .wt-links; none may be rewritten by rename
wt_links := ".claude/settings.local.json"

[private]
wt-links main:
    @printf '%s\n' {{wt_links}}; [ ! -f "{{main}}/.wt-links" ] || grep -v '^[[:space:]]*$' "{{main}}/.wt-links" || [ $? -eq 1 ]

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
    just --justfile "{{justfile()}}" wt-links "$main" | while read -r f; do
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
    just --justfile "{{justfile()}}" wt-links "$main" | while read -r f; do
        if [ -L "$dir/$f" ]; then rm "$dir/$f"; fi
    done
    git worktree remove "$dir"
    echo "removed worktree $dir"
    if git branch -d "$branch" 2> /dev/null; then
        echo "deleted branch $branch"
    else
        echo "branch $branch kept (unmerged); force-delete with: git branch -D $branch"
    fi
