#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# New, local installations only. Keep the call to main last for streamed input.
set -euo pipefail

dir=/opt/ondaero-hub
project=ondaero-hub
image=docker.io/jokertrup/ondaero-hub:latest
revision=3e88b1ebc4fd9d24fa9c09be9b211272447faa95
compose_sha=4f9aa57bc1632d64f9fc32a9ee1f6d0afb991ffc1400aad5c95d7060f2e9caa2

die() { echo "Ondaero: $*" >&2; exit 1; }

download() {
    if command -v curl >/dev/null; then
        curl -q -fsSL --proto '=https' --retry 3 "$1" -o "$2"
    else
        wget --https-only -O "$2" "$1"
    fi
    echo "$3  $2" | sha256sum -c --status || die "Checksum mismatch for $1"
}

check_ports() {
    local port proto hex files
    for port in 47801 47802 47803; do
        proto=tcp
        if [[ $port == 47802 ]]; then proto=udp; fi
        printf -v hex '%04X' "$port"
        files=("/proc/net/$proto")
        if [[ -e /proc/net/${proto}6 ]]; then files+=("/proc/net/${proto}6"); fi
        # TCP state 0A is LISTEN. Any bound UDP socket may block discovery.
        awk -v suffix=":$hex$" -v proto="$proto" '
            $2 ~ suffix && (proto == "udp" || $4 == "0A") { busy=1 }
            END { exit busy }
        ' "${files[@]}" || die "Cannot use $port/$proto. Check for an existing hub or another listener."
    done
}

install_docker() {
    local repo="https://download.docker.com/linux/$distro"
    local key=/etc/apt/keyrings/ondaero-docker.asc source=/etc/apt/sources.list.d/ondaero-docker.sources
    if grep -qs 'download.docker.com/linux/' /etc/apt/sources.list /etc/apt/sources.list.d/*.{list,sources}; then
        echo "Using the configured Docker repository."
    else
        [[ ! -e $source && ! -e $key ]] || die "Review existing Docker APT files before retrying."
        download "$repo/gpg" "$tmp/docker.asc" 1500c1f56fa9e26b9b8f42452a553675796ade0807cdce11975eb98170b3a570
        cat >"$tmp/docker.sources" <<EOF
Types: deb
URIs: $repo
Suites: $VERSION_CODENAME
Components: stable
Architectures: $arch
Signed-By: $key
EOF
        install -Dm644 "$tmp/docker.asc" "$key"
        install -Dm644 "$tmp/docker.sources" "$source"
    fi
    export DEBIAN_FRONTEND=noninteractive
    apt-get -o Acquire::Retries=3 update
    apt-get install -y --no-install-recommends --no-remove docker-ce docker-ce-cli containerd.io docker-compose-plugin
    systemctl enable --now docker
}

compose() {
    docker compose --project-name "$project" --file "$dir/compose.yaml" "$@"
}

main() {
    [[ $(uname -s) == Linux && -r /etc/os-release ]] || die "Linux is required."
    (( EUID == 0 )) || die "Run as root or use sudo bash."
    [[ -d /run/systemd/system ]] || die "A systemd host is required."
    # shellcheck source=/dev/null
    . /etc/os-release
    distro=$ID
    case "$ID:${VERSION_CODENAME:-}" in
        ubuntu:jammy|ubuntu:noble|ubuntu:resolute|debian:bookworm|debian:trixie) ;;
        raspbian:bookworm|raspbian:trixie) distro=debian ;;
        *) die "Use Ubuntu 22.04/24.04/26.04 or Debian 12/13, including 64-bit Raspberry Pi OS." ;;
    esac
    arch=$(dpkg --print-architecture)
    case "$arch" in amd64|arm64) ;; *) die "A 64-bit amd64 or arm64 OS is required." ;; esac
    [[ ! -e $dir && ! -L $dir ]] || die "$dir already exists. Use the backup and update guide in docs/docker.md."
    check_ports
    # Never use the caller's Compose project, .env, image override or remote daemon.
    cd /
    unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH HUB_DATA COMPOSE_PROFILES
    export DOCKER_HOST=unix:///var/run/docker.sock HUB_IMAGE="$image" COMPOSE_DISABLE_ENV_FILE=1
    tmp=$(mktemp -d /tmp/ondaero.XXXXXXXX)
    trap 'rm -rf -- "$tmp"' EXIT
    download "https://raw.githubusercontent.com/ondaero/ondaero-hub/$revision/compose.yaml" "$tmp/compose.yaml" "$compose_sha"

    if ! command -v docker >/dev/null; then
        echo "Installing Docker Engine and Compose from Docker's stable APT repository..."
        install_docker
    fi
    docker info >/dev/null || die "Start your local Docker Engine and retry."
    docker compose up --help | grep -q -- '--wait-timeout' || die "Install a current Docker Compose plugin with --wait-timeout."
    containers=$(docker ps -aq --filter "label=com.docker.compose.project=$project")
    volumes=$(docker volume ls -q --filter "name=^${project}_hub-data$")
    [[ -z $containers && -z $volumes ]] || die "An Ondaero Compose project or volume already exists. Back up before updating."
    docker pull "$image"
    mkdir -p /opt
    mkdir -m 0755 "$dir"
    install -m 0644 "$tmp/compose.yaml" "$dir/compose.yaml"
    compose up -d --pull never --wait --wait-timeout 90 ||
        die "Check sudo docker compose -f $dir/compose.yaml logs hub before retrying."
    echo "Ondaero Hub is healthy. In Ondaero choose Set up a new hub. Keep the code private."
    if [[ -t 1 ]]; then
        compose logs --no-color hub | grep 'Setup code for Ondaero:' | tail -1 && return 0
    fi
    echo "Read the setup code with: sudo docker compose -f $dir/compose.yaml logs hub"
}

main "$@" </dev/null
