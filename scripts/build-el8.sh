#!/bin/sh
# 以 RHEL 8 家族（glibc 2.28）为基线构建 x86_64 / aarch64 的发布包。
#
# 这样构建出的二进制可以装进 RHEL/Anolis/Rocky/Alma 8 和 9、Debian 10+、Ubuntu 20.04+。
# 直接在本机 cargo build 出来的二进制要求的是本机的 glibc 版本，装不进这些系统。
#
# 用法：scripts/build-el8.sh [x86_64] [aarch64]        不带参数时两个架构都构建
#
# 需要：rustup 管理的 Rust 工具链、cargo-deb、cargo-generate-rpm、unshare、chroot、python3；
#       构建 aarch64 还需要交叉编译器 aarch64-linux-gnu-gcc（apt install gcc-aarch64-linux-gnu）。
# 不需要 root 或 docker：脚本在用户命名空间里 chroot 进 Anolis OS 8.10 的根文件系统完成构建，
# 以 root 身份运行时只使用挂载命名空间。
#
# 环境变量：
#   MONITOR_AGENT_EL8_CACHE  缓存目录（根文件系统、编译产物），默认 ~/.cache/monitor-agent-el8
#   EL8_IMAGE                所用容器镜像，默认 registry.openanolis.cn/openanolis/anolisos:8.10

set -eu

REPO=$(cd "$(dirname "$0")/.." && pwd)
CACHE=${MONITOR_AGENT_EL8_CACHE:-$HOME/.cache/monitor-agent-el8}
ROOTFS=$CACHE/rootfs
WORK=$CACHE/work
CROSS=aarch64-linux-gnu
ARCHS=${*:-"x86_64 aarch64"}

die() { echo "build-el8.sh: $*" >&2; exit 1; }
log() { echo "==> $*"; }

for a in $ARCHS; do
  case "$a" in x86_64|aarch64) ;; *) die "不认识的架构 $a（可选 x86_64、aarch64）" ;; esac
done
for t in cargo rustc cargo-deb cargo-generate-rpm unshare chroot python3; do
  command -v "$t" >/dev/null 2>&1 || die "找不到 $t"
done
RUST_SYSROOT=$(rustc --print sysroot)
[ -x "$RUST_SYSROOT/bin/cargo" ] || die "$RUST_SYSROOT/bin/cargo 不存在，需要 rustup 安装的工具链"
CARGO_DIR=${CARGO_HOME:-$HOME/.cargo}
[ -d "$CARGO_DIR" ] || die "找不到 cargo home 目录 $CARGO_DIR"
mkdir -p "$CACHE" "$WORK/x86_64/home"

# 在「用户 + 挂载 + PID」命名空间里 chroot 进 x86_64 的 EL8 根文件系统执行命令。
# 根文件系统目录里只多出挂载点目录和 resolv.conf，其余不变。
el8() {
  R=$ROOTFS/x86_64
  mkdir -p "$R/proc" "$R/dev" "$R/sys" "$R/run" "$R/tmp" "$R/opt/rust" "$R/opt/cargo" "$R/src" "$R/work"
  [ -f "$R/etc/resolv.conf" ] || cp /etc/resolv.conf "$R/etc/resolv.conf"
  if [ "$(id -u)" = 0 ]; then NS="unshare -mpf"; else NS="unshare -Urmpf"; fi
  # shellcheck disable=SC2086
  $NS sh -c '
    R=$1 REPO=$2 RUST=$3 WORK=$4 CARGO=$5; shift 5
    mount -t tmpfs tmpfs "$R/run" && mount -t tmpfs tmpfs "$R/tmp" && mount -t proc proc "$R/proc" \
      && mount --rbind /dev "$R/dev" && mount --rbind /sys "$R/sys" \
      && mount --bind "$RUST" "$R/opt/rust" && mount --bind "$CARGO" "$R/opt/cargo" \
      && mount --bind "$REPO" "$R/src" && mount --bind "$WORK/x86_64" "$R/work" \
      || { echo "build-el8.sh: 挂载根文件系统失败" >&2; exit 1; }
    exec chroot "$R" /usr/bin/env -i HOME=/work/home \
      PATH=/opt/rust/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
      CARGO_HOME=/opt/cargo CARGO_TARGET_DIR=/work/target "$@"
  ' sh "$R" "$REPO" "$RUST_SYSROOT" "$WORK" "$CARGO_DIR" "$@"
}

prepare_x86_64() {
  log "准备 x86_64 的 Anolis 8.10 根文件系统：$ROOTFS/x86_64"
  python3 -I "$REPO/scripts/el8-rootfs.py" pull amd64 "$ROOTFS/x86_64"
  if ! el8 sh -c 'command -v gcc >/dev/null 2>&1 && command -v dnf >/dev/null 2>&1 && dnf download --help >/dev/null 2>&1'; then
    log "首次使用：在根文件系统里安装编译器和 dnf 插件"
    el8 sh -c 'dnf install -y gcc gcc-c++ make dnf-plugins-core'
  fi
}

