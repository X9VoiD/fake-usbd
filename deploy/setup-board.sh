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

read_dt_str() {
    if [ -r "$1" ]; then
        tr -d '\0' < "$1"
    fi
}

read_env_value() {
    env_file="$1"
    key="$2"
    sed -n "s/^${key}=//p" "$env_file" | sed -n '$p'
}

overlay_listed() {
    env_file="$1"
    name="$2"
    [ -r "$env_file" ] || return 1
    overlays_val="$(read_env_value "$env_file" "user_overlays")"
    for item in $overlays_val; do
        if [ "$item" = "$name" ]; then
            return 0
        fi
    done
    return 1
}

read_raw_gadget_config() {
    kver="$(uname -r)"
    RAW_GADGET_CFG=""
    RAW_GADGET_CFG_SOURCE=""
    if [ -r "/boot/config-$kver" ]; then
        RAW_GADGET_CFG_SOURCE="/boot/config-$kver"
        RAW_GADGET_CFG="$(sed -n 's/^CONFIG_USB_RAW_GADGET=//p' "$RAW_GADGET_CFG_SOURCE" | sed -n '1p')"
    elif [ -r /proc/config.gz ] && command -v gzip >/dev/null 2>&1; then
        RAW_GADGET_CFG_SOURCE="/proc/config.gz"
        RAW_GADGET_CFG="$(gzip -dc /proc/config.gz 2>/dev/null | sed -n 's/^CONFIG_USB_RAW_GADGET=//p' | sed -n '1p')"
    fi
}

check_stock_gadget_conflicts() {
    check_udc="$1"
    if command -v systemctl >/dev/null 2>&1; then
        for unit in getty@ttyGS0.service usb-gadget.service; do
            if systemctl is-active --quiet "$unit" 2>/dev/null; then
                echo "warning: conflicting service active: $unit (disable with: sudo systemctl disable --now $unit)" >&2
            fi
        done
    fi

    loaded_mods=""
    if [ -r /proc/modules ]; then
        for mod in g_serial g_ether g_mass_storage g_multi; do
            if grep -q "^${mod} " /proc/modules; then
                loaded_mods="$loaded_mods $mod"
            fi
        done
    fi
    if [ -n "$loaded_mods" ]; then
        echo "warning: conflicting USB gadget module(s) loaded:$loaded_mods (remove with: sudo modprobe -r$loaded_mods)" >&2
    fi

    for udc_file in /sys/kernel/config/usb_gadget/*/UDC; do
        [ -r "$udc_file" ] || continue
        bound="$(tr -d '\r\n ' < "$udc_file")"
        if [ -n "$bound" ]; then
            echo "warning: configfs gadget bound to '$bound' at $udc_file (unbind with: echo \"\" | sudo tee $udc_file)" >&2
        fi
    done

    if [ "$check_udc" -eq 1 ]; then
        udc_ok=0
        for uevent in /sys/class/udc/*/uevent; do
            [ -r "$uevent" ] || continue
            udc_name="$(read_env_value "$uevent" "USB_UDC_NAME")"
            if [ -n "$udc_name" ]; then
                udc_ok=1
                break
            fi
        done
        if [ "$udc_ok" -eq 0 ]; then
            echo "warning: no usable UDC with USB_UDC_NAME= found under /sys/class/udc/ (check dr_mode, extcon0, and stock gadgets)" >&2
        fi
    fi
}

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
read_raw_gadget_config
case "$RAW_GADGET_CFG" in
    y)
        echo "CONFIG_USB_RAW_GADGET=y (built into kernel); skipping modprobe"
        ;;
    m)
        printf 'raw_gadget\n' > /etc/modules-load.d/raw-gadget.conf
        if ! modprobe raw_gadget && [ ! -c /dev/raw-gadget ]; then
            echo "error: failed to load raw_gadget module and /dev/raw-gadget is missing" >&2
            exit 1
        fi
        ;;
    *)
        if [ -n "$RAW_GADGET_CFG_SOURCE" ]; then
            if [ ! -c /dev/raw-gadget ]; then
                echo "error: CONFIG_USB_RAW_GADGET is unset or disabled in $RAW_GADGET_CFG_SOURCE and /dev/raw-gadget is missing (requires Linux >= 5.7 with CONFIG_USB_RAW_GADGET=y/m or out-of-tree xairy/raw-gadget)" >&2
                exit 1
            fi
            echo "warning: CONFIG_USB_RAW_GADGET is not enabled in $RAW_GADGET_CFG_SOURCE; continuing because /dev/raw-gadget exists" >&2
        else
            if modprobe raw_gadget; then
                printf 'raw_gadget\n' > /etc/modules-load.d/raw-gadget.conf
            elif [ ! -c /dev/raw-gadget ]; then
                echo "error: kernel config is unreadable, modprobe raw_gadget failed, and /dev/raw-gadget is missing (requires Linux >= 5.7 with CONFIG_USB_RAW_GADGET=y/m or out-of-tree xairy/raw-gadget)" >&2
                exit 1
            fi
        fi
        ;;
