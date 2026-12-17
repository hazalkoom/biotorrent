#!/usr/bin/env python3
"""Zero-dependency Markdown-to-PDF study-guide generator (PDF 1.4, Type1 fonts).

Usage:
    python3 scripts/make-guide-pdf.py <input.md|-> <output.pdf> [--title "..."] [--subtitle "..."]
"""
from __future__ import annotations

import argparse
import re
import sys
import textwrap
from dataclasses import dataclass
from pathlib import Path

PAGE_W = 612.0  # US Letter width (pt)
PAGE_H = 792.0  # US Letter height (pt)
MARGIN_X = 54.0
TOP_Y = 738.0
BOTTOM_Y = 58.0
CONTENT_W = PAGE_W - 2.0 * MARGIN_X

# Approximate character widths in points at 1pt font size for Type1 Helvetica/Courier.
HELV_CHAR_RATIO = 0.50
COURIER_CHAR_RATIO = 0.60

REPLACEMENTS = {
    "—": "--",
    "–": "-",
    "→": "->",
    "←": "<-",
    "↔": "<->",
    "“": '"',
    "”": '"',
    "‘": "'",
    "’": "'",
    "•": "*",
    "≈": "~=",
    "…": "...",
    "×": "x",
    "✓": "[ok]",
    "✗": "[x]",
    "\u00a0": " ",
}


def to_ascii(text: str) -> str:
    for src, dst in REPLACEMENTS.items():
        text = text.replace(src, dst)
    return text.encode("ascii", errors="replace").decode("ascii")


def pdf_escape(text: str) -> str:
    ascii_text = to_ascii(text)
    return (
        ascii_text.replace("\\", "\\\\")
        .replace("(", "\\(")
        .replace(")", "\\)")
    )


def strip_inline_md(text: str) -> str:
    # Keep readable text without raw markdown markers in paragraphs.
    text = re.sub(r"`([^`]+)`", r"\1", text)
    text = re.sub(r"\*\*([^*]+)\*\*", r"\1", text)
    text = re.sub(r"\*([^*]+)\*", r"\1", text)
    return text


@dataclass
class Block:
    kind: str  # "h1" | "h2" | "h3" | "p" | "bullet" | "code" | "spacer"
    text: str


def parse_markdown(md_text: str) -> list[Block]:
    blocks: list[Block] = []
    lines = md_text.splitlines()
    i = 0
    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()

        if stripped.startswith("```"):
            i += 1
            code_lines: list[str] = []
            while i < len(lines) and not lines[i].strip().startswith("```"):
                code_lines.append(lines[i])
                i += 1
            i += 1  # skip closing ```
            blocks.append(Block("code", "\n".join(code_lines)))
            continue

        if not stripped:
            if blocks and blocks[-1].kind != "spacer":
                blocks.append(Block("spacer", ""))
            i += 1
            continue

        if stripped.startswith("### "):
            blocks.append(Block("h3", strip_inline_md(stripped[4:].strip())))
            i += 1
            continue
        if stripped.startswith("## "):
            blocks.append(Block("h2", strip_inline_md(stripped[3:].strip())))
            i += 1
            continue
        if stripped.startswith("# "):
            blocks.append(Block("h1", strip_inline_md(stripped[2:].strip())))
            i += 1
            continue

        if stripped.startswith(("- ", "* ")):
            item_parts = [strip_inline_md(stripped[2:].strip())]
            i += 1
            while (
                i < len(lines)
                and lines[i].strip()
                and not lines[i].lstrip().startswith(("- ", "* ", "#", "```"))
            ):
                item_parts.append(strip_inline_md(lines[i].strip()))
                i += 1
            blocks.append(Block("bullet", " ".join(item_parts)))
            continue

        para_parts = [strip_inline_md(stripped)]
        i += 1
        while (
            i < len(lines)
            and lines[i].strip()
            and not lines[i].lstrip().startswith(("#", "- ", "* ", "```"))
        ):
            para_parts.append(strip_inline_md(lines[i].strip()))
            i += 1
        blocks.append(Block("p", " ".join(para_parts)))

    return blocks


