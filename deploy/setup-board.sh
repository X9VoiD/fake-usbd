#!/bin/sh
set -eu

PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
export PATH

usage() {
    cat <<'EOF'
Usage: setup-board.sh [OPTIONS]

Install fake-usbd, fake-usbd-cli, profiles, udev rules, systemd service,
and (on Armbian Allwinner H3 boards) the USB peripheral device tree overlay.

Options:
  --bin-dir DIR   Directory containing fake-usbd and fake-usbd-cli
  --skip-overlay  Do not apply sun8i-h3-usb-peripheral.dts
  -h, --help      Show this help message and exit

Supports running either from a flat staging directory or directly from the
repository's deploy/ directory.
EOF
}

BIN_DIR=""
SKIP_OVERLAY=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                echo "error: --bin-dir requires a directory argument" >&2
                exit 1
            fi
            BIN_DIR="$2"
            shift 2
            ;;
        --bin-dir=*)
            BIN_DIR="${1#--bin-dir=}"
            if [ -z "$BIN_DIR" ]; then
                echo "error: --bin-dir requires a directory argument" >&2
                exit 1
            fi
            shift
            ;;
        --skip-overlay)
            SKIP_OVERLAY=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "error: run this script with sudo" >&2
    exit 1
fi

STAGE="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if [ -f "$STAGE/udev/99-raw-gadget.rules" ]; then
    RULES_FILE="$STAGE/udev/99-raw-gadget.rules"
else
    RULES_FILE="$STAGE/99-raw-gadget.rules"
fi

if [ -f "$STAGE/systemd/fake-usbd.service" ]; then
    SERVICE_FILE="$STAGE/systemd/fake-usbd.service"
else
    SERVICE_FILE="$STAGE/fake-usbd.service"
fi

if [ -f "$STAGE/overlays/sun8i-h3-usb-peripheral.dts" ]; then
    OVERLAY_FILE="$STAGE/overlays/sun8i-h3-usb-peripheral.dts"
else
    OVERLAY_FILE="$STAGE/sun8i-h3-usb-peripheral.dts"
fi

if [ -d "$STAGE/profiles" ]; then
    PROFILES_DIR="$STAGE/profiles"
else
    PROFILES_DIR="$STAGE/../profiles"
fi

if [ -z "$BIN_DIR" ]; then
    if [ -f "$STAGE/fake-usbd" ]; then
        BIN_DIR="$STAGE"
    else
        BIN_DIR="$STAGE/../target/armv7-unknown-linux-gnueabihf/release"
    fi
fi

if [ ! -f "$BIN_DIR/fake-usbd" ]; then
    echo "error: missing binary: $BIN_DIR/fake-usbd (pass --bin-dir DIR)" >&2
    exit 1
fi
if [ ! -f "$BIN_DIR/fake-usbd-cli" ]; then
    echo "error: missing binary: $BIN_DIR/fake-usbd-cli (pass --bin-dir DIR)" >&2
    exit 1
fi
if [ ! -f "$RULES_FILE" ]; then
    echo "error: missing udev rule: $RULES_FILE" >&2
    exit 1
fi
if [ ! -f "$SERVICE_FILE" ]; then
    echo "error: missing systemd unit: $SERVICE_FILE" >&2
    exit 1
fi
if [ ! -d "$PROFILES_DIR" ]; then
    echo "error: missing profiles directory: $PROFILES_DIR" >&2
    exit 1