esac
udevadm control --reload-rules
udevadm trigger --subsystem-match=misc --sysname-match=raw-gadget
udevadm settle --timeout=10

if [ ! -c /dev/raw-gadget ]; then
    echo "error: /dev/raw-gadget character device is missing (verify CONFIG_USB_RAW_GADGET=y/m or out-of-tree xairy/raw-gadget)" >&2
    exit 1
fi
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
    case "$TOKEN" in
        *[!0-9a-fA-F]*|"")
            echo "error: failed to generate valid hex FAKE_USBD_TOKEN" >&2
            exit 1
            ;;
    esac
    if [ "${#TOKEN}" -ne 64 ]; then
        echo "error: generated FAKE_USBD_TOKEN has length ${#TOKEN} (expected 64 hex characters)" >&2
        exit 1
    fi
    TMP_ENV=""
    trap 'if [ -n "${TMP_ENV:-}" ]; then rm -f "$TMP_ENV"; fi' EXIT
    trap 'if [ -n "${TMP_ENV:-}" ]; then rm -f "$TMP_ENV"; fi; exit 129' HUP
    trap 'if [ -n "${TMP_ENV:-}" ]; then rm -f "$TMP_ENV"; fi; exit 130' INT
    trap 'if [ -n "${TMP_ENV:-}" ]; then rm -f "$TMP_ENV"; fi; exit 143' TERM
    TMP_ENV="$(umask 0077 && mktemp /etc/fake-usbd/env.XXXXXX)"
    (
        umask 0077
        printf 'FAKE_USBD_LISTEN=0.0.0.0:8080\nFAKE_USBD_TOKEN=%s\n' "$TOKEN" > "$TMP_ENV"
    )
    unset TOKEN
    chown root:root "$TMP_ENV"
    chmod 0600 "$TMP_ENV"
    mv -f "$TMP_ENV" /etc/fake-usbd/env
    TMP_ENV=""
    trap - EXIT HUP INT TERM
    echo "Created /etc/fake-usbd/env (mode 0600, root:root)"
else
    chown root:root /etc/fake-usbd/env
    chmod 0600 /etc/fake-usbd/env
    env_listen="$(read_env_value /etc/fake-usbd/env "FAKE_USBD_LISTEN")"
    env_token="$(read_env_value /etc/fake-usbd/env "FAKE_USBD_TOKEN")"
    if [ -z "$env_listen" ]; then
        echo "warning: /etc/fake-usbd/env is missing or has empty FAKE_USBD_LISTEN (daemon defaults to 127.0.0.1:8080)" >&2
    fi
    if [ -z "$env_token" ]; then
        echo "warning: /etc/fake-usbd/env is missing or has empty FAKE_USBD_TOKEN (authentication disabled)" >&2
    fi
    unset env_listen env_token
    echo "Keeping existing /etc/fake-usbd/env (enforced mode 0600, root:root)"
fi

echo "[5/7] Checking device tree overlay"
NEEDS_REBOOT=0
DT_OTG_DIR=""
DT_EHCI0_DIR=""
DT_OHCI0_DIR=""
if [ -d /proc/device-tree/soc/usb@1c19000 ]; then
    DT_OTG_DIR="/proc/device-tree/soc/usb@1c19000"
    DT_EHCI0_DIR="/proc/device-tree/soc/usb@1c1a000"
    DT_OHCI0_DIR="/proc/device-tree/soc/usb@1c1a400"