class PdfCanvas:
    def __init__(self, title: str, subtitle: str) -> None:
        self.title = to_ascii(title)
        self.subtitle = to_ascii(subtitle)
        self.pages: list[list[str]] = []
        self.ops: list[str] = []
        self.y = TOP_Y
        self._start_first_page()

    def _start_first_page(self) -> None:
        self.ops = []
        # Title banner on page 1
        banner_h = 68.0
        banner_y = PAGE_H - 42.0 - banner_h
        self.ops.append("0.11 0.22 0.38 rg")
        self.ops.append(f"{MARGIN_X:.1f} {banner_y:.1f} {CONTENT_W:.1f} {banner_h:.1f} re f")
        self.ops.append("1.0 1.0 1.0 rg")
        self.ops.append(f"BT /F2 17 Tf {MARGIN_X + 14:.1f} {banner_y + 40:.1f} Td ({pdf_escape(self.title)}) Tj ET")
        if self.subtitle:
            self.ops.append("0.84 0.90 0.98 rg")
            self.ops.append(
                f"BT /F1 10 Tf {MARGIN_X + 14:.1f} {banner_y + 18:.1f} Td ({pdf_escape(self.subtitle)}) Tj ET"
            )
        self.ops.append("0.12 0.14 0.18 rg")
        self.y = banner_y - 22.0

    def _new_page(self) -> None:
        self.pages.append(self.ops)
        self.ops = []
        # Running header on pages 2+
        self.ops.append("0.45 0.48 0.54 rg")
        self.ops.append(
            f"BT /F1 8.5 Tf {MARGIN_X:.1f} {PAGE_H - 34:.1f} Td ({pdf_escape(self.title)}) Tj ET"
        )
        self.ops.append("0.82 0.85 0.90 RG 0.6 w")
        self.ops.append(
            f"{MARGIN_X:.1f} {PAGE_H - 40:.1f} m {PAGE_W - MARGIN_X:.1f} {PAGE_H - 40:.1f} l S"
        )
        self.ops.append("0.12 0.14 0.18 rg")
        self.y = TOP_Y

    def _ensure_space(self, needed: float) -> None:
        if self.y - needed < BOTTOM_Y:
            self._new_page()

    def _draw_text_line(self, font: str, size: float, x: float, y: float, text: str, color: str = "0.12 0.14 0.18") -> None:
        self.ops.append(f"{color} rg")
        self.ops.append(f"BT /{font} {size:.1f} Tf {x:.1f} {y:.1f} Td ({pdf_escape(text)}) Tj ET")

    def add_heading(self, level: int, text: str) -> None:
        size = {1: 15.0, 2: 12.5, 3: 10.8}[level]
        leading = size * 1.35
        max_chars = max(25, int(CONTENT_W / (size * HELV_CHAR_RATIO)))
        lines = textwrap.wrap(to_ascii(text), width=max_chars) or [""]
        space_before = {1: 14.0, 2: 11.0, 3: 7.0}[level]
        self._ensure_space(space_before + len(lines) * leading + 8.0)
        self.y -= space_before
        for line in lines:
            self._draw_text_line("F2", size, MARGIN_X, self.y, line, "0.10 0.20 0.36")
            self.y -= leading
        if level in (1, 2):
            self.ops.append("0.78 0.82 0.88 RG 0.75 w")
            self.ops.append(f"{MARGIN_X:.1f} {self.y + 4:.1f} m {PAGE_W - MARGIN_X:.1f} {self.y + 4:.1f} l S")
            self.y -= 5.0

    def add_paragraph(self, text: str) -> None:
        size = 10.0
        leading = 14.0
        max_chars = int(CONTENT_W / (size * HELV_CHAR_RATIO))
        lines = textwrap.wrap(to_ascii(text), width=max_chars) or [""]
        for line in lines:
            self._ensure_space(leading)
            self._draw_text_line("F1", size, MARGIN_X, self.y, line)
            self.y -= leading
        self.y -= 4.0

    def add_bullet(self, text: str) -> None:
        size = 10.0
        leading = 14.0
        indent = 14.0
        max_chars = int((CONTENT_W - indent) / (size * HELV_CHAR_RATIO))
        lines = textwrap.wrap(to_ascii(text), width=max_chars) or [""]
        for idx, line in enumerate(lines):
            self._ensure_space(leading)
            if idx == 0:
                self._draw_text_line("F2", size, MARGIN_X + 2.0, self.y, "*", "0.11 0.22 0.38")
            self._draw_text_line("F1", size, MARGIN_X + indent, self.y, line)
            self.y -= leading
        self.y -= 2.0

    def add_code_block(self, code: str) -> None:
        size = 8.5
        leading = 11.2
        pad_x = 8.0
        pad_y = 6.0
        max_chars = int((CONTENT_W - 2.0 * pad_x) / (size * COURIER_CHAR_RATIO))
        wrapped: list[str] = []
        for raw_line in code.splitlines() or [""]:
            clean = to_ascii(raw_line).replace("\t", "    ")
            if not clean:
                wrapped.append("")
            else:
                wrapped.extend(textwrap.wrap(clean, width=max_chars, replace_whitespace=False, drop_whitespace=False))

        # Split large code blocks cleanly across pages if needed
        idx = 0
        while idx < len(wrapped):
            avail_lines = max(1, int((self.y - BOTTOM_Y - 2.0 * pad_y) / leading))
            if avail_lines < 3 and len(wrapped) - idx >= 3:
                self._new_page()
                avail_lines = max(1, int((self.y - BOTTOM_Y - 2.0 * pad_y) / leading))
            chunk = wrapped[idx : idx + avail_lines]
            box_h = len(chunk) * leading + 2.0 * pad_y
            box_y = self.y - box_h + 4.0
            self.ops.append("0.95 0.96 0.98 rg")
            self.ops.append(f"{MARGIN_X:.1f} {box_y:.1f} {CONTENT_W:.1f} {box_h:.1f} re f")
            self.ops.append("0.84 0.87 0.91 RG 0.6 w")
            self.ops.append(f"{MARGIN_X:.1f} {box_y:.1f} {CONTENT_W:.1f} {box_h:.1f} re S")
            cur_y = self.y - pad_y - 3.0
            for line in chunk:
                self._draw_text_line("F3", size, MARGIN_X + pad_x, cur_y, line, "0.14 0.16 0.22")
                cur_y -= leading
            self.y = box_y - 8.0
            idx += len(chunk)
            if idx < len(wrapped):
                self._new_page()

    def add_spacer(self) -> None:
        self.y = max(BOTTOM_Y, self.y - 4.0)

    def build_pdf_bytes(self) -> bytes:
        all_pages = [*self.pages, self.ops]
        total = len(all_pages)
        for idx, page_ops in enumerate(all_pages, start=1):
            footer = f"Rustorrent Study Guide  |  Page {idx} of {total}"
            page_ops.append("0.45 0.48 0.54 rg")
            page_ops.append(
                f"BT /F1 8.5 Tf {MARGIN_X:.1f} 32.0 Td ({pdf_escape(footer)}) Tj ET"
            )

        objects: list[bytes] = []

        def add_obj(body: str | bytes) -> int:
            raw = body.encode("latin-1") if isinstance(body, str) else body
            objects.append(raw)
            return len(objects)

        f1 = add_obj("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
        f2 = add_obj("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>")
        f3 = add_obj("<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>")
        pages_id = add_obj("<< /Type /Pages /Kids [] /Count 0 >>")

        page_ids: list[int] = []
        for page_ops in all_pages:
            stream_data = "\n".join(page_ops).encode("latin-1")
            content_id = add_obj(
                f"<< /Length {len(stream_data)} >>\nstream\n".encode("latin-1")
                + stream_data
                + b"\nendstream"
            )
            page_id = add_obj(
                f"<< /Type /Page /Parent {pages_id} 0 R "
                f"/MediaBox [0 0 {PAGE_W:.0f} {PAGE_H:.0f}] "
                f"/Resources << /Font << /F1 {f1} 0 R /F2 {f2} 0 R /F3 {f3} 0 R >> >> "
                f"/Contents {content_id} 0 R >>"
            )
            page_ids.append(page_id)

        kids = " ".join(f"{pid} 0 R" for pid in page_ids)
        objects[pages_id - 1] = f"<< /Type /Pages /Kids [{kids}] /Count {len(page_ids)} >>".encode("latin-1")
        catalog_id = add_obj(f"<< /Type /Catalog /Pages {pages_id} 0 R >>")

        out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
        offsets: list[int] = [0]
        for idx, obj in enumerate(objects, start=1):
            offsets.append(len(out))
            out.extend(f"{idx} 0 obj\n".encode("latin-1"))
            out.extend(obj)
            out.extend(b"\nendobj\n")

        xref_pos = len(out)
        out.extend(f"xref\n0 {len(objects) + 1}\n".encode("latin-1"))
        out.extend(b"0000000000 65535 f \n")
        for off in offsets[1:]:
            out.extend(f"{off:010d} 00000 n \n".encode("latin-1"))
        out.extend(
            f"trailer\n<< /Size {len(objects) + 1} /Root {catalog_id} 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
                "latin-1"
            )
        )
        return bytes(out)


