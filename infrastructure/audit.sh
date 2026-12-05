#!/usr/bin/env bash
# Dependency and shell-script audit (make audit; the CI job "Audit"; bug fixes L61):
#
#   * shellcheck on every shell script of the repository (warnings and errors);
#   * cargo audit on courier-engine/Cargo.lock (RustSec advisories);
#   * pip-audit on the locked dependencies of every Python project (uv.lock).
#
# Fails on any finding. An advisory that was looked at and accepted goes into
# infrastructure/audit-ignore.txt, one ID per line with the reason after it; it is then
# skipped by cargo audit and pip-audit alike.
#
# Needs shellcheck, cargo-audit and uv on PATH (the CI job installs pinned versions).
# PIP_AUDIT_VERSION picks the pip-audit that uvx runs.
set -euo pipefail
cd "$(dirname "$0")/.."
PIP_AUDIT_VERSION=${PIP_AUDIT_VERSION:-2.10.1}
IGNORE_FILE=infrastructure/audit-ignore.txt
failed=0

# A missing tool is not a finding: say which, and how to get it without sudo.
missing=()
command -v shellcheck >/dev/null || missing+=("shellcheck (e.g. uv tool install shellcheck-py)")
cargo audit --version >/dev/null 2>&1 || missing+=("cargo-audit (cargo install cargo-audit --locked --version 0.23.0)")
command -v uv >/dev/null || missing+=("uv (https://docs.astral.sh/uv/)")
if [ "${#missing[@]}" -gt 0 ]; then
    echo "audit: not run, tools missing:" >&2
    printf '  %s\n' "${missing[@]}" >&2
    exit 2
fi

ignored=()
if [ -f "$IGNORE_FILE" ]; then
    while read -r id _; do
        case "$id" in ''|'#'*) continue ;; esac
        ignored+=("$id")
    done <"$IGNORE_FILE"
fi

echo "== shellcheck"
mapfile -t scripts < <(git ls-files --cached --others --exclude-standard -- '*.sh' | sort -u)
if shellcheck --severity=warning --external-sources "${scripts[@]}"; then
    echo "shellcheck: ${#scripts[@]} scripts, no warnings"
else
    failed=1
fi

echo "== cargo audit (courier-engine)"
cargo_args=()
for id in "${ignored[@]}"; do
    case "$id" in RUSTSEC-*) cargo_args+=(--ignore "$id") ;; esac
done
if ! (cd courier-engine && cargo audit --deny warnings "${cargo_args[@]}"); then
    failed=1
fi

echo "== pip-audit"
pip_args=()
for id in "${ignored[@]}"; do
    case "$id" in RUSTSEC-*) ;; *) pip_args+=(--ignore-vuln "$id") ;; esac
done
work=$(mktemp -d)
trap 'rm -r -- "$work"' EXIT
for lock in */uv.lock; do
    project=${lock%/uv.lock}
    # Every locked package, pinned and hashed, without the project itself: pip-audit then
    # checks exactly what is installed, without resolving anything again.
    (cd "$project" && uv export --frozen --quiet --format requirements-txt --no-emit-project --no-emit-local) >"$work/$project.txt"
    echo "-- $project"
    if ! uvx --quiet "pip-audit==$PIP_AUDIT_VERSION" --strict --progress-spinner off \
            --disable-pip --no-deps -r "$work/$project.txt" "${pip_args[@]}"; then
        failed=1
    fi
done

if [ "$failed" -ne 0 ]; then
    echo "audit: findings above (accept one only by adding its ID to $IGNORE_FILE, with the reason)" >&2
    exit 1
fi
echo "audit: no findings"
