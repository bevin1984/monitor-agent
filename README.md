# monitor-agent

轻量级服务器资源监控 agent。周期性采集主机指标，通过 HTTP/HTTPS 把 JSON 推送到接收端。
**只负责「采集 + 推送」**——分析、告警、可视化等业务功能由接收端/看板系统实现。

## 设计目标

- 运行时资源占用最小：CPU <0.1%、常驻内存 <10–15MB、零磁盘写、**不 fork 任何外部命令**
- 同步 `ureq` + `rustls`（无 tokio 异步运行时、无 sysinfo 后台线程、无本地时序存储）
- 一条命令安装、systemd 托管、开机自启
- 兼容主流发行版：CentOS/Anolis/RHEL/Rocky/Alma（RPM）、Debian/Ubuntu（DEB）

## 采集指标

| 类别 | 指标 | 来源 |
|---|---|---|
| CPU | 使用率、1/5/15 分钟负载、运行/总进程数、进程数 | `/proc/stat`、`/proc/loadavg` |
| 内存 | 总量/已用/可用/已用%、swap | `/proc/meminfo` |
| 磁盘空间 | 每个挂载点的总量/已用/可用/已用% | `/proc/mounts` + `statvfs` |
| 磁盘 IO | 每块盘的读写 bytes/s、iops | `/proc/diskstats` |
| 网络 | 每张网卡的 IP（IPv4/IPv6）、进/出累计字节与带宽 bytes/s | `/proc/net/dev` + `getifaddrs` |
| 连接数 | TCP established / time_wait / listen / total | `/proc/net/tcp`(+`tcp6`) |
| 主机 | hostname、machine-id、product_uuid、OS、内核、CPU 型号/核数、uptime | `/proc/*`、`/etc/*` |

## 上报格式

`POST <server_url>`，`Content-Type: application/json`，KEY 通过请求头（默认 `X-Monitor-Key`）携带，body 不含 key。

```json
{
  "schema_version": 1,
  "agent_version": "0.1.5",
  "ts": 1700000000,
  "label": "web-01",
  "host": { "hostname": "...", "machine_id": "...", "os": "Ubuntu 22.04.3 LTS", "cpu_cores": 8, "uptime_secs": 86400 },
  "cpu": { "usage_percent": 12.3, "load_1": 0.1, "running_procs": 2, "total_procs": 461, "process_count": 180 },
  "memory": { "total_bytes": 17179869184, "used_bytes": 8589934592, "used_percent": 50.0 },
  "disks": [ { "device": "/dev/vda1", "mountpoint": "/", "total_bytes": 53687091200, "used_percent": 50.0 } ],
  "disk_io": [ { "device": "vda", "read_bytes_per_sec": 1024.0, "write_iops": 5 } ],
  "networks": [ { "interface": "eth0", "ipv4": ["10.0.1.20"], "ipv6": ["2001:db8:1::a"], "rx_bytes": 1234567890, "rx_bytes_per_sec": 1024.0 } ],
  "tcp": { "established": 42, "time_wait": 130, "listen": 8, "total": 240 }
}
```

单位：容量 bytes、百分比 0–100、`ts` 为 unix 秒（UTC）。差值类（CPU 使用率、带宽、IO 速率）为「上一采集间隔内的平均值」。

> 📊 **接收端/看板对接**：完整字段说明、HTTP 约定、时序与幂等处理、数据量估算、联调方法，见 [看板开发指南.md](看板开发指南.md)。

## 安装

### 一键脚本（推荐）

```sh
curl -fsSL https://raw.githubusercontent.com/bevin1984/monitor-agent/main/scripts/install.sh | sh -s -- --key <你的KEY> --url <接收端URL> --label web-01
```

`--key` 和 `--url` 一般都要带：包内自带的配置里这两项是占位值，agent 发现 key 仍是占位值会拒绝运行。`--url` 可以省略的两种情况：设置了环境变量 `MONITOR_AGENT_SERVER_URL`，或装完后自己改 `/etc/monitor-agent/config.toml` 里的 `url`。`--label` 可选。

安装指定版本时加 `--version <ver>`（默认 `latest`）。脚本自动识别发行版与架构（x86_64、aarch64、armv7l/armv8l），CentOS / RHEL 7 也可以直接用。

32 位 ARM 设备（如 RK3506 网关）如果访问 GitHub 不稳定，可以先在别的机器上下载 `monitor-agent-armhf.deb` 再拷到设备上，按下面的"包安装"方式安装。

### 包安装

