#!/usr/bin/env bash
# After a deploy: does every container of the stack stay up? (bug fixes 4a)
#
#   infrastructure/deployed-ok.sh [project [service ...]]   # default project: courier
#
# With services named, only their containers count (make deploy names the services it starts:
# a container of another profile, or one left from a service that was removed, is not this
# deploy's business).
#
# `docker compose up --wait` calls a worker without a healthcheck ready as soon as it has
# started, even one that exits a second later and is restarted for ever. So this looks twice,
# DEPLOY_WATCH_S seconds apart (default 20), and fails when a container
#   - is restarting, or was restarted in between (a crash loop),
#   - was running and is not any more,
#   - reports itself unhealthy,
#   - ran once and failed (a one-shot service, such as the migrations, that exited non-zero),
#   - disappeared between the two looks.
# A one-shot service that exited 0 is fine. Exit status 0: all fine; 1: not (what is printed).
set -u

PROJECT=${1:-courier}
shift $(($# > 0 ? 1 : 0))
SERVICES=" $* "
WATCH=${DEPLOY_WATCH_S:-20}
DOCKER=${DOCKER:-docker}

snapshot() {
    local ids
    ids=$($DOCKER ps -aq --filter "label=com.docker.compose.project=$PROJECT") || return 1
    [ -n "$ids" ] || return 0
    # name status exit-code restarts health restart-policy service. A container removed
    # between the two calls makes inspect fail for it alone: the others are still listed.
    # shellcheck disable=SC2086  # one argument per container id
    $DOCKER inspect --format \
        '{{.Name}} {{.State.Status}} {{.State.ExitCode}} {{.RestartCount}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.HostConfig.RestartPolicy.Name}} {{with index .Config.Labels "com.docker.compose.service"}}{{.}}{{else}}-{{end}}' \
        $ids 2>/dev/null | while read -r line; do
            service=${line##* }
            if [ "$SERVICES" = "  " ] || [[ "$SERVICES" == *" $service "* ]]; then
                printf '%s\n' "$line"
            fi
        done
    return 0
}

if ! first=$(snapshot); then
    echo "the containers could not be listed"
    exit 1
fi
if [ -z "$first" ]; then
    echo "no container of '$PROJECT' is there"
    exit 1
fi
sleep "$WATCH"
if ! second=$(snapshot); then
    echo "the containers could not be listed"
    exit 1
fi

problems=0
# A container that was there at the first look and is gone at the second was removed meanwhile.
while read -r name _; do
    [ -n "$name" ] || continue
    if ! printf '%s\n' "$second" | awk -v n="$name" '$1 == n { found = 1 } END { exit !found }'; then
        echo "${name#/} disappeared while it was watched (docker ps -a)"
        problems=$((problems + 1))
    fi
done <<<"$first"
while read -r name status code restarts health policy _; do
    [ -n "$name" ] || continue
    name=${name#/}
    before=$(printf '%s\n' "$first" | awk -v n="/$name" '$1 == n { print $2, $4 }')
    was=${before%% *}
    restarts_before=${before##* }
    if [ "$status" = restarting ] || [ "$was" = restarting ]; then
        echo "$name keeps restarting (a crash loop: docker logs $name)"
        problems=$((problems + 1))
    elif [ -n "$before" ] && [ "$restarts" != "$restarts_before" ]; then
        echo "$name was restarted while it was watched (a crash loop: docker logs $name)"
        problems=$((problems + 1))
    elif [ "$was" = running ] && [ "$status" != running ]; then
        echo "$name stopped ($status, exit code $code: docker logs $name)"
        problems=$((problems + 1))
    elif [ "$health" = unhealthy ]; then
        echo "$name reports itself unhealthy (docker inspect $name)"
        problems=$((problems + 1))
    elif [ "$status" = exited ] && [ "$policy" = no ] && [ "$code" != 0 ]; then
        echo "$name ran once and failed (exit code $code: docker logs $name)"
        problems=$((problems + 1))
    fi
done <<<"$second"

if [ "$problems" -gt 0 ]; then
    echo "$problems container(s) of '$PROJECT' are not in service"
    exit 1
fi
echo "every container of '$PROJECT' stays up"
