#!/bin/sh
# 构建 aarch64 的发布包，以 RHEL 8 家族（glibc 2.28）为基线。
#
# 这样构建出的二进制可以装进 RHEL/Anolis/Rocky/Alma 8 和 9、Debian 10+、Ubuntu 20.04+ 的 arm64 系统。
# 直接在本机 cargo build 出来的二进制要求的是本机的 glibc 版本，装不进这些系统。
#
# x86_64 的发布包不在这里构建：它以 CentOS 7（glibc 2.17）为基线，新老系统用同一个包，
# 见 scripts/build-el7.sh。
#
# 用法：scripts/build-el8.sh
#
# 需要：rustup 管理的 Rust 工具链、cargo-deb、cargo-generate-rpm、unshare、chroot、python3，
#       以及交叉编译器 aarch64-linux-gnu-gcc（apt install gcc-aarch64-linux-gnu）。
# 不需要 root 或 docker：脚本在用户命名空间里 chroot 进 Anolis OS 8.10 的 x86_64 根文件系统，
# 从那里取 arm64 的开发包；以 root 身份运行时只使用挂载命名空间。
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
die() { echo "build-el8.sh: $*" >&2; exit 1; }
log() { echo "==> $*"; }

case "${1:-aarch64}" in
  aarch64) ;;
  x86_64) die "x86_64 的发布包以 CentOS 7 为基线，由 scripts/build-el7.sh 构建" ;;
  *) die "用法：scripts/build-el8.sh（构建 aarch64，不带参数）" ;;
esac
for t in cargo rustc cargo-deb cargo-generate-rpm unshare chroot python3; do
  command -v "$t" >/dev/null 2>&1 || die "找不到 $t"
done
mkdir -p "$CACHE" "$WORK/x86_64"

# 在「用户 + 挂载 + PID」命名空间里 chroot 进 x86_64 的 EL8 根文件系统执行命令，用来运行里面的 dnf。
# 根文件系统目录里只多出挂载点目录和 resolv.conf，其余不变。
el8() {
  R=$ROOTFS/x86_64
  mkdir -p "$R/proc" "$R/dev" "$R/sys" "$R/run" "$R/tmp" "$R/work"
  [ -f "$R/etc/resolv.conf" ] || cp /etc/resolv.conf "$R/etc/resolv.conf"
  if [ "$(id -u)" = 0 ]; then NS="unshare -mpf"; else NS="unshare -Urmpf"; fi
  # shellcheck disable=SC2086
  $NS sh -c '
    R=$1 WORK=$2; shift 2
    mount -t tmpfs tmpfs "$R/run" && mount -t tmpfs tmpfs "$R/tmp" && mount -t proc proc "$R/proc" \
      && mount --rbind /dev "$R/dev" && mount --rbind /sys "$R/sys" && mount --bind "$WORK/x86_64" "$R/work" \
      || { echo "build-el8.sh: 挂载根文件系统失败" >&2; exit 1; }
    exec chroot "$R" /usr/bin/env -i HOME=/root \
      PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin "$@"
  ' sh "$R" "$WORK" "$@"
}

prepare_host() {
  log "准备 Anolis 8.10 的 x86_64 根文件系统（用它里面的 dnf 取 arm64 的开发包）：$ROOTFS/x86_64"
  python3 -I "$REPO/scripts/el8-rootfs.py" pull amd64 "$ROOTFS/x86_64"
  if ! el8 sh -c 'command -v dnf >/dev/null 2>&1 && dnf download --help >/dev/null 2>&1'; then
    log "首次使用：在根文件系统里安装 dnf 插件"
    el8 sh -c 'dnf install -y dnf-plugins-core'
  fi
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

prepare_host
build_aarch64

log "完成。这些包里的二进制以 RHEL 8 家族（glibc 2.28）为基线"
# 按 Cargo.toml 里的版本号列出，免得把 target/ 里留着的老版本也列进来
VER=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
ls -la "target/aarch64-unknown-linux-gnu/generate-rpm/monitor-agent-$VER-1.aarch64.rpm" \
  "target/aarch64-unknown-linux-gnu/debian/monitor-agent_$VER-1_arm64.deb"
