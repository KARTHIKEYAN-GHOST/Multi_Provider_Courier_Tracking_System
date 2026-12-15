#!/usr/bin/env bash
# Puts the command-line tool on this user's PATH: links ~/.local/bin/courier and
# ~/.local/bin/daf (the same program under its general name, DAF Phase 13) to the checkout's
# own `courier` (2026-12-09: "courier show" said "command not found" after an install). No sudo
# and nothing outside this user's home: the link follows the checkout, so an update of the
# checkout updates the tool too.
#
# A ~/.local/bin/courier that is not a link to this checkout's tool (another program, or a
# copy someone put there) is never replaced: it is said, and the tool stays usable as
# ./courier. When ~/.local/bin is not on PATH, the line that puts it there is printed.
set -euo pipefail
cd "$(dirname "$0")/.."

say() { printf 'install-cli: %s\n' "$*"; }

tool=$PWD/courier
[ -x "$tool" ] || { say "$tool is missing or not executable; nothing was linked"; exit 1; }
[ -n "${HOME:-}" ] || { say "HOME is not set; nothing was linked"; exit 1; }
bin=$HOME/.local/bin

if [ -e "$bin" ] && [ ! -d "$bin" ]; then
    say "$bin exists and is not a folder; nothing was linked. Use ./courier here,"
    say "or move $bin aside and run make install-cli again."
    exit 1
fi
mkdir -p "$bin"
for link in "$bin/courier" "$bin/daf"; do
    if [ -L "$link" ] && [ "$(readlink "$link")" = "$tool" ]; then
        say "$link already points to this checkout's courier"
    elif [ -e "$link" ] || [ -L "$link" ]; then
        say "$link exists and is not this checkout's courier: kept as it is. Use ./courier here,"
        say "or remove it and run make install-cli again."
    else
        ln -s "$tool" "$link"
        say "linked $link -> $tool"
    fi
done

case ":${PATH:-}:" in
    *":$bin:"*) say "try it: courier help" ;;
    *)
        say "$bin is not on your PATH yet. Add it (then open a new terminal):"
        # shellcheck disable=SC2016  # printed for the user to paste, not expanded here
        say '    echo '\''export PATH="$HOME/.local/bin:$PATH"'\'' >> ~/.bashrc'
        ;;
esac
