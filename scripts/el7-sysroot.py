#!/usr/bin/env python3
"""准备 CentOS 7.9（glibc 2.17）的 sysroot，供 scripts/build-el7.sh 链接 x86_64 的发布包（rpm 和 deb）。
只依赖标准库。

用法：
  el7-sysroot.py <rpm 缓存目录> <sysroot 目录>
      从 CentOS 7.9 的归档镜像取 glibc 的头文件、链接用的库和运行库，解到 sysroot 目录。
      解包由同目录的 el8-rootfs.py unpack-rpm 完成。sysroot 已就绪时直接返回。

CentOS 7 已停止维护，软件包只在归档站点上。按 MIRRORS 的顺序逐个尝试，
每个包都按归档元数据里记录的 sha256 校验，元数据文件本身也校验。
"""
import gzip
import hashlib
import os
import subprocess
import sys
import urllib.request
import xml.etree.ElementTree as ET

MIRRORS = [
    "https://mirrors.aliyun.com/centos-vault/7.9.2009",
    "https://mirrors.tuna.tsinghua.edu.cn/centos-vault/7.9.2009",
    "https://mirrors.ustc.edu.cn/centos-vault/7.9.2009",
    "https://vault.centos.org/7.9.2009",
]
REPOS = ["os/x86_64", "updates/x86_64"]
# glibc 运行库、链接用的 crt 文件和 libc.so、C 头文件；gcc 包是为了它带的 crtbeginS.o / crtendS.o
# （在 CentOS 7 上它们属于 gcc 包而不是 libgcc）。宿主机新版 gcc 自带的这两个文件会引入
# GLIBC_2.18 依赖，CentOS 7 上无法满足，所以必须换成这里的。
PACKAGES = ["glibc", "glibc-devel", "glibc-headers", "kernel-headers", "libgcc", "gcc"]
READY_MARK = ".el7-sysroot-ready"
NS = {"c": "http://linux.duke.edu/metadata/common", "r": "http://linux.duke.edu/metadata/rpm"}
NS_REPO = {"r": "http://linux.duke.edu/metadata/repo"}


def fetch(url):
    with urllib.request.urlopen(url, timeout=180) as r:
        return r.read()


def first_ok(paths):
    """依次用各个镜像取同一个路径，返回第一个成功的内容。"""
    last = None
    for m in MIRRORS:
        try:
            return fetch("%s/%s" % (m, paths)), m
        except Exception as e:  # 网络错误、镜像缺文件：换下一个镜像
            last = e
    raise SystemExit("取不到 %s：%s" % (paths, last))


def vercmp(a, b):
    """rpm 风格的版本号比较：按「数字 / 非数字」分段逐段比。"""
    def split(s):
        out, cur, digit = [], "", None
        for ch in s:
            d = ch.isdigit()
            if digit is not None and d != digit:
                out.append(cur)
                cur = ""
            cur += ch
            digit = d
        if cur:
            out.append(cur)
        return out

    x, y = split(a), split(b)
    for i in range(max(len(x), len(y))):
        p = x[i] if i < len(x) else ""
        q = y[i] if i < len(y) else ""
        if p == q:
            continue
        if p.isdigit() and q.isdigit():
            return 1 if int(p) > int(q) else -1
        if p.isdigit() != q.isdigit():
            return 1 if p.isdigit() else -1
        return 1 if p > q else -1
    return 0


def primary_xml(rpm_dir, repo):
    """取仓库的包索引 primary.xml.gz 并校验。归档不会再变，按文件名缓存在 rpm 目录下，命中就不再下载。"""
    repomd = ET.fromstring(first_ok("%s/repodata/repomd.xml" % repo)[0])
    primary = repomd.find(".//r:data[@type='primary']", NS_REPO)
    loc = primary.find("r:location", NS_REPO).get("href")
    sha256 = primary.findtext("r:checksum", namespaces=NS_REPO)
    cached = os.path.join(rpm_dir, "repodata", os.path.basename(loc))
    blob = None
    if os.path.exists(cached):
        with open(cached, "rb") as f:
            blob = f.read()
        if hashlib.sha256(blob).hexdigest() != sha256:
            blob = None
    if blob is None:
        # flush：输出被重定向时 Python 会攒着不写，会排到子进程的输出后面，顺序就乱了
        print("  下载 %s/%s（%.1f MB）" % (repo, loc, int(primary.findtext("r:size", namespaces=NS_REPO)) / 1e6),
              flush=True)
        blob, _ = first_ok("%s/%s" % (repo, loc))
        if hashlib.sha256(blob).hexdigest() != sha256:
            raise SystemExit("primary.xml.gz 的校验和不匹配：%s/%s" % (repo, loc))
        os.makedirs(os.path.dirname(cached), exist_ok=True)
        with open(cached, "wb") as f:
            f.write(blob)
    return ET.fromstring(gzip.decompress(blob))


def newest(rpm_dir):
    """在 os 和 updates 两个仓库的元数据里，为每个需要的包挑出 x86_64（或 noarch）的最新版本。"""
    best = {}
    for repo in REPOS:
        os.makedirs(rpm_dir, exist_ok=True)
        root = primary_xml(rpm_dir, repo)
        for pkg in root.iterfind("c:package", NS):
            name = pkg.findtext("c:name", namespaces=NS)
            arch = pkg.findtext("c:arch", namespaces=NS)
            # 同一个包 32 位的条目也在：只要 64 位的，noarch 的包（如果有）优先取先找到的
            if name not in PACKAGES or (arch != "x86_64" and not (arch == "noarch" and name not in best)):
                continue
            ver = pkg.find("c:version", NS)
            key = "%s-%s" % (ver.get("ver"), ver.get("rel"))
            if name not in best or vercmp(key, best[name]["key"]) > 0:
                best[name] = {
                    "key": key,
                    "path": "%s/%s" % (repo, pkg.find("c:location", NS).get("href")),
                    "sha256": pkg.findtext("c:checksum", namespaces=NS),
                }
    missing = [p for p in PACKAGES if p not in best]
    if missing:
        raise SystemExit("归档里找不到这些包：%s" % "、".join(missing))
    return best


def main(rpm_dir, sysroot):
    ready = os.path.join(sysroot, READY_MARK)
    if os.path.exists(ready):
        print("sysroot 已就绪：%s" % sysroot)
        return
    best = newest(rpm_dir)
    files = []
    for name in PACKAGES:
        info = best[name]
        path = os.path.join(rpm_dir, os.path.basename(info["path"]))
        need = True
        if os.path.exists(path):
            with open(path, "rb") as f:
                need = hashlib.sha256(f.read()).hexdigest() != info["sha256"]
        if need:
            data, _ = first_ok(info["path"])
            if hashlib.sha256(data).hexdigest() != info["sha256"]:
                raise SystemExit("校验和不匹配：%s" % info["path"])
            with open(path, "wb") as f:
                f.write(data)
        files.append(path)
    unpack = os.path.join(os.path.dirname(os.path.abspath(__file__)), "el8-rootfs.py")
    os.makedirs(sysroot, exist_ok=True)
    for path in files:
        subprocess.run([sys.executable, "-I", unpack, "unpack-rpm", path, sysroot], check=True)
    with open(ready, "w", encoding="utf-8") as f:
        f.write("\n".join("%s %s" % (n, best[n]["key"]) for n in PACKAGES) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    main(sys.argv[1], sys.argv[2])
