#!/usr/bin/env python3
"""准备 RHEL 8 家族（Anolis OS 8.10）的根文件系统，供 scripts/build-el8.sh 使用。只依赖标准库。

用法：
  el8-rootfs.py pull <amd64|arm64> <目标目录>
      通过 Registry HTTP API 拉取容器镜像并解包成根文件系统（不需要 docker）。
      目标目录已就绪时直接返回。镜像可用环境变量 EL8_IMAGE 覆盖，
      格式为 <registry>/<仓库>:<标签>，默认 registry.openanolis.cn/openanolis/anolisos:8.10
  el8-rootfs.py unpack-rpm <file.rpm> <目标目录>
      把一个 rpm 包的内容解到目标目录（用于给交叉编译准备 sysroot）。
"""
import gzip
import hashlib
import json
import lzma
import os
import shutil
import struct
import sys
import tarfile
import urllib.error
import urllib.parse
import urllib.request

ACCEPT = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])
READY_MARK = ".el8-rootfs-ready"


# ---------- 容器镜像 ----------

class Registry:
    def __init__(self, host, repo):
        self.base = "https://%s/v2/%s" % (host, repo)
        self.scope = "repository:%s:pull" % repo
        self.token = None

    def open(self, url, headers=None, timeout=120):
        """带认证打开一个地址；没有 token 或 token 失效（401）时，取一次匿名 token 后重试一次。"""
        hdrs = dict(headers or {})
        if self.token:
            hdrs["Authorization"] = "Bearer " + self.token
        req = urllib.request.Request(url, headers=hdrs)
        try:
            return urllib.request.urlopen(req, timeout=timeout)
        except urllib.error.HTTPError as e:
            if e.code != 401:
                raise
            challenge = e.headers.get("Www-Authenticate", "")
            e.close()
            self.auth(challenge)
            req.add_header("Authorization", "Bearer " + self.token)
            return urllib.request.urlopen(req, timeout=timeout)

    def auth(self, challenge):
        parts = {}
        for item in challenge.split("Bearer", 1)[-1].split(","):
            if "=" in item:
                k, v = item.split("=", 1)
                parts[k.strip()] = v.strip().strip('"')
        query = urllib.parse.urlencode({"service": parts.get("service", ""), "scope": self.scope})
        with urllib.request.urlopen(parts["realm"] + "?" + query, timeout=60) as r:
            data = json.load(r)
        self.token = data.get("token") or data.get("access_token")
        if not self.token:
            raise SystemExit("取不到匿名拉取 token")

    def manifest(self, reference):
        r = self.open(self.base + "/manifests/" + reference, {"Accept": ACCEPT})
        return json.load(r)

    def blob_to_file(self, digest, dest):
        h = hashlib.sha256()
        r = self.open(self.base + "/blobs/" + digest, timeout=600)
        with open(dest, "wb") as f:
            while True:
                chunk = r.read(1 << 20)
                if not chunk:
                    break
                h.update(chunk)
                f.write(chunk)
        return "sha256:" + h.hexdigest()


def remove_any(path):
    if os.path.islink(path) or os.path.isfile(path):
        os.remove(path)
    elif os.path.isdir(path):
        shutil.rmtree(path)


def extract_layer(path, root):
    """解开一层到 root，处理 OCI 的白障（.wh.）文件；设备文件非 root 建不了，跳过。"""
    with tarfile.open(path, "r:*") as tar:
        members = tar.getmembers()
        for m in members:
            name, base = m.name.lstrip("./"), os.path.basename(m.name)
            if base == ".wh..wh..opq":
                d = os.path.join(root, os.path.dirname(name))
                for entry in (os.listdir(d) if os.path.isdir(d) else []):
                    remove_any(os.path.join(d, entry))
            elif base.startswith(".wh."):
                target = os.path.join(root, os.path.dirname(name), base[4:])
                if os.path.lexists(target):
                    remove_any(target)
        for m in members:
            name = m.name.lstrip("./")
            if not name or name.startswith("../") or os.path.isabs(name) or os.path.basename(name).startswith(".wh."):
                continue
            dest = os.path.join(root, name)
            if m.isdir():
                # 上层镜像会再次列出已有的目录：只补建，绝不能删了重建，否则会清空下层装进去的文件
                os.makedirs(dest, exist_ok=True)
                continue
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            if os.path.lexists(dest):
                remove_any(dest)
            if m.issym():
                os.symlink(m.linkname, dest)
            elif m.isfile():
                with tar.extractfile(m) as src, open(dest, "wb") as out:
                    shutil.copyfileobj(src, out, 1 << 20)
                os.chmod(dest, m.mode & 0o7777)


