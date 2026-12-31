#!/usr/bin/env bash
# Unit tests for .githooks/commit-msg: what it accepts, and the exact rules it names when it refuses.
set -euo pipefail
# Clear GIT_EDITOR inherited from non-interactive git commit -m/-F pre-commit hooks.
unset GIT_EDITOR

hook=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.githooks" && pwd)/commit-msg
[[ -x $hook ]] || { echo "commit-msg-test: not executable: $hook" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

failed=0

# check NAME STATUS STDERR [HOOK_ARG...]
check() {
    local name=$1 want=$2 stderr=$3 status=0
    shift 3
    # Through bash: the Nix sandbox has no /usr/bin/env for the shebang.
    bash "$hook" "$@" 2> err || status=$?
    if [[ $status -ne $want ]] || ! diff <(printf '%s' "$stderr") err; then
        echo "$name (${LC_ALL-}): exit $status, wanted $want" >&2
        failed=1
    fi
}

# Messages are printf %b strings, so \n and \x escapes expand.
accepts() {
    printf '%b' "$2" > msg
    check "$1" 0 "" msg
}

# refuses NAME MESSAGE RULE...
refuses() {
    local name=$1 stderr
    printf '%b' "$2" > msg
    shift 2
    printf -v stderr 'commit-msg: %s\n' "$@"
    check "$name" 1 "$stderr" msg
}

chars() {
    local out
    printf -v out '%*s' "$1" ''
    printf '%s' "${out// /"$2"}"
}

em_dash='\xe2\x80\x94'
e_acute='\xc3\xa9'
scissors='# ------------------------ >8 ------------------------'
a72="A$(chars 71 a)"
a73="A$(chars 72 a)"
a80="A$(chars 79 a)"
e72=$(chars 72 "$e_acute")
e73=$(chars 73 "$e_acute")

empty="subject line is empty"
period="subject line ends with a period"
lowercase="subject line starts with a lowercase letter"
prefix_colon="subject line uses a prefix before ':'"
line2="line 2 is not blank"
dash="message contains an em dash (U+2014)"
trailer="message has an AI Co-Authored-By trailer"
generated="message contains 'Generated with'"
too_long() { echo "subject line is $1 characters, over 72"; }

for locale in C C.UTF-8; do
    export LC_ALL=$locale

    accepts "plain subject" 'Add a hook\n'
    accepts "rust path in subject" 'Wallet::stop waits for recovery\n'
    accepts "colon later in subject" 'Add hook: check messages\n'
    accepts "generated with mid-line prose" 'Add a hook\n\nReject text generated with a bot.\n'
    accepts "subject and body" 'Add a hook\n\nIt checks messages.\n'
    accepts "no final newline" 'Add a hook'
    accepts "72 characters" "$a72\n"
    accepts "72 two-byte characters" "$e72\n"
    accepts "leading comment and blank line" '# a comment\n\nAdd a hook\n'
    accepts "comment on line 2" 'Add a hook\n# a comment\n\nBody\n'
    accepts "rejected text in comments" "Add a hook\n\n# $em_dash Generated with\n"
    accepts "rejected text below scissors" \
        "Add a hook\n$scissors\ndiff $em_dash\n+Co-Authored-By: Claude\n+Generated with\n"
    accepts "human co-author" 'Add a hook\n\nCo-Authored-By: Alice <alice@example.com>\n'
    for prefix in 'amend! ' 'fixup! ' 'squash! ' 'Merge ' 'Revert "'; do
        accepts "exempt $prefix" "$prefix$a80.\n"
    done

    refuses "empty file" '' "$empty"
    refuses "comments only" "# a comment\n\n$scissors\ndiff\n" "$empty"
    refuses "73 characters" "$a73\n" "$(too_long 73)"
    refuses "73 two-byte characters" "$e73\n" "$(too_long 73)"
    refuses "trailing period" 'Add a hook.\n' "$period"
    refuses "trailing period before whitespace" 'Add a hook. \r\n' "$period"
    refuses "lowercase subject start" 'add a hook\n' "$lowercase"
    refuses "conventional prefix" 'feat: add a hook\n' "$lowercase" "$prefix_colon"
    refuses "scoped conventional prefix" 'fix(core): handle timeout\n' "$lowercase" "$prefix_colon"
    refuses "breaking conventional prefix" 'feat!: drop old format\n' "$lowercase" "$prefix_colon"
    refuses "capitalized subsystem prefix" 'Web: add fee speeds\n' "$prefix_colon"
    refuses "comma subsystem prefix" 'Ui,boot: tidy layout\n' "$prefix_colon"
    refuses "slash subsystem prefix" 'Web/API: add route\n' "$prefix_colon"
    refuses "dot file prefix" 'Wallet.rs: tidy error\n' "$prefix_colon"
    refuses "leading dot prefix" '.github: add CI\n' "$prefix_colon"
    refuses "hyphen and digit prefix" 'Phase-2: wire route\n' "$prefix_colon"
    refuses "underscore prefix" 'Ldk_node: bump pin\n' "$prefix_colon"
    refuses "near-miss fixup prefix" "fixup: $a80\n" "$(too_long 87)" "$lowercase" "$prefix_colon"
    refuses "near-miss merge prefix" 'Merged the branches.\n' "$period"
    refuses "near-miss revert prefix" 'Revert the hook.\n' "$period"
    refuses "body on line 2" 'Add a hook\nBody\n' "$line2"
    refuses "em dash in subject" "Add $em_dash hook\n" "$dash"
    refuses "em dash in body" "Add a hook\n\nBody $em_dash more\n" "$dash"
    refuses "generated with" 'Add a hook\n\ngenerated WITH a tool\n' "$generated"
    refuses "generated with punctuation prefix" 'Add a hook\n\n* Generated with a tool\n' "$generated"
    for who in Claude Anthropic Gemini Google OpenAI Codex Cursor Copilot; do
        refuses "co-author $who" "Add a hook\n\nco-authored-by: $who <bot@example.com>\n" "$trailer"
    done
    GIT_EDITOR=: refuses "non-interactive keeps hash lines" "# a comment\n\nBody\n$scissors\nGenerated with x\n" "$generated"
    refuses "fixup keeps the other rules" \
        "fixup! Add $em_dash hook\nGenerated with x\nCo-Authored-By: Claude\n" \
        "$line2" "$dash" "$trailer" "$generated"
    refuses "every subject rule at once" "feat: $(chars 67 a).\nBody\n" "$(too_long 74)" "$period" "$lowercase" "$prefix_colon" "$line2"
done

check "no argument" 1 $'commit-msg: usage: commit-msg <message-file>\n'
check "missing file" 1 $'commit-msg: cannot read message file: absent\n' absent
check "directory" 1 $'commit-msg: cannot read message file: .\n' .

exit "$failed"