fi
PROFILE_COUNT=0
for f in "$PROFILES_DIR"/*.json; do
    if [ -f "$f" ]; then
        PROFILE_COUNT=$((PROFILE_COUNT + 1))
    fi
done
if [ "$PROFILE_COUNT" -eq 0 ]; then
    echo "error: no *.json profiles found in $PROFILES_DIR" >&2
    exit 1
fi

echo "[1/7] Installing binaries and profiles"
install -m 0755 "$BIN_DIR/fake-usbd" /usr/local/bin/fake-usbd
install -m 0755 "$BIN_DIR/fake-usbd-cli" /usr/local/bin/fake-usbd-cli
install -d -m 0755 /etc/fake-usbd /etc/fake-usbd/profiles
install -m 0644 "$PROFILES_DIR"/*.json /etc/fake-usbd/profiles/

echo "[2/7] Creating system user/group fakeusbd"
if ! getent group fakeusbd >/dev/null 2>&1; then
    groupadd --system fakeusbd
fi
if ! id -u fakeusbd >/dev/null 2>&1; then
    useradd --system --gid fakeusbd --no-create-home --shell /usr/sbin/nologin fakeusbd
fi

echo "[3/7] Configuring udev rule and raw_gadget module"
install -m 0644 "$RULES_FILE" /etc/udev/rules.d/99-raw-gadget.rules
printf 'raw_gadget\n' > /etc/modules-load.d/raw-gadget.conf
modprobe raw_gadget || [ -c /dev/raw-gadget ]
udevadm control --reload-rules
udevadm trigger --subsystem-match=misc --sysname-match=raw-gadget
udevadm settle --timeout=10

ls -l /dev/raw-gadget
perms="$(stat -c '%U:%G:%a' /dev/raw-gadget)"
if [ "$perms" != "root:fakeusbd:660" ]; then
    echo "error: unexpected /dev/raw-gadget ownership/mode: $perms (expected root:fakeusbd:660)" >&2
    exit 1
fi

echo "[4/7] Creating /etc/fake-usbd/env (if absent)"
if [ ! -f /etc/fake-usbd/env ]; then
    if command -v openssl >/dev/null 2>&1; then
        TOKEN="$(openssl rand -hex 32)"
    else
        TOKEN="$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"
    fi
    if [ -z "$TOKEN" ]; then
        echo "error: failed to generate FAKE_USBD_TOKEN" >&2
        exit 1
    fi
    (
        umask 0077
        printf 'FAKE_USBD_LISTEN=0.0.0.0:8080\nFAKE_USBD_TOKEN=%s\n' "$TOKEN" > /etc/fake-usbd/env
    )
    unset TOKEN
    chown root:root /etc/fake-usbd/env
    chmod 0600 /etc/fake-usbd/env
    echo "Created /etc/fake-usbd/env (mode 0600, root:root)"
else
    echo "Keeping existing /etc/fake-usbd/env"
fi

echo "[5/7] Checking device tree overlay"
NEEDS_REBOOT=0
if [ "$SKIP_OVERLAY" -eq 1 ]; then
    echo "Skipping device tree overlay (--skip-overlay)"
elif ! command -v armbian-add-overlay >/dev/null 2>&1; then
    echo "Skipping device tree overlay (armbian-add-overlay not found)"
elif [ ! -f "$OVERLAY_FILE" ]; then
    echo "Skipping device tree overlay ($OVERLAY_FILE not found)"
elif [ ! -r /proc/device-tree/compatible ] || ! tr '\0' '\n' < /proc/device-tree/compatible | grep -qx 'allwinner,sun8i-h3'; then
    echo "Skipping device tree overlay (board is not allwinner,sun8i-h3)"
else
    echo "Applying device tree overlay $OVERLAY_FILE"
    armbian-add-overlay "$OVERLAY_FILE"
    NEEDS_REBOOT=1
fi

echo "[6/7] Installing and enabling fake-usbd.service"
install -m 0644 "$SERVICE_FILE" /etc/systemd/system/fake-usbd.service
systemctl daemon-reload
systemctl enable fake-usbd.service
systemctl restart fake-usbd.service

echo "[7/7] Status summary"
systemctl is-active fake-usbd.service
ls -l /dev/raw-gadget
if [ -r /proc/device-tree/soc/usb@1c19000/dr_mode ]; then
    echo "dr_mode: $(tr -d '\0' < /proc/device-tree/soc/usb@1c19000/dr_mode)"
fi
if [ "$NEEDS_REBOOT" -eq 1 ]; then
    echo "Done. Run 'sudo reboot' now so the device tree overlay takes effect."
else
    echo "Done."
fi
