#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# dependencies = ["openpyxl>=3.1"]
# ///
"""生成剧集上传清单 xlsx。

数据来源: out/<剧名>/<集数>.mp4
一行对应一部剧, 末尾一行总计:
    剧名 | 集数(总集数) | 姓名 | 时长(全剧求和) | 上传链接(网盘)
明细行时长用 mm:ss, 总计行用纯分钟数(十进制小数, 不进位到小时)。
上传链接列留空，供上传后手工/脚本回填。

依赖由 PEP 723 内联声明, 不写入项目 pyproject.toml。

用法:
    uv run --no-project scripts/make-upload-sheet.py \
        --series "师尊带我炸修真,梨落忘川雪" --name 安安
"""

from __future__ import annotations

import argparse
import re
import struct
import sys
from pathlib import Path

from openpyxl import Workbook
from openpyxl.styles import Alignment, Font, PatternFill
from openpyxl.utils import get_column_letter

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_ROOT = REPO_ROOT / "out"

HEADERS = ["剧名", "集数", "姓名", "时长", "上传链接(网盘)"]
COLUMN_WIDTHS = [28, 8, 12, 10, 46]


def mp4_duration(path: Path) -> float | None:
    """从 mp4 的 moov/mvhd box 读取时长(秒)，失败返回 None。

    不启动 ffprobe 进程：逐集 ffprobe 在几百集时每个进程启动开销会累积到几十秒；
    直接解析文件头只需微秒级。mvhd 的 timescale/duration 与 ffprobe format=duration 一致。
    """
    try:
        with path.open("rb") as f:
            pos = 0
            while True:
                f.seek(pos)
                hdr = f.read(8)
                if len(hdr) < 8:
                    return None
                size, typ = struct.unpack(">I4s", hdr)
                header_size = 8
                if size == 1:
                    size = struct.unpack(">Q", f.read(8))[0]
                    header_size = 16
                if size < header_size:
                    return None
                if typ == b"moov":
                    end = pos + size
                    sub = pos + header_size
                    while sub < end:
                        f.seek(sub)
                        h = f.read(8)
                        if len(h) < 8:
                            break
                        s, t = struct.unpack(">I4s", h)
                        if t == b"mvhd":
                            data = f.read(s - 8)
                            if data[0] == 0:
                                timescale, duration = struct.unpack(">II", data[12:20])
                            else:
                                timescale, duration = struct.unpack(">IQ", data[20:32])
                            if timescale == 0:
                                return None
                            sec = duration / timescale
                            return sec if sec > 0 else None
                        if s < 8:
                            break
                        sub += s
                    return None
                pos += size
    except OSError:
        return None


def format_duration(sec: float) -> str:
    total = round(sec)
    hours, rem = divmod(total, 3600)
    minutes, seconds = divmod(rem, 60)
    if hours:
        return f"{hours}:{minutes:02d}:{seconds:02d}"
    return f"{minutes:02d}:{seconds:02d}"


def episode_number(stem: str) -> int | None:
    m = re.search(r"\d+", stem)
    return int(m.group()) if m else None


def collect_episodes(series_dir: Path) -> list[tuple[int | None, str, Path]]:
    """返回 (集号, 显示用集数, 文件路径)，按集号升序。"""
    eps: list[tuple[int | None, str, Path]] = []
    for p in series_dir.glob("*.mp4"):
        num = episode_number(p.stem)
        eps.append((num, str(num) if num is not None else p.stem, p))
    eps.sort(key=lambda e: (e[0] is None, e[0] if e[0] is not None else 0, e[1]))
    return eps


