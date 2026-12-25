#!/bin/sh
# 交叉打 rpm 时的依赖探测程序，用法：
#   CROSS_OBJDUMP=aarch64-linux-gnu-objdump \
#     cargo generate-rpm --target aarch64-unknown-linux-gnu --auto-req scripts/rpm-find-requires-cross.sh
#
# cargo-generate-rpm 自带的依赖探测基于 ldd，处理不了其他架构的二进制（会提示"不是动态可执行文件"），
# 打出的 rpm 就没有 glibc 版本依赖，在 glibc 过旧的系统上能装上却跑不起来。
# 本程序的接口与 RPM 的 find-requires 相同：从标准输入读取文件路径，向标准输出打印依赖。
# 用目标平台的 objdump（环境变量 CROSS_OBJDUMP）读取 NEEDED 与 GLIBC/GCC 符号版本。
# 环境变量 RPM_DEP_SUFFIX 是依赖项的架构后缀，64 位目标为 "(64bit)"（默认），32 位目标留空。

suffix="${RPM_DEP_SUFFIX-(64bit)}"

while read -r f; do
  [ -f "$f" ] || continue
  [ "$(head -c 4 "$f" 2>/dev/null)" = "$(printf '\177ELF')" ] || continue
  "$CROSS_OBJDUMP" -p "$f" | awk -v s="$suffix" '/NEEDED/ && $2 !~ /^ld-linux/ {print $2 "()" s}'
  "$CROSS_OBJDUMP" -T "$f" | grep -oE '(GLIBC|GCC)_[0-9.]+' | sort -u \
    | awk -v s="$suffix" '{v = $1; lib = (v ~ /^GCC_/) ? "libgcc_s.so.1" : "libc.so.6"; print lib "(" v ")" s}'
done
