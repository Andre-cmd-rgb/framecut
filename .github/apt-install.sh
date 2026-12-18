#!/usr/bin/env bash
# Installs $APT_PACKAGES on an Ubuntu runner, from cached .deb files when there are some.
#
#   bash .github/apt-install.sh <deb-dir> <cache-hit: true|...>
#
# On a hit, dpkg installs the cached files (no `apt-get update`, which is most of the time).
# Otherwise apt downloads into <deb-dir> and installs from there, and the step's output
# `debs=true` tells main (ci.yml) to save the directory for the next runs on this image.
set -eu
dir="$1"
hit="${2:-}"
if [ "$hit" = true ] && ls "$dir"/*.deb >/dev/null 2>&1; then
    sudo dpkg -i "$dir"/*.deb >/dev/null
    exit 0
fi
mkdir -p "$dir/partial"
sudo apt-get update -q
# Download first (into the cache directory), then install from it.
sudo apt-get install -y -q --no-install-recommends --download-only -o "Dir::Cache::Archives=$dir" $APT_PACKAGES
sudo apt-get install -y -q --no-install-recommends -o "Dir::Cache::Archives=$dir" $APT_PACKAGES
sudo rm -rf "$dir/partial" "$dir/lock"
sudo chown -R "$(id -u):$(id -g)" "$dir"
if ls "$dir"/*.deb >/dev/null 2>&1; then
    echo "debs=true" >> "${GITHUB_OUTPUT:-/dev/null}"
fi