def style_sheet(ws, data_end_row: int) -> None:
    header_font = Font(bold=True)
    header_fill = PatternFill("solid", fgColor="DDEBF7")
    for idx, title in enumerate(HEADERS, start=1):
        cell = ws.cell(row=1, column=idx, value=title)
        cell.font = header_font
        cell.fill = header_fill
        cell.alignment = Alignment(horizontal="center", vertical="center")
        ws.column_dimensions[get_column_letter(idx)].width = COLUMN_WIDTHS[idx - 1]
    ws.freeze_panes = "A2"
    # 筛选只覆盖明细行, 不含总计行
    ws.auto_filter.ref = f"A1:{get_column_letter(len(HEADERS))}{data_end_row}"
    # 总计行加粗
    for cell in ws[ws.max_row]:
        cell.font = header_font


def main() -> int:
    parser = argparse.ArgumentParser(description="生成剧集上传清单 xlsx")
    parser.add_argument(
        "--series",
        action="append",
        required=True,
        help="剧名，可重复或用逗号分隔，如 --series '师尊带我炸修真,梨落忘川雪'",
    )
    parser.add_argument("--name", required=True, help="姓名，如 安安")
    parser.add_argument("--root", default=str(DEFAULT_ROOT), help="剧集根目录 (默认: out)")
    parser.add_argument("--out", default=None, help="输出 xlsx 路径 (默认: out/上传清单_<姓名>.xlsx)")
    args = parser.parse_args()

    series_list: list[str] = []
    for raw in args.series:
        for item in raw.split(","):
            item = item.strip()
            if item and item not in series_list:
                series_list.append(item)

    root = Path(args.root).resolve()
    if not root.is_dir():
        print(f"剧集根目录不存在: {root}", file=sys.stderr)
        return 1

    wb = Workbook()
    ws = wb.active
    ws.title = "上传清单"

    row = 2
    total = 0
    sum_eps = 0
    sum_sec = 0.0
    missing: list[str] = []
    for series in series_list:
        series_dir = root / series
        if not series_dir.is_dir():
            missing.append(series)
            print(f"✗ 剧名目录不存在: {series_dir}", file=sys.stderr)
            continue
        episodes = collect_episodes(series_dir)
        if not episodes:
            print(f"✗ {series}: 没有 mp4 文件", file=sys.stderr)
            continue
        total_sec = 0.0
        failed = 0
        for _, _, path in episodes:
            sec = mp4_duration(path)
            if sec is None:
                print(f"  ! {series}/{path.name}: 读取时长失败", file=sys.stderr)
                failed += 1
                continue
            total_sec += sec
        ws.cell(row=row, column=1, value=series)
        ws.cell(row=row, column=2, value=len(episodes))
        ws.cell(row=row, column=3, value=args.name)
        ws.cell(row=row, column=4, value=format_duration(total_sec) if total_sec else "")
        ws.cell(row=row, column=5, value="")
        row += 1
        total += 1
        sum_eps += len(episodes)
        sum_sec += total_sec
        note = f", {failed} 集时长缺失" if failed else ""
        print(f"✓ {series}: {len(episodes)} 集, 总时长 {format_duration(total_sec)}{note}")

    if total == 0:
        print("没有任何剧集可写入，未生成文件", file=sys.stderr)
        return 1

    data_end_row = row - 1
    # 总计行: 集数与时长求和, 姓名/链接留空; 时长为纯分钟数(十进制小数, 不进位到小时)
    ws.cell(row=row, column=1, value="总计")
    ws.cell(row=row, column=2, value=sum_eps)
    ws.cell(row=row, column=3, value="")
    ws.cell(row=row, column=4, value=round(sum_sec / 60, 2) if sum_sec else "")
    ws.cell(row=row, column=5, value="")

    style_sheet(ws, data_end_row)

    out_path = Path(args.out) if args.out else root / f"上传清单_{args.name}.xlsx"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    wb.save(out_path)
    print(
        f"\n输出: {out_path} ({total} 部剧, {sum_eps} 集, "
        f"总时长 {sum_sec / 60:.2f} 分钟)"
    )
    if missing:
        print(f"缺失剧名: {', '.join(missing)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
