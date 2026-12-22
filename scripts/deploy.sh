#!/bin/sh
# Runs on the server, next to compose.yaml and the .env file that sets the tag of each image.
#
# Only the generators already running are updated, so that each one is first started by hand (`docker compose up -d
# <service>`). Compose leaves alone those whose image and settings did not change.
set -eu

services=$(docker compose ps --services --status running --status restarting)
if [ -z "$services" ]; then
    echo "No generator is running yet, nothing to update."
    exit 0
fi

# Unquoted on purpose: one argument per service
docker compose pull $services
docker compose up -d $services
docker image prune --all --force --filter label=gtfsrt.generator