def resolve_safe_path(raw: str, allowed_roots: tuple[Path, ...]) -> Path:
    resolved = Path(raw).resolve()
    for root in allowed_roots:
        try:
            resolved.relative_to(root.resolve())
            return resolved
        except ValueError:
            continue
    raise ValueError(f"path escapes allowed directories: {resolved}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", help="Input markdown path or '-' for stdin")
    parser.add_argument("output", help="Output PDF path")
    parser.add_argument("--title", default="Rustorrent Study Guide", help="Document title")
    parser.add_argument("--subtitle", default="", help="Document subtitle")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parents[1]
    allowed_roots = (repo_root, Path("/tmp"))

    if args.input == "-":
        md_text = sys.stdin.read()
    else:
        in_path = resolve_safe_path(args.input, allowed_roots)
        md_text = in_path.read_text(encoding="utf-8")
    blocks = parse_markdown(md_text)

    canvas = PdfCanvas(args.title, args.subtitle)
    for block in blocks:
        if block.kind == "h1":
            canvas.add_heading(1, block.text)
        elif block.kind == "h2":
            canvas.add_heading(2, block.text)
        elif block.kind == "h3":
            canvas.add_heading(3, block.text)
        elif block.kind == "p":
            canvas.add_paragraph(block.text)
        elif block.kind == "bullet":
            canvas.add_bullet(block.text)
        elif block.kind == "code":
            canvas.add_code_block(block.text)
        elif block.kind == "spacer":
            canvas.add_spacer()

    out_path = resolve_safe_path(args.output, allowed_roots)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(canvas.build_pdf_bytes())
    print(f"Generated {out_path} ({out_path.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
