#!/bin/sh
# monitor-agent 一键安装脚本
#
# 用法：
#   curl -fsSL <发布地址>/install.sh | sh -s -- --key <KEY> --url <URL> --label <NAME>
#   参数：
#     --key <KEY>       必填。包内配置里的 key 是占位值，不设置 agent 会拒绝运行
#     --url <URL>       接收端地址。一般都要带（包内是占位地址）；已设置环境变量
#                       MONITOR_AGENT_SERVER_URL，或打算装完后自己改配置时可以省略
#     --label <NAME>    可选，服务器自定义标识
#     --version <ver>   可选，版本号或 latest（默认 latest）
#   先下载再用：
#     sh install.sh --key xxx --url https://example.com/data/server --label web-01
#
# 环境变量：
#   MONITOR_AGENT_REPO  发布下载基址（必须以 https:// 开头，默认见下方）

set -e

REPO_BASE="${MONITOR_AGENT_REPO:-https://github.com/bevin1984/monitor-agent/releases}"
case "$REPO_BASE" in
  https://*) ;;
  *) echo "错误：MONITOR_AGENT_REPO 必须以 https:// 开头" >&2; exit 1 ;;
esac
KEY=""
LABEL=""
SERVER_URL=""
VERSION="latest"

while [ $# -gt 0 ]; do
  case "$1" in
    --key) KEY="$2"; shift 2 ;;
    --label) LABEL="$2"; shift 2 ;;
    --url) SERVER_URL="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    -h|--help) sed -n '2,16p' "$0" 2>/dev/null; exit 0 ;;
    *) echo "未知参数: $1（--help 查看用法）" >&2; exit 1 ;;
  esac
done

if [ -z "$KEY" ]; then
  echo "错误：必须提供 --key <KEY>" >&2
  exit 1
fi

# 识别架构（32 位 ARM 为 armv7 硬浮点，只提供 deb 包；不支持 armv6 及更早的 32 位 ARM）
ARCH=$(uname -m)
case "$ARCH" in
  x86_64|amd64)  RUST_ARCH="x86_64";  DEB_ARCH="amd64" ;;
  aarch64|arm64) RUST_ARCH="aarch64"; DEB_ARCH="arm64" ;;
  armv7l|armv8l) RUST_ARCH="";        DEB_ARCH="armhf" ;;
  *) echo "错误：不支持的架构 $ARCH（支持 x86_64、aarch64、armv7l/armv8l）" >&2; exit 1 ;;
esac

# 识别发行版/包类型
PKG_TYPE=""
if [ -f /etc/debian_version ] || grep -qiE '^(ID|ID_LIKE)=.*(debian|ubuntu)' /etc/os-release 2>/dev/null; then
  PKG_TYPE="deb"
elif [ -f /etc/redhat-release ] || grep -qiE '^(ID|ID_LIKE)=.*(rhel|centos|rocky|almalinux|anolis|fedora)' /etc/os-release 2>/dev/null; then
  PKG_TYPE="rpm"
fi
if [ -z "$PKG_TYPE" ]; then
  echo "错误：无法识别发行版（仅支持 rpm/deb 系）" >&2
  exit 1
fi
if [ "$PKG_TYPE" = "rpm" ] && [ -z "$RUST_ARCH" ]; then
  echo "错误：32 位 ARM（$ARCH）只提供 deb 包，不支持 rpm 系发行版" >&2
  exit 1
fi

# 下载地址
if [ "$VERSION" = "latest" ]; then
  DL="${REPO_BASE}/latest/download"
else
  DL="${REPO_BASE}/download/${VERSION}"
fi
if [ "$PKG_TYPE" = "deb" ]; then
  FILE="monitor-agent-${DEB_ARCH}.deb"
else
  FILE="monitor-agent-${RUST_ARCH}.rpm"
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
PKG="${TMP}/${FILE}"

echo "==> 下载 ${DL}/${FILE}"
if command -v curl >/dev/null 2>&1; then
  curl -fsSL "${DL}/${FILE}" -o "$PKG"
elif command -v wget >/dev/null 2>&1; then
  wget -qO "$PKG" "${DL}/${FILE}"
else
  echo "错误：需要 curl 或 wget" >&2; exit 1
fi

echo "==> 安装包（$PKG_TYPE）"
# 先用包管理器安装（能自动补依赖），失败时退回到直接安装。
# 包管理器可能因为与本报无关的原因失败：例如机器上其他软件源（如 adoptium）的元数据下载出错，
# 或本地软件源列表缺失。本包只依赖基础系统里已有的 libc、libgcc、systemd，直接安装一般都能成功。
# 标准输出被丢弃是为了不刷屏；错误信息仍会显示，失败时下面会给出提示。
if [ "$PKG_TYPE" = "deb" ]; then
  if command -v apt-get >/dev/null 2>&1 && apt-get install -y "$PKG" >/dev/null; then
    :
  else
    echo "==> apt 安装失败，改为直接安装"
    dpkg -i "$PKG" || {
      command -v apt-get >/dev/null 2>&1 && apt-get install -fy >/dev/null
      dpkg -i "$PKG"
    }
  fi
else
  if command -v dnf >/dev/null 2>&1 && dnf install -y "$PKG" >/dev/null; then
    :
  elif command -v yum >/dev/null 2>&1 && yum install -y "$PKG" >/dev/null; then
    :
  else
    echo "==> dnf/yum 安装失败，改为直接安装"
    rpm -Uvh "$PKG"
  fi
fi

# 写入配置
CFG=/etc/monitor-agent/config.toml
echo "==> 写入配置 $CFG"
set_conf() {
  # 先做 TOML 字符串转义（\ 和 "），再做 sed 替换串转义（\ 需再翻倍，| 是分隔符，& 是整体匹配）
  toml_val=$(printf '%s' "$2" | sed 's/\\/\\\\/g; s/"/\\"/g')
  sed_val=$(printf '%s' "$toml_val" | sed -e 's/\\/\\\\/g' -e 's/[|&]/\\&/g')
  if grep -q "^$1 *=" "$CFG" 2>/dev/null; then
    sed -i "s|^$1 *=.*|$1 = \"${sed_val}\"|" "$CFG"
  else
    printf '%s = "%s"\n' "$1" "$toml_val" >> "$CFG"
  fi
}
set_conf key "$KEY"
[ -n "$LABEL" ] && set_conf label "$LABEL"
[ -n "$SERVER_URL" ] && set_conf url "$SERVER_URL"
chown root:monitor-agent /etc/monitor-agent "$CFG" 2>/dev/null || true
chmod 750 /etc/monitor-agent 2>/dev/null || true
chmod 640 "$CFG" 2>/dev/null || true

echo "==> 启用并启动服务"
systemctl daemon-reload
systemctl enable monitor-agent
systemctl restart monitor-agent

echo "==> 完成。状态: systemctl status monitor-agent  日志: journalctl -u monitor-agent -f"