build_x86_64() {
  log "构建 x86_64（Anolis 8.10，glibc 2.28）"
  el8 sh -c 'cd /src && cargo build --release --locked'
  log "测试 x86_64（在 glibc 2.28 里运行）"
  el8 sh -c 'cd /src && cargo test --locked'
  log "打包 x86_64"
  mkdir -p "$REPO/target/release"
  cp "$WORK/x86_64/target/release/monitor-agent" "$REPO/target/release/monitor-agent"
  cd "$REPO" && cargo deb --no-build && cargo generate-rpm
}

build_aarch64() {
  CROSS_GCC=$(command -v "$CROSS-gcc" || die "找不到 $CROSS-gcc（构建 aarch64 需要：apt install gcc-$CROSS）")
  log "准备 aarch64 的 Anolis 8.10 根文件系统：$ROOTFS/aarch64"
  python3 -I "$REPO/scripts/el8-rootfs.py" pull arm64 "$ROOTFS/aarch64"
  if [ ! -f "$ROOTFS/aarch64/usr/lib64/crt1.o" ]; then
    log "首次使用：取 aarch64 的 glibc 开发包，解进根文件系统作为 sysroot"
    mkdir -p "$WORK/x86_64/rpms"
    # 不加 --resolve：只取这两个包本身。让 dnf 求解依赖会和 chroot 里已装的 x86_64 版冲突
    el8 sh -c 'dnf download --forcearch=aarch64 --destdir=/work/rpms glibc-devel glibc-headers'
    for r in "$WORK/x86_64/rpms"/glibc-devel-*.aarch64.rpm "$WORK/x86_64/rpms"/glibc-headers-*.aarch64.rpm; do
      python3 -I "$REPO/scripts/el8-rootfs.py" unpack-rpm "$r" "$ROOTFS/aarch64"
    done
  fi
  cat > "$CACHE/aarch64-el8-gcc" <<EOF
#!/bin/sh
# 由 scripts/build-el8.sh 生成：用宿主机的交叉 gcc，以 Anolis 8.10 的 aarch64 根文件系统为 sysroot
exec $CROSS_GCC --sysroot="$ROOTFS/aarch64" -B"$ROOTFS/aarch64/usr/lib64/" -std=gnu17 "\$@"
EOF
  chmod +x "$CACHE/aarch64-el8-gcc"
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$CACHE/aarch64-el8-gcc"
  export CC_aarch64_unknown_linux_gnu="$CACHE/aarch64-el8-gcc"
  export AR_aarch64_unknown_linux_gnu="$CROSS-ar"
  log "构建 aarch64（交叉编译，目标是 Anolis 8.10 的 glibc 2.28）"
  cd "$REPO" && CARGO_TARGET_DIR="$WORK/aarch64" cargo build --release --locked --target aarch64-unknown-linux-gnu
  mkdir -p target/aarch64-unknown-linux-gnu/release
  cp "$WORK/aarch64/aarch64-unknown-linux-gnu/release/monitor-agent" target/aarch64-unknown-linux-gnu/release/monitor-agent
  if command -v qemu-aarch64 >/dev/null 2>&1; then
    # 装了 qemu-user 就顺手运行一下。前缀目录里不能有 proc 子目录，否则 qemu 会把 /proc 的访问带偏
    P=$CACHE/sysroot-aarch64
    mkdir -p "$P/usr"
    ln -sfn "$ROOTFS/aarch64/usr/lib" "$P/lib"
    ln -sfn "$ROOTFS/aarch64/lib64" "$P/lib64"
    ln -sfn "$ROOTFS/aarch64/usr/lib64" "$P/usr/lib64"
    log "用 qemu-aarch64 运行：$(qemu-aarch64 -L "$P" target/aarch64-unknown-linux-gnu/release/monitor-agent --version)"
  fi
  log "打包 aarch64"
  cargo deb --no-build --target aarch64-unknown-linux-gnu
  CROSS_OBJDUMP="$CROSS-objdump" cargo generate-rpm --target aarch64-unknown-linux-gnu \
    --auto-req scripts/rpm-find-requires-cross.sh
}

for a in $ARCHS; do
  case "$a" in
    x86_64) prepare_x86_64; build_x86_64 ;;
    aarch64) prepare_x86_64; build_aarch64 ;;
  esac
done

log "完成。这些包里的二进制以 RHEL 8 家族（glibc 2.28）为基线"
for a in $ARCHS; do
  case "$a" in
    x86_64) ls -la target/generate-rpm/*.rpm target/debian/*amd64.deb ;;
    aarch64) ls -la target/aarch64-unknown-linux-gnu/generate-rpm/*.rpm target/aarch64-unknown-linux-gnu/debian/*.deb ;;
  esac
done
