#!/bin/sh
# Installs or updates the calorie tracker. Meals, settings and backups in the data folder are kept.
# For a folder other than Unraid's: curl -fsSL <this file> | sh -s -- /your/folder
set -eu

# In a function, so a download cut short runs nothing.
main() {
    folder="${1:-/mnt/user/appdata/calorie-tracker}"
    if [ $# -eq 0 ] && [ ! -d /mnt/user ]; then
        echo "This isn't an Unraid server, so name a folder: add  -s -- /your/folder  after sh." >&2
        exit 1
    fi
    if ! docker compose version >/dev/null 2>&1; then
        echo "Docker Compose is missing. On Unraid, install Docker Compose Manager from the Apps tab, then run this again." >&2
        exit 1
    fi
    mkdir -p "$folder/data"
    cd "$folder"
    echo "Downloading the latest version into $folder"
    curl -fsSL https://github.com/yurushia/ai-calorie-tracker/archive/refs/heads/main.tar.gz | tar xz --strip-components=1
    chown -R 10001:10001 data # the app's user inside Docker
    echo "Building and starting it. The first time takes a few minutes."
    docker compose up -d --build
    echo "Done. Open http://<your server>:28417. On a new install, create your password straight away."
}

main "$@"