def cmd_pull(arch, dest):
    if os.path.exists(os.path.join(dest, "etc/os-release")):
        print("根文件系统已就绪：%s" % dest)
        return
    registry, repo_tag = os.environ.get(
        "EL8_IMAGE", "registry.openanolis.cn/openanolis/anolisos:8.10").split("/", 1)
    repo, tag = repo_tag.rsplit(":", 1)
    reg = Registry(registry, repo)
    top = reg.manifest(tag)
    if "manifests" in top:  # 多架构清单：挑出指定平台
        found = [m for m in top["manifests"]
                 if (m.get("platform") or {}).get("os") == "linux"
                 and (m.get("platform") or {}).get("architecture") == arch]
        if not found:
            raise SystemExit("镜像里没有 linux/%s 平台" % arch)
        man = reg.manifest(found[0]["digest"])
    else:
        man = top
    tmp = dest + ".tmp"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    cfg = reg.blob_to_file(man["config"]["digest"], os.path.join(tmp, "config.json"))
    if cfg != man["config"]["digest"]:
        raise SystemExit("config 摘要不匹配")
    config = json.load(open(os.path.join(tmp, "config.json"), encoding="utf-8"))
    if config.get("architecture") != arch:
        raise SystemExit("镜像架构是 %s，不是 %s" % (config.get("architecture"), arch))
    os.makedirs(dest, exist_ok=True)
    for i, layer in enumerate([l for l in man["layers"] if l["size"] > 0], 1):
        path = os.path.join(tmp, "layer-%d" % i)
        print("  [%d/%d] 下载 %.1f MB" % (i, len(man["layers"]), layer["size"] / 1e6), flush=True)
        if reg.blob_to_file(layer["digest"], path) != layer["digest"]:
            raise SystemExit("层摘要不匹配: %s" % layer["digest"])
        extract_layer(path, dest)
        os.remove(path)
    shutil.rmtree(tmp, ignore_errors=True)
    open(os.path.join(dest, READY_MARK), "w").close()
    print("根文件系统已准备好：%s" % dest)


# ---------- rpm ----------

def read_rpm_header(data, off):
    if data[off:off + 8] != b"\x8e\xad\xe8\x01\x00\x00\x00\x00":
        raise SystemExit("rpm 头部魔数不匹配")
    nindex, hsize = struct.unpack(">II", data[off + 8:off + 16])
    base = off + 16
    tags = {}
    for i in range(nindex):
        tag, typ, o, cnt = struct.unpack(">IIII", data[base + 16 * i: base + 16 * i + 16])
        pos = base + 16 * nindex + o
        if typ == 6:  # STRING
            value = data[pos:data.index(b"\0", pos)].decode("utf-8", "replace")
        elif typ in (8, 9):  # STRING_ARRAY / I18NSTRING
            value = []
            for _ in range(cnt):
                end = data.index(b"\0", pos)
                value.append(data[pos:end].decode("utf-8", "replace"))
                pos = end + 1
        else:
            value = data[pos:pos + 4 * cnt]
        tags[tag] = value
    return tags, base + 16 * nindex + hsize


def cmd_unpack_rpm(path, dest):
    data = open(path, "rb").read()
    if data[:4] != b"\xed\xab\xee\xdb":
        raise SystemExit("不是 rpm 包: %s" % path)
    _, sig_end = read_rpm_header(data, 96)
    hdr, payload_off = read_rpm_header(data, (sig_end + 7) & ~7)
    raw = data[payload_off:]
    if raw[:4] == b"\x28\xb5\x2f\xfd":
        import compression.zstd
        payload = compression.zstd.decompress(raw)
    elif raw[:6] == b"\xfd7zXZ\x00":
        payload = lzma.decompress(raw)
    elif raw[:2] == b"\x1f\x8b":
        payload = gzip.decompress(raw)
    else:
        raise SystemExit("认不出负载的压缩方式（%s）" % (hdr.get(1125) or "?"))
    off, count = 0, 0
    while payload[off:off + 6] in (b"070701", b"070702"):
        f = [int(payload[off + 6 + 8 * i: off + 14 + 8 * i], 16) for i in range(13)]
        mode, filesize, namesize = f[1], f[6], f[11]
        name = payload[off + 110: off + 110 + namesize - 1].decode("utf-8", "replace")
        off = (off + 110 + namesize + 3) & ~3
        body = payload[off:off + filesize]
        off = (off + filesize + 3) & ~3
        if name == "TRAILER!!!":
            break
        name = name.lstrip("./")
        if not name or name.startswith("../"):
            continue
        target = os.path.join(dest, name)
        kind = mode & 0o170000
        if kind == 0o040000:
            os.makedirs(target, exist_ok=True)
        elif kind == 0o120000:  # 符号链接：内容即链接目标
            os.makedirs(os.path.dirname(target), exist_ok=True)
            if os.path.lexists(target):
                remove_any(target)
            os.symlink(body.decode("utf-8", "replace"), target)
            count += 1
        elif kind == 0o100000 and filesize:
            os.makedirs(os.path.dirname(target), exist_ok=True)
            if os.path.lexists(target):
                remove_any(target)
            with open(target, "wb") as fh:
                fh.write(body)
            os.chmod(target, mode & 0o7777)
            count += 1
    print("已解开 %s：%s，写入 %d 项" % (os.path.basename(path), hdr.get(1000), count))


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "pull" and sys.argv[2] in ("amd64", "arm64"):
        cmd_pull(sys.argv[2], sys.argv[3])
    elif len(sys.argv) == 4 and sys.argv[1] == "unpack-rpm":
        cmd_unpack_rpm(sys.argv[2], sys.argv[3])
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main()
