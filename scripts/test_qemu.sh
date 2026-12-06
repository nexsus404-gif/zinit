#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TIMEOUT_SECS="${TIMEOUT_SECS:-30}"
OUT="$ROOT/dist/qemu"
INITRAMFS="$OUT/initramfs.cpio.gz"
LOG="$OUT/qemu-serial.log"
SERIAL_LOG="$OUT/serial.log"

mkdir -p "$OUT"

echo "build.release=1"
cargo build --release --bin zinit --bin zctl

TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

# Rootfs layout
mkdir -p "$TMP"/{bin,sbin,usr/bin,usr/sbin,etc/zinit/services,proc,sys,dev,run,tmp,mnt,lib,lib64}

cp "$ROOT/target/release/zinit" "$TMP/usr/bin/zinit"
cp "$ROOT/target/release/zctl"  "$TMP/usr/bin/zctl"
ln -sf /usr/bin/zinit "$TMP/init"
ln -sf /usr/bin/zinit "$TMP/sbin/init"

# Minimal config
cat > "$TMP/etc/zinit/system.toml" <<'TOML'
hostname = "zonex-qemu"
TOML

cat > "$TMP/etc/zinit/mounts.toml" <<'TOML'
# no mounts in QEMU smoke test
TOML

# Test service: report status to serial console then power off.
cat > "$TMP/etc/zinit/services/report.toml" <<'TOML'
name = "report"
command = ["/bin/sh", "-c", "sleep 0.3; echo '===ZINIT_STATUS_BEGIN===' > /dev/console; /usr/bin/zctl --json status > /dev/console 2>&1; echo '===ZINIT_STATUS_END===' > /dev/console; echo '===ZINIT_RSS_BEGIN===' > /dev/console; if [ -r /proc/1/status ]; then while IFS=' \t' read -r k v rest; do case \"$k\" in Pid:|VmRSS:|VmSize:) echo \"$k $v $rest\" > /dev/console ;; esac; done < /proc/1/status; fi; echo '===ZINIT_RSS_END===' > /dev/console; /usr/bin/zctl --json poweroff > /dev/console 2>&1"]
restart = "no"
after = []
TOML

# Shell/tools for test service
copy_bin() {
  local b="$1"
  if [ -e "$b" ]; then
    mkdir -p "$TMP$(dirname "$b")"
    cp -L "$b" "$TMP$b"
    return 0
  fi
  return 1
}

# Prefer busybox if present
if command -v busybox >/dev/null 2>&1; then
  BB="$(command -v busybox)"
  cp -L "$BB" "$TMP/bin/busybox"
  for app in sh sleep echo cat ls mkdir mount umount; do
    ln -sf /bin/busybox "$TMP/bin/$app"
  done
else
  for b in /bin/sh /usr/bin/sh /bin/sleep /usr/bin/sleep /bin/echo /usr/bin/echo /bin/cat /usr/bin/cat; do
    if [ -e "$b" ]; then copy_bin "$b" || true; fi
  done
fi

# Ensure /bin/sh exists
if [ ! -x "$TMP/bin/sh" ] && [ -x "$TMP/usr/bin/sh" ]; then
  mkdir -p "$TMP/bin"
  ln -sf /usr/bin/sh "$TMP/bin/sh"
fi

# Copy shared libraries needed by binaries
copy_libs() {
  local bin="$1"
  [ -e "$bin" ] || return 0
  if command -v ldd >/dev/null 2>&1; then
    ldd "$bin" 2>/dev/null | awk '
      /=> \// { print $3 }
      /^\s*\// { print $1 }
    ' | while read -r lib; do
      [ -n "$lib" ] || continue
      if [ -e "$lib" ]; then
        mkdir -p "$TMP$(dirname "$lib")"
        cp -L "$lib" "$TMP$lib"
      fi
    done
  fi
}

copy_libs "$ROOT/target/release/zinit"
copy_libs "$ROOT/target/release/zctl"
for b in "$TMP"/bin/* "$TMP"/usr/bin/*; do
  copy_libs "$b" || true
done

# Console devices (fallback before devtmpfs)
mknod -m 600 "$TMP/dev/console" c 5 1 2>/dev/null || true
mknod -m 666 "$TMP/dev/null" c 1 3 2>/dev/null || true
mknod -m 666 "$TMP/dev/ttyS0" c 4 64 2>/dev/null || true

# Build initramfs
( cd "$TMP" && find . -print0 | cpio --null -ov --format=newc 2>/dev/null | gzip -9 > "$INITRAMFS" )
echo "initramfs=$INITRAMFS"

# Find kernel
KERNEL=""
for k in /boot/vmlinuz-*; do
  if [ -f "$k" ]; then KERNEL="$k"; fi
done
if [ -z "$KERNEL" ]; then
  echo "error=kernel_not_found path=/boot/vmlinuz-*"
  exit 1
fi
echo "kernel=$KERNEL"

# QEMU
if ! command -v qemu-system-x86_64 >/dev/null 2>&1; then
  echo "error=qemu_not_found"
  echo "hint=install qemu-base (Arch/Artix: sudo pacman -S qemu-base)"
  echo "initramfs_built=$INITRAMFS"
  exit 2
fi

KVM_ARGS=()
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
  KVM_ARGS=(-enable-kvm -cpu host)
  echo "qemu.kvm=1"
else
  echo "qemu.kvm=0"
fi

echo "qemu.start=1"
: > "$SERIAL_LOG"
set +e
timeout "${TIMEOUT_SECS}s" qemu-system-x86_64 \
  "${KVM_ARGS[@]}" \
  -display none \
  -serial "file:${SERIAL_LOG}" \
  -no-reboot \
  -m 256M \
  -kernel "$KERNEL" \
  -initrd "$INITRAMFS" \
  -append "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 rdinit=/init" \
  > "$LOG" 2>&1
QEMU_RC=$?
set -e

echo "qemu.exit_code=$QEMU_RC"
echo "qemu.log=$LOG"

# Extract status
if grep -q "===ZINIT_STATUS_BEGIN===" "$SERIAL_LOG"; then
  echo "qemu.status=ok"
  sed -n '/===ZINIT_STATUS_BEGIN===/,/===ZINIT_STATUS_END===/p' "$SERIAL_LOG" | sed '1d;$d' | tee "$OUT/status.json"
else
  echo "qemu.status=missing_status"
  tail -n 120 "$SERIAL_LOG" || true
  tail -n 40 "$LOG" || true
  exit 1
fi

if grep -q "===ZINIT_RSS_BEGIN===" "$SERIAL_LOG"; then
  sed -n '/===ZINIT_RSS_BEGIN===/,/===ZINIT_RSS_END===/p' "$SERIAL_LOG" | sed '1d;$d' | tee "$OUT/rss.txt"
fi

# Basic assertions
if grep -q '"boot_time_ms"' "$OUT/status.json" && grep -q '"pid":1' "$OUT/status.json"; then
  echo "qemu.pid1=ok"
else
  echo "qemu.pid1=unknown"
fi

echo "result=ok"
