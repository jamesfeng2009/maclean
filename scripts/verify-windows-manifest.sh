#!/usr/bin/env bash
# T-032 真验证：Windows exe 里到底有没有 manifest 和图标。
#
# 为什么需要这个脚本：`cargo check` 不链接，`rustc-link-arg-bins` 这种只影响
# 链接期的改动在 check 阶段完全看不出来 —— 也就是说 build.rs 写错了、
# rc 没跑、链接器把 .res 丢了，`check-windows.sh` 依然全绿。
# 所以这里真的交叉构建一次 exe，再把 PE 资源目录拆出来看。
#
# 用法：
#   ./scripts/verify-windows-manifest.sh
#
# 依赖：cargo-xwin（与 check-windows.sh 相同）、python3（解析 PE 资源）。

set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TARGET="x86_64-pc-windows-msvc"
EXE="target/$TARGET/debug/maclean.exe"

echo "== 交叉构建 $TARGET 的 maclean.exe（需要链接，不只是 check）=="
if cargo xwin build --target "$TARGET" -p maclean-cli --bin maclean 2>&1 | tail -3; then
  :
else
  echo "✗ 交叉构建失败" >&2
  exit 1
fi

if [ ! -f "$EXE" ]; then
  echo "✗ 没生成 $EXE" >&2
  exit 1
fi

python3 - "$EXE" <<'PY'
import struct, sys

path = sys.argv[1]
d = open(path, "rb").read()

pe = struct.unpack_from("<I", d, 0x3C)[0]
if d[pe:pe + 4] != b"PE\0\0":
    sys.exit("不是 PE 文件")
nsec = struct.unpack_from("<H", d, pe + 6)[0]
optsz = struct.unpack_from("<H", d, pe + 20)[0]
opt = pe + 24
magic = struct.unpack_from("<H", d, opt)[0]
# PE32+ 的数据目录从可选头 +112 开始；PE32 是 +96。（踩过一次：
# 用 240 当偏移会读到 .text 里，解析出一堆垃圾类型。）
dd = opt + (112 if magic == 0x20B else 96)
res_rva, res_size = struct.unpack_from("<II", d, dd + 2 * 8)
if res_rva == 0:
    sys.exit("✗ exe 里没有资源目录（.rsrc）—— manifest/图标都没进")

sec_off = opt + optsz
sections = []
for i in range(nsec):
    o = sec_off + i * 40
    vsz, va, rsz, ro = struct.unpack_from("<IIII", d, o + 8)
    sections.append((va, vsz, ro, rsz))

def rva2off(rva):
    for va, vsz, ro, rsz in sections:
        if va <= rva < va + max(vsz, rsz):
            return ro + (rva - va)
    return None

base = rva2off(res_rva)
NAMES = {3: "RT_ICON", 14: "RT_GROUP_ICON", 16: "RT_VERSION", 24: "RT_MANIFEST"}

def types(off):
    n_named, n_id = struct.unpack_from("<HH", d, off + 12)
    out = []
    for i in range(n_named + n_id):
        nameid, offv = struct.unpack_from("<II", d, off + 16 + i * 8)
        out.append((nameid, offv))
    return out

named = [t for t, _ in types(base)]
print("资源类型:", ", ".join(NAMES.get(t, str(t)) for t in named))

fail = []
if 24 not in named:
    fail.append("缺少 RT_MANIFEST（manifest 没进 exe）")
if 3 not in named:
    fail.append("缺少 RT_ICON（图标没进 exe）")
if 14 not in named:
    fail.append("缺少 RT_GROUP_ICON（图标组没进 exe）")

# 挖出 manifest 正文，逐项核对关键声明 —— 只要 rc 用了错的源文件就会露馅。
# 资源树是三跳：类型 → 名字/ID → 语言，语言那一跳的偏移才指向「数据项」
# （DataRVA/DataSize/Codepage/Reserved 16 字节），别再往下当目录走。
if 24 in named:
    name_dir = base + (dict(types(base))[24] & 0x7FFFFFFF)
    lang_dir = base + (types(name_dir)[0][1] & 0x7FFFFFFF)
    data_entry = base + types(lang_dir)[0][1]
    data_rva, data_size = struct.unpack_from("<II", d, data_entry)
    moff = rva2off(data_rva)
    xml = d[moff:moff + data_size].decode("utf-8", "replace")
    for needle in ("longPathAware", "permonitorv2", "asInvoked", "men.sunge.maclean"):
        if needle not in xml:
            fail.append(f"manifest 里缺 {needle}")
    print(f"manifest 大小: {data_size} 字节")

if fail:
    print("✗ " + "；".join(fail))
    sys.exit(1)
print("✓ exe 内含 manifest(longPathAware/permonitorv2/asInvoked) 与图标")
PY

rc=$?
if [ "$rc" -ne 0 ]; then
  echo "✗ T-032 的 exe 资源校验未通过" >&2
  exit "$rc"
fi
echo "✓ $EXE 资源校验通过"