elif [ -d /proc/device-tree/soc/usb@01c19000 ]; then
    DT_OTG_DIR="/proc/device-tree/soc/usb@01c19000"
    DT_EHCI0_DIR="/proc/device-tree/soc/usb@01c1a000"
    DT_OHCI0_DIR="/proc/device-tree/soc/usb@01c1a400"
fi

if [ "$SKIP_OVERLAY" -eq 1 ]; then
    echo "Skipping device tree overlay (--skip-overlay)"
elif ! command -v armbian-add-overlay >/dev/null 2>&1; then
    echo "Skipping device tree overlay (armbian-add-overlay not found)"
elif [ ! -f "$OVERLAY_FILE" ]; then
    echo "Skipping device tree overlay ($OVERLAY_FILE not found)"
elif [ ! -r /proc/device-tree/compatible ] || ! tr '\0' '\n' < /proc/device-tree/compatible | grep -qx 'allwinner,sun8i-h3'; then
    echo "Skipping device tree overlay (board is not allwinner,sun8i-h3)"
else
    dr_mode=""
    ehci0_status=""
    ohci0_status=""
    if [ -n "$DT_OTG_DIR" ]; then
        dr_mode="$(read_dt_str "$DT_OTG_DIR/dr_mode")"
        ehci0_status="$(read_dt_str "$DT_EHCI0_DIR/status")"
        ohci0_status="$(read_dt_str "$DT_OHCI0_DIR/status")"
    fi
    if [ "$DT_OTG_DIR" = "/proc/device-tree/soc/usb@01c19000" ]; then
        echo "warning: live device tree uses legacy /soc/usb@01c19000; verify target-path values in $OVERLAY_FILE" >&2
    fi
    if [ "$dr_mode" = "peripheral" ] && [ "$ehci0_status" = "disabled" ] && [ "$ohci0_status" = "disabled" ]; then
        echo "Device tree overlay already active ($DT_OTG_DIR dr_mode=peripheral, ehci0/ohci0 disabled)"
    elif [ "$dr_mode" = "peripheral" ]; then
        echo "Device tree overlay partially applied (dr_mode=peripheral, ehci0/ohci0 not both disabled); re-applying $OVERLAY_FILE"
        armbian-add-overlay "$OVERLAY_FILE"
        NEEDS_REBOOT=1
    elif [ -f /boot/overlay-user/sun8i-h3-usb-peripheral.dtbo ] && overlay_listed /boot/armbianEnv.txt "sun8i-h3-usb-peripheral"; then
        echo "Device tree overlay already staged in /boot/overlay-user and /boot/armbianEnv.txt (reboot pending)"
        NEEDS_REBOOT=1
    else
        echo "Applying device tree overlay $OVERLAY_FILE"
        armbian-add-overlay "$OVERLAY_FILE"
        NEEDS_REBOOT=1
    fi
fi

echo "[6/7] Installing and enabling fake-usbd.service"
install -m 0644 "$SERVICE_FILE" /etc/systemd/system/fake-usbd.service
systemctl daemon-reload
systemctl enable fake-usbd.service
if ! systemctl restart fake-usbd.service || ! systemctl is-active --quiet fake-usbd.service; then
    echo "error: fake-usbd.service failed to start" >&2
    systemctl status fake-usbd.service --no-pager >&2 || true
    journalctl -u fake-usbd.service -n 20 --no-pager >&2 || true
    exit 1
fi

echo "[7/7] Status summary"
echo "fake-usbd.service: active"
ls -l /dev/raw-gadget
if [ -n "$DT_OTG_DIR" ] && [ -r "$DT_OTG_DIR/dr_mode" ]; then
    echo "dr_mode ($DT_OTG_DIR): $(read_dt_str "$DT_OTG_DIR/dr_mode")"
fi
if [ "$NEEDS_REBOOT" -eq 0 ]; then
    check_stock_gadget_conflicts 1
else
    check_stock_gadget_conflicts 0
fi
if [ "$NEEDS_REBOOT" -eq 1 ]; then
    echo "Done. Run 'sudo reboot' now so the device tree overlay takes effect."
else
    echo "Done."
fi
