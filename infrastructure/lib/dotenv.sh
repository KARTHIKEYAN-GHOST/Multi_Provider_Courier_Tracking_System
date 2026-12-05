# shellcheck shell=bash
# Reads and writes .env without running it as shell code (bug fixes L49). Source this file.
#
# The format, as Docker Compose also reads it here:
#   KEY=value          one setting per line; KEY is letters, digits and '_', not starting with a digit
#   KEY=value  # ...   an unquoted value ends before a '#' that follows a space or tab
#   # ...              a comment; empty lines are ignored
#   KEY="value"        one level of matching quotes ('...' or "...") around the whole value is
#                      removed; nothing inside is expanded ($VAR, `cmd`, \n stay as written)
# Any other line is refused with its line number (never its content, which may hold a secret).
# A key given twice: the last line wins, as with Compose.

# dotenv_check FILE: fails, naming the line numbers, when a line is not in the format above.
dotenv_check() {
    local file=$1 bad
    bad=$(awk '!/^[A-Za-z_][A-Za-z0-9_]*=/ && !/^[[:space:]]*#/ && !/^[[:space:]]*$/ {printf "%s%d", sep, NR; sep=", "}' "$file")
    if [ -n "$bad" ]; then
        echo "$file: line(s) $bad are not KEY=value, a comment or empty" >&2
        return 1
    fi
}

# _dotenv_unquote VALUE: VALUE without one level of matching surrounding quotes. An unquoted
# value ends, as with Compose, before a '#' that follows a space or tab (an inline comment);
# a '#' inside a word (a URL fragment, a password) is kept.
_dotenv_unquote() {
    local value=$1
    case "$value" in
        \"*|\'*) ;;
        *)
            if [[ $value =~ ^(.*[^[:space:]]|)[[:space:]]+#.*$ ]]; then
                value=${BASH_REMATCH[1]}
            fi
            # Trailing spaces and tabs are not part of an unquoted value either.
            value=${value%"${value##*[![:space:]]}"}
            ;;
    esac
    if [ "${#value}" -ge 2 ]; then
        case "$value" in
            \"*\") value=${value:1:${#value}-2} ;;
            \'*\') value=${value:1:${#value}-2} ;;
        esac
    fi
    printf '%s' "$value"
}

# dotenv_get FILE KEY: prints the value of KEY (empty, and status 1, when absent).
dotenv_get() {
    local file=$1 key=$2 line found=1 value=
    while IFS= read -r line || [ -n "$line" ]; do
        if [ "${line%%=*}" = "$key" ] && [ "$line" != "$key" ]; then
            value=${line#*=}
            found=0
        fi
    done <"$file"
    _dotenv_unquote "$value"
    return "$found"
}

# dotenv_load FILE: exports every setting of FILE into this shell, as `set -a; . FILE` did for
# a file in this format (a value in FILE replaces one already in the environment), without
# running anything.
dotenv_load() {
    local file=$1 line key
    dotenv_check "$file" || return 1
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
            [A-Za-z_]*=*) ;;
            *) continue ;;
        esac
        key=${line%%=*}
        export "$key=$(_dotenv_unquote "${line#*=}")"
    done <"$file"
}

# dotenv_set FILE KEY VALUE: sets KEY to VALUE in FILE (the last line of KEY is replaced, or
# a line is added), keeping the file's permissions; written to a new file first and moved
# into place, so the file is never half written. VALUE is written as it is: only values made
# of letters, digits and -_.:/@% are accepted, which need no quotes.
dotenv_set() {
    local file=$1 key=$2 value=$3 tmp
    case "$key" in
        [A-Za-z_]*) ;;
        *) echo "dotenv_set: bad key" >&2; return 1 ;;
    esac
    case "$key$value" in
        *[!A-Za-z0-9_.:/@%-]*) echo "dotenv_set: the value of $key has characters .env cannot hold unquoted" >&2; return 1 ;;
    esac
    tmp=$(mktemp "$file.XXXXXX")
    chmod --reference="$file" "$tmp"
    KEY=$key VALUE=$value awk '
        BEGIN { key = ENVIRON["KEY"]; value = ENVIRON["VALUE"] }
        { lines[NR] = $0; if (index($0, key "=") == 1) last = NR }
        END {
            for (i = 1; i <= NR; i++) print (i == last ? key "=" value : lines[i])
            if (!last) print key "=" value
        }' "$file" >"$tmp" || { rm -f "$tmp"; return 1; }
    mv "$tmp" "$file"
}

# dotenv_hash VALUE: SHA-256 of VALUE, so two secrets can be compared without showing either.
dotenv_hash() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }

# dotenv_random: 48 random hexadecimal characters (fits URLs, JSON and the RabbitMQ entrypoint).
dotenv_random() { head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'; }

# dotenv_url_password URL USER PASSWORD: URL (scheme://user:password@rest) with its password
# replaced, when its user is USER; status 1 (and nothing printed) otherwise.
dotenv_url_password() {
    local url=$1 user=$2 password=$3
    [[ $url =~ ^([A-Za-z][A-Za-z0-9+.-]*://)([^:@/]+):([^@/]*)@(.*)$ ]] || return 1
    [ "${BASH_REMATCH[2]}" = "$user" ] || return 1
    printf '%s%s:%s@%s' "${BASH_REMATCH[1]}" "$user" "$password" "${BASH_REMATCH[4]}"
}

# The passwords that must never keep the value published in .env.example.
DOTENV_SECRETS="POSTGRES_PASSWORD RABBITMQ_ADMIN_PASSWORD RABBITMQ_ENGINE_PASSWORD ENGINE_DB_PASSWORD REDIS_PASSWORD"

# dotenv_warn_example_secrets ENV EXAMPLE: warns loudly about every password of ENV that is
# the value published in EXAMPLE (compared by hash; neither value is shown). Status 1 if any.
dotenv_warn_example_secrets() {
    local env=$1 example=$2 key mine published found=0
    [ -f "$example" ] || return 0
    for key in $DOTENV_SECRETS; do
        mine=$(dotenv_get "$env" "$key") || true
        published=$(dotenv_get "$example" "$key") || true
        [ -n "$mine" ] && [ -n "$published" ] || continue
        if [ "$(dotenv_hash "$mine")" = "$(dotenv_hash "$published")" ]; then
            found=1
            echo "WARNING: $key in $env is the value published in $example." >&2
        fi
    done
    if [ "$found" = 1 ]; then
        echo "WARNING: anyone who has read $example knows these passwords. Run: make rotate-passwords" >&2
        return 1
    fi
}

# dotenv_engine_url: after dotenv_load, DATABASE_URL with the Engine's own account
# (ENGINE_DB_USER / ENGINE_DB_PASSWORD; bug fixes M2) in place of the superuser, for the
# commands that run the Engine on this machine. Fails when ENGINE_DB_PASSWORD is not set.
dotenv_engine_url() {
    [ -n "${ENGINE_DB_PASSWORD:-}" ] || {
        echo "ENGINE_DB_PASSWORD is not set in .env: run make rotate-passwords (it creates the Engine's database account)" >&2
        return 1
    }
    [[ ${DATABASE_URL:-} =~ ^([A-Za-z][A-Za-z0-9+.-]*://)[^@/]*@(.*)$ ]] || {
        echo "DATABASE_URL in .env is not scheme://user:password@host/database" >&2
        return 1
    }
    printf '%s%s:%s@%s' "${BASH_REMATCH[1]}" "${ENGINE_DB_USER:-courier_engine}" "$ENGINE_DB_PASSWORD" "${BASH_REMATCH[2]}"
}