从 [Releases](https://github.com/bevin1984/monitor-agent/releases) 下载，下面的文件名就是 Release 页面上的名字。

RPM 系（CentOS/Anolis/RHEL/Rocky/Alma；CentOS / RHEL 7 把 `dnf` 换成 `yum`）：
```sh
sudo dnf install ./monitor-agent-x86_64.rpm
```
DEB 系（Debian/Ubuntu）：
```sh
sudo apt install ./monitor-agent-amd64.deb
```
arm64（aarch64，Debian/Ubuntu）：
```sh
sudo apt install ./monitor-agent-arm64.deb
```
armhf（32 位 ARM 硬浮点，ARMv7 及以上，仅提供 deb）：
```sh
sudo apt install ./monitor-agent-armhf.deb
```

包安装会自动：创建 `monitor-agent` 系统用户、安装配置到 `/etc/monitor-agent/`、`systemctl enable --now`。包安装不会写入 key 和地址，装完后按"配置"一节修改 `config.toml` 并重启服务。

各架构的包对 glibc 的要求：x86_64 为 **>= 2.17**（CentOS / RHEL 7 及更新的系统），arm64 为 **>= 2.28**（RHEL 8 家族及更新的系统），armhf 为 **>= 2.34**（Ubuntu 22.04 及更新的系统）。

### CentOS / RHEL 7

CentOS / RHEL 7 的 glibc 是 2.17、systemd 是 219、rpm 是 4.11。x86_64 的包以 CentOS 7.9 的 glibc 为基线链接，rpm 内部用 xz 压缩（CentOS 7 的 rpm 不认识较新的 zstd 格式），对 systemd 只要求 219 以上。新老系统用的是同一个包，安装方式没有区别。

systemd 219 不认识单元文件里较新的加固选项，日志里会有 `Unknown lvalue` 或 `Failed to parse … ignoring` 的提示，不影响运行。在 systemd 219 上**不生效**的设置：

- 文件系统保护：`ProtectSystem=strict`（219 不认识 `strict` 这个取值），以及 `ProtectKernelTunables`、`ProtectKernelModules`、`ProtectKernelLogs`、`ProtectControlGroups`、`ProtectClock`、`ProtectHostname`
- 系统调用与内核限制：`SystemCallFilter`、`RestrictNamespaces`、`LockPersonality`、`RestrictRealtime`、`RestrictSUIDSGID`
- 资源限制：`MemoryMax`、`CPUWeight`

其余加固照常生效：以 `monitor-agent` 用户运行、`NoNewPrivileges`、清空 `CapabilityBoundingSet`、`ProtectHome`、`PrivateTmp`、`PrivateDevices`、`RestrictAddressFamilies`，以及 `Nice`、`IOSchedulingClass`。

## 配置

配置文件 `/etc/monitor-agent/config.toml`（升级不覆盖本地修改），完整字段见 `/etc/monitor-agent/config.example.toml`。关键项：

```toml
[server]
url        = "https://your-receiver.example.com/data/server"
key        = "你的KEY"          # 也可用环境变量 MONITOR_AGENT_KEY
key_header = "X-Monitor-Key"
ca_bundle_path = ""              # 企业/自签 CA 的 PEM 路径；留空用内置公共 CA
tls_skip_verify = false

[agent]
interval_minutes = 1             # 采集推送频率（分钟）
label = "web-01"                 # 自定义标识；为空时回退 hostname
machine_id = ""                  # 自定义机器标识；为空时取系统 /etc/machine-id
```

改配置后 `sudo systemctl restart monitor-agent`。

- 环境变量覆盖（优先级高于配置文件）：`MONITOR_AGENT_KEY`、`MONITOR_AGENT_LABEL`、`MONITOR_AGENT_MACHINE_ID`、`MONITOR_AGENT_SERVER_URL`、`MONITOR_AGENT_INTERVAL_MINUTES`
- 自定义 machine_id：系统没有 `/etc/machine-id`（容器、精简系统），或克隆镜像导致重复时，在 `[agent]` 里设置 `machine_id`。**配置值优先于系统值**，留空则取系统值；长度必须正好 32 个字符，每台机器必须唯一且保持不变，修改后接收端会把它当成一台新主机
- 代理：当前构建未启用代理支持，`HTTPS_PROXY`/`HTTP_PROXY`/`NO_PROXY` 环境变量不生效
- 日志级别：配置文件 `[logging] level`（默认 warn，成功静默）；命令行 `-v`/`-vv`/`-vvv` 对应 info/debug/trace；`RUST_LOG` 优先级最高（如 `RUST_LOG=info`）。不要设置 `RUST_LOG=ureq=debug`，它会把带 KEY 的请求头写入日志

## 调试

```sh
monitor-agent --once                                          # 采集一次，JSON 打到 stdout，不推送
monitor-agent --once --config /etc/monitor-agent/config.toml | jq .
monitor-agent --version
journalctl -u monitor-agent -f                                # 日志
systemctl status monitor-agent
```

## 运维注意事项

- **克隆镜像**：批量克隆的虚机 `/etc/machine-id` 可能相同，导致接收端误判为同一台主机。克隆模板前执行 `rm -f /etc/machine-id && systemd-machine-id-setup` 让其重新生成唯一值；不便重新生成时，也可以在 agent 配置里为每台机器设置不同的 `agent.machine_id`。注意 `product_uuid` 仅 root 可读，标准安装以 `monitor-agent` 用户运行时上报为空，不能作为去重依据。
- **RHEL 8 家族（systemd 239）**：单元文件里三个较新的加固选项（`ProtectKernelLogs`、`ProtectClock`、`ProtectHostname`）会被忽略，日志里会有对应的 `Unknown lvalue` 提示，不影响运行。
- **CentOS / RHEL 7（systemd 219）**：多数加固选项和资源限制被忽略，日志里会有十几条 `Unknown lvalue` 提示，不影响运行。哪些设置生效见上面"CentOS / RHEL 7"一节。
- **容器边界**：本 agent 设计安装在物理机/虚机**宿主**上。容器内 `/proc` 未隔离，CPU/内存会反映宿主，不适用于容器内监控。
- **NTP**：`ts` 取系统时钟，部署机须配置 NTP（chrony/systemd-timesyncd）。
- **资源占用**：systemd 已设 `MemoryMax=64M`、`Nice=10`、`IOSchedulingClass=idle`、`CPUWeight=20`，agent 永不抢业务资源。CentOS / RHEL 7 的 systemd 219 不支持 `MemoryMax` 和 `CPUWeight`，这两项在那里不生效。
- **卸载**：`dnf remove monitor-agent` / `apt remove monitor-agent`（不删用户与配置，留给管理员）。

## 构建

不要直接在本机 `cargo build` 后打包：那样编出的二进制要求的是本机的 glibc 版本（例如 Ubuntu 22.04 上是 2.35），在较老的系统上 `dnf` / `rpm` 会因为缺少 `GLIBC_2.3x` 依赖而拒绝安装。用仓库里的脚本构建，它们各自以对应的老系统为基线链接：

```sh
cargo install --locked cargo-deb cargo-generate-rpm   # 打包工具
sudo apt install gcc-aarch64-linux-gnu                 # 仅构建 arm64 时需要
scripts/build-el7.sh                                   # x86_64：rpm + deb，以 CentOS 7.9 为基线（glibc 2.17）
scripts/build-el8.sh                                   # arm64：rpm + deb，以 RHEL 8 为基线（glibc 2.28）
```

- **x86_64（`scripts/build-el7.sh`）**：用宿主机的 gcc，配合从 CentOS 7.9 归档镜像取来的 glibc 做链接，不需要 chroot。首次运行会下载约 45 MB 的索引和软件包，缓存在 `~/.cache/monitor-agent-el7`。构建完会检查二进制要求的 glibc 版本没有超过 2.17，并用 CentOS 7 的 glibc 运行测试。产物：`target/generate-rpm/monitor-agent-<ver>-1.x86_64.rpm`、`target/debian/monitor-agent_<ver>-1_amd64.deb`
- **arm64（`scripts/build-el8.sh`）**：在用户命名空间里 chroot 进 Anolis OS 8.10 的 x86_64 根文件系统取 arm64 的开发包，再用交叉编译器构建，不需要 root 或 docker。首次运行会下载两个架构的镜像（各约 80 MB），缓存在 `~/.cache/monitor-agent-el8`。产物：`target/aarch64-unknown-linux-gnu/generate-rpm/monitor-agent-<ver>-1.aarch64.rpm`、`target/aarch64-unknown-linux-gnu/debian/monitor-agent_<ver>-1_arm64.deb`

armhf（32 位 ARM 硬浮点，ARMv7 及以上，如 RK3506 网关，仅 deb）：

```sh
sudo apt install gcc-arm-linux-gnueabihf
rustup target add armv7-unknown-linux-gnueabihf
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
cargo build --release --target armv7-unknown-linux-gnueabihf
cargo deb --no-build --target armv7-unknown-linux-gnueabihf  # → target/armv7-unknown-linux-gnueabihf/debian/monitor-agent_<ver>-1_armhf.deb
```

- 链接器用环境变量指定，不要写进仓库的 `.cargo/config.toml`：该设置对同架构机器上的原生构建同样生效，会导致在那里找不到链接器。
- armhf 包在 Ubuntu 22.04 上构建，要求目标机 glibc >= 2.34；在更新的发行版上构建的包不一定能在 Ubuntu 22.04 设备上运行。

## 资源占用对比

| 方案 | 内存 | 说明 |
|---|---|---|
| **monitor-agent** | **<15MB** | 仅采集 + 推送，无存储/ML/告警 |
| Netdata（关 ML） | ~100MB | 一体化：存储 + ML + 告警 + 可视化 |
| node_exporter | ~10–30MB | 仅采集，Prometheus 拉取模式 |

## 开发

```sh
cargo test           # 单元测试
cargo run -- --once  # 本地核对采集与 JSON
```

对接文档：[看板开发指南.md](看板开发指南.md)

License: MIT（见 [LICENSE](LICENSE)）
