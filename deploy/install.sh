#!/bin/bash
set -euo pipefail

INSTALL_DIR="/opt/argus"
BIN_LINK="/usr/local/bin/argus"
SERVICE_DST="/etc/systemd/system/argus.service"
SERVICE_USER="argus"
SERVICE_GROUP="adm"

if [ "$(id -u)" -ne 0 ]; then
    echo "error: please run as root (e.g. sudo ./install.sh)" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_SRC="${SCRIPT_DIR}/argus"
UNIT_SRC="${SCRIPT_DIR}/argus.service"

if ! getent group "${SERVICE_GROUP}" >/dev/null 2>&1; then
    groupadd --system "${SERVICE_GROUP}"
fi

if ! id -u "${SERVICE_USER}" >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin \
        "${SERVICE_USER}"
fi

install -d -o "${SERVICE_USER}" -g "${SERVICE_GROUP}" -m 2775 "${INSTALL_DIR}"

if systemctl is-active --quiet argus; then
    systemctl stop argus
fi

for db_file in "${INSTALL_DIR}"/metrics.db*; do
    if [ -f "${db_file}" ]; then
        chown "${SERVICE_USER}:${SERVICE_GROUP}" "${db_file}"
        chmod 0660 "${db_file}"
    fi
done

install -o "${SERVICE_USER}" -g "${SERVICE_GROUP}" -m 0755 \
    "${BIN_SRC}" "${INSTALL_DIR}/argus"
ln -sf "${INSTALL_DIR}/argus" "${BIN_LINK}"
install -m 0644 "${UNIT_SRC}" "${SERVICE_DST}"
echo "Installed argus to ${INSTALL_DIR} (symlink: ${BIN_LINK})."

systemctl daemon-reload
systemctl enable argus
systemctl restart argus

echo "Service status: $(systemctl is-active argus)"
echo "Note: for non-root history/report access, add your user to" \
    "'${SERVICE_GROUP}' and re-login:"
echo "  sudo usermod -aG ${SERVICE_GROUP} \"\$USER\""
