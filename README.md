# zinit

`zinit` is a minimal PID 1 init and process supervisor for Linux, implemented in Rust. It provides a single-threaded event loop, dependency-ordered service startup, and ZonexFS mount orchestration.

## Scope

- PID 1 bootstrap (virtual filesystems, hostname, `oom_score_adj`).
- Mount unit handling from `/etc/zinit/mounts.toml`, including ZonexFS `fsck`/`mount` flow.
- Service supervision from `/etc/zinit/services/*.toml`.
- UNIX socket control plane (`/run/zinit.sock`) for `zctl`.

## Architecture

### Runtime model

- Single-threaded event loop based on `epoll`.
- `signalfd` for `SIGCHLD`, `SIGTERM`, `SIGINT`, `SIGUSR1`, `SIGUSR2` (signals are blocked with `sigprocmask` and consumed from `signalfd`).
- `timerfd` for periodic ticks, restart backoff scheduling, and stop-timeout escalation.
- No `tokio`, no async runtime, no background worker threads in `zinit`.

### Process supervision

- Services are started with `fork()` + `execve()`.
- Before `fork()`, argv/env/cwd and pipe file descriptors are prepared.
- In the child path after `fork()`, only async-signal-safe calls are used (`setsid`, `dup2`, `close`, `chdir`, `execve`, `_exit`, signal mask/reset calls). No Rust heap allocation or formatting is performed in the child path.
- `SIGCHLD` is handled with `waitpid(-1, WNOHANG)` loop.
- Restart policy: `always`, `on-failure`, `no`.
- Restart backoff (exponential): `100ms -> 500ms -> 2000ms -> 10000ms` (reset after `stable_ms` runtime).

### Logs

- For each service, `stdout` and `stderr` are captured through `pipe2(O_NONBLOCK | O_CLOEXEC)`.
- Pipe data is read by the main `epoll` loop into a fixed in-memory ring buffer.
- Ring buffer capacity is exactly 1 MiB per stream/service buffer (`RingBuffer`, fixed allocation).
- `zctl logs` returns tail lines from the ring buffer over IPC.

### ZonexFS integration and FUSE-safe shutdown

- Mount entries are represented as DAG nodes named `mount-<name>`.
- Services may depend on mount nodes (for example `after = ["mount-data"]`).
- For `fs = "zonex"`:
  - optional pre-mount check: `zonex fsck <device> --verify-crc --replay-wal --fix` (when `auto_fsck = true`);
  - mount command: `zonex mount <device> <target> [options...]`.
- A mount unit becomes `ready` only after `st_dev` on the target path changes (confirmed via `stat()` polling).
- `zonex mount` processes are tracked in a separate `storage_daemons` registry.
- `storage_daemons` are not terminated by normal service stop/restart operations.
- Shutdown order:
  1. Stop regular services in reverse dependency order (`SIGTERM`, timeout, then `SIGKILL`).
  2. `umount2(target, 0)` for Zonex mount targets in reverse mount order (kernel issues FUSE destroy; Zonex flushes metadata).
  3. Wait up to 3000 ms for `storage_daemons` exit, then `SIGKILL` only remaining daemons.
  4. `sync()` and `reboot(RB_POWER_OFF|RB_AUTOBOOT)` (real PID 1 mode).

### Device readiness

- Before mounting, `zinit` waits for `/dev/fuse` (for Zonex mounts) and configured block devices.
- Missing `/dev/fuse` triggers a best-effort `modprobe fuse`.
- Device wait uses `inotify` + event wait with per-mount timeout (`device_timeout_ms`).

## Configuration

### `/etc/zinit/system.toml`

```toml
hostname = "zonex-os"
```

### `/etc/zinit/mounts.toml`

```toml
[[mount]]
name = "data"
device = "/dev/vda2"
target = "/data"
fs = "zonex"
options = []
auto_fsck = true
after = []
required = true
device_timeout_ms = 2000
```

This creates a DAG node named `mount-data`.

### `/etc/zinit/services/*.toml`

```toml
name = "logger"
command = ["/usr/bin/loggerd", "--foreground"]
restart = "always"      # always | on-failure | no
after = ["mount-data"]
stop_timeout_ms = 5000
stable_ms = 1000

[env]
RUST_LOG = "info"
```

`command` is argv (no shell). Dependencies may reference services or `mount-<name>` units.

## zctl

`zctl` communicates with `zinit` over `/run/zinit.sock` (JSON line protocol).

Commands:

```bash
zctl status [--json]
zctl start <service> [--json]
zctl stop <service> [--json]
zctl restart <service> [--json]
zctl logs <service> [-n 200] [--json]
zctl poweroff [--json]
zctl reboot [--json]
```

Options:

- `--json`: single-line JSON response.
- `--socket <path>`: override control socket path.

Default output format is compact `key=value` lines.

## Build

```bash
cargo test
cargo build --release --bin zinit --bin zctl
```

## Packages

```bash
./scripts/build_packages.sh
```

Artifacts:

- `dist/zinit_0.2.0_amd64.deb`
- `dist/zinit-0.2.0-x86_64.pkg.tar.zst`

Packaging notes:

- Binaries are installed to `/usr/bin/zinit` and `/usr/bin/zctl`.
- Arch package does not include `/usr/sbin`.

## QEMU smoke test

```bash
./scripts/test_qemu.sh
```

The script builds release binaries, assembles a minimal initramfs, locates `/boot/vmlinuz-*`, and runs QEMU with serial log capture. If `/dev/kvm` is available, it adds `-enable-kvm -cpu host`.

```bash
qemu-system-x86_64 [-enable-kvm -cpu host] -display none -serial file:<log> -no-reboot -m 256M   -kernel <vmlinuz> -initrd <initramfs>   -append "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 rdinit=/init"
```

If `qemu-system-x86_64` is not installed, the script exits with an install hint (`qemu-base`) after building the initramfs.

## Measurements

Environment (this run):

- OS: Linux 6.18.65-1-lts x86_64
- Rust: `cargo` (release build)
- Binary: `/home/nexsus/zinit/target/release/zinit`

QEMU PID 1 boot measurement (`scripts/test_qemu.sh`, KVM enabled, serial console, initramfs + `/boot/vmlinuz-linux-lts`):

- `pid`: `1`
- `boot_time_ms`: `0` (initial service start pass completed in <1 ms)
- `VmRSS`: `3380 kB`
- `VmSize`: `6660 kB`
- `uptime_ms` at status sample: `317 ms` (includes scripted 300 ms delay before status query)
- Result: `zctl --json status` returned over IPC and `zctl poweroff` completed cleanly (`qemu.exit_code=0`)

Local `--test-mode` supervisor measurement (real process, IPC status query, no QEMU):

- `boot_time_ms`: `0`
- `VmRSS`: `3616 kB`
- `VmSize`: `6808 kB`

## Current Limitations

- No user/group switching for services (`setuid/setgid` not implemented).
- No cgroup/resource limits.
- No socket activation or D-Bus integration.
- Service command is exec argv only (no shell expansion).
- IPC authentication is path-permission based only; no fine-grained authorization.
- Mount readiness check uses `st_dev` change polling; it does not validate filesystem health beyond the configured `zonex fsck` invocation.
- QEMU smoke test validates PID 1 boot/control-plane path but does not create a real Zonex block device.
