#!/bin/sh
# 构建 x86_64 的发布包（rpm 和 deb），以 CentOS 7.9（glibc 2.17）为基线。
#
# 这样构建出的二进制在 CentOS / RHEL 7 上能装，在新系统上照样能装：glibc 不低于 2.17 的 x86_64 系统用同一个包，
# 不需要为老系统单独出包。直接在本机 cargo build 出来的二进制要求的是本机的 glibc 版本，装不进较老的系统。
#
# 用法：scripts/build-el7.sh
#
# 需要：rustup 管理的 Rust 工具链、cargo-deb、cargo-generate-rpm、gcc、objdump、python3。
# 不需要 root、docker 或 chroot：用宿主机的 gcc，配合从 CentOS 7.9 归档取来的 glibc 2.17 做链接。
#
# 环境变量：
#   MONITOR_AGENT_EL7_CACHE  缓存目录（rpm、sysroot、编译产物），默认 ~/.cache/monitor-agent-el7

set -eu

REPO=$(cd "$(dirname "$0")/.." && pwd)
CACHE=${MONITOR_AGENT_EL7_CACHE:-$HOME/.cache/monitor-agent-el7}
RPMS=$CACHE/rpms
SYSROOT=$CACHE/sysroot
LINK=$CACHE/link
TARGET=x86_64-unknown-linux-gnu

die() { echo "build-el7.sh: $*" >&2; exit 1; }
log() { echo "==> $*"; }

for t in cargo rustc cargo-deb cargo-generate-rpm gcc objdump python3; do
  command -v "$t" >/dev/null 2>&1 || die "找不到 $t"
done
mkdir -p "$CACHE" "$REPO/target/generate-rpm"

log "准备 CentOS 7.9 的 glibc 2.17 sysroot：$SYSROOT"
python3 -I "$REPO/scripts/el7-sysroot.py" "$RPMS" "$SYSROOT"

# 宿主机 gcc 自带的 crtbeginS.o / crtendS.o 会带来 GLIBC_2.18 依赖，CentOS 7 上满足不了，
# 所以换成 CentOS 7 的 gcc 包里带的那两个（在 CentOS 7 上它们属于 gcc 包，不是 libgcc 包）。
# 不能把 gcc 4.8 的整个目录加进搜索路径：里面的旧头文件会盖过宿主机 gcc 自己的头文件。
# 因此只把用到的文件放进 $LINK。libgcc_s.so 只是个链接入口，指向 sysroot 里的真身。
# 目录名是 gcc 的内部版本号（CentOS 7 的 gcc 4.8.5 用的是 4.8.2），按启动文件所在的位置找，不写死
GCC_LIB=""
for d in "$SYSROOT"/usr/lib/gcc/x86_64-redhat-linux/*/; do
  if [ -f "${d}crtbeginS.o" ] && [ -f "${d}crtendS.o" ]; then GCC_LIB=${d%/}; break; fi
done
[ -n "$GCC_LIB" ] || die "sysroot 里没有 CentOS 7 gcc 的启动文件"
[ -f "$SYSROOT/lib64/libgcc_s.so.1" ] || die "sysroot 里没有 libgcc_s"
mkdir -p "$LINK"
ln -sfn "$GCC_LIB/crtbeginS.o" "$LINK/crtbeginS.o"
ln -sfn "$GCC_LIB/crtendS.o" "$LINK/crtendS.o"
ln -sfn "$SYSROOT/lib64/libgcc_s.so.1" "$LINK/libgcc_s.so"

# -std=gnu17：新版 gcc 默认按 C23 编译，glibc 2.17 的头文件过不了
cat > "$CACHE/x86_64-el7-gcc" <<EOF
#!/bin/sh
# 由 scripts/build-el7.sh 生成：用宿主机的 gcc，以 CentOS 7.9 的 glibc 为链接目标
exec $(command -v gcc) --sysroot="$SYSROOT" -B"$SYSROOT/usr/lib64/" -B"$LINK" -std=gnu17 "\$@"
EOF
chmod 755 "$CACHE/x86_64-el7-gcc"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$CACHE/x86_64-el7-gcc"
export CC_x86_64_unknown_linux_gnu="$CACHE/x86_64-el7-gcc"
cd "$REPO"

log "构建 x86_64（链接基线：CentOS 7.9 的 glibc 2.17）"
CARGO_TARGET_DIR="$CACHE/target" cargo build --release --locked --target "$TARGET"
BIN=$CACHE/target/$TARGET/release/monitor-agent

# 链接基线是否真的降下来了，以二进制实际引用的符号版本为准；工具链或依赖升级后可能变
max_glibc=$(objdump -T "$BIN" | grep -oE 'GLIBC_[0-9.]+' | sort -uV | tail -1)
if [ "$(printf 'GLIBC_2.17\n%s\n' "$max_glibc" | sort -V | tail -1)" != GLIBC_2.17 ]; then
  die "二进制需要 $max_glibc，超出了 CentOS 7 的 glibc 2.17"
fi
log "二进制要求的 glibc 符号版本最高为 $max_glibc"

log "测试 x86_64（测试程序用 CentOS 7 的加载器和 glibc 2.17 运行）"
RUN="$SYSROOT/lib64/ld-linux-x86-64.so.2 --library-path $SYSROOT/lib64"
CARGO_TARGET_DIR="$CACHE/target" cargo test --no-run --locked --message-format=json --target "$TARGET" \
  > "$CACHE/test-binaries.jsonl"
python3 -I - "$CACHE/test-binaries.jsonl" > "$CACHE/test-binaries.txt" <<'PY'
import json
import sys

for line in open(sys.argv[1], encoding="utf-8"):
    try:
        msg = json.loads(line)
    except ValueError:  # cargo 混在 JSON 流里的普通文本
        continue
    if msg.get("executable"):
        print(msg["executable"])
PY
[ -s "$CACHE/test-binaries.txt" ] || die "没有生成测试程序"
while read -r t; do
  # shellcheck disable=SC2086
  $RUN "$t" || die "测试失败：$t"
done < "$CACHE/test-binaries.txt"

log "运行检查：$($RUN "$BIN" --version)"

log "打包 rpm（xz 压缩：CentOS 7 的 rpm 不认识默认的 zstd）"
# 依赖由 rpm-find-requires-cross.sh 用 objdump 从二进制里读出来；CROSS_OBJDUMP 不设的话它什么都读不出来。
# rpm 的依赖在 Cargo.toml 的 el7 变体里（systemd >= 219），不带 --variant 的那套用于 arm64
CARGO_TARGET_DIR="$CACHE/target" CROSS_OBJDUMP=objdump cargo generate-rpm --variant el7 --target "$TARGET" \
  --auto-req scripts/rpm-find-requires-cross.sh --payload-compress xz -o "$REPO/target/generate-rpm"

log "打包 deb"
# -o：编译产物在 $CACHE 里，不指定的话 deb 会跟着写到那里，而不是仓库的 target/ 下
mkdir -p "$REPO/target/debian"
CARGO_TARGET_DIR="$CACHE/target" cargo deb --no-build --target "$TARGET" -o "$REPO/target/debian"

log "完成："
# 按 Cargo.toml 里的版本号列出，免得把 target/ 里留着的老版本也列进来
VER=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
ls -la "$REPO/target/generate-rpm/monitor-agent-$VER-1.x86_64.rpm" "$REPO/target/debian/monitor-agent_$VER-1_amd64.deb"
