#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${HOME}/.local/bin"
SYSTEMD_USER_DIR="${HOME}/.config/systemd/user"
SERVICE_NAME="ai-notify-agent.service"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

echo "=== Installing AINotify Agent systemd user service ==="

# 1. Install binary if present in build target
if [[ -f "${REPO_ROOT}/target/release/ai-notify-agent" ]]; then
    mkdir -p "${BIN_DIR}"
    install -m 755 "${REPO_ROOT}/target/release/ai-notify-agent" "${BIN_DIR}/ai-notify-agent"
    echo "Installed ai-notify-agent binary to ${BIN_DIR}/ai-notify-agent"
fi

# 2. Copy systemd unit file
mkdir -p "${SYSTEMD_USER_DIR}"
cp "${REPO_ROOT}/systemd/${SERVICE_NAME}" "${SYSTEMD_USER_DIR}/${SERVICE_NAME}"
echo "Installed unit file to ${SYSTEMD_USER_DIR}/${SERVICE_NAME}"

# 3. Reload systemd daemon and enable service
systemctl --user daemon-reload
systemctl --user enable "${SERVICE_NAME}"
echo "Enabled ${SERVICE_NAME}."
echo "To start immediately, run: systemctl --user start ${SERVICE_NAME}"
echo "To check status, run:       systemctl --user status ${SERVICE_NAME}"
