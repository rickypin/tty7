#!/usr/bin/env bash
#
# Check the Mintlify docs under docs/ without needing a toolchain:
#   - docs/docs.json parses, its navigation pages exist, and no page is listed twice;
#   - redirect destinations point at a real page;
#   - referenced logo/favicon assets exist;
#   - local Markdown/MDX links, images and JSX asset attributes resolve.
#
# External URLs are not fetched. Run this for docs changes; CI runs it as the
# `docs` job. Exit 0 = clean, 1 = broken references, 2 = unreadable input.

set -euo pipefail
cd "$(dirname "$0")/.."

command -v python3 >/dev/null || { echo "doc-lint: python3 is required" >&2; exit 2; }

python3 - <<'PY'
import json
import re
import sys
from pathlib import Path

root = Path("docs")
if not root.is_dir():
    print("doc-lint: docs/ is missing", file=sys.stderr)
    sys.exit(2)

try:
    config = json.loads((root / "docs.json").read_text())
except Exception as e:
    print(f"doc-lint: docs/docs.json: {e}", file=sys.stderr)
    sys.exit(1)

errors = []
pages = []

def walk_pages(value):
    if isinstance(value, dict):
        for key, child in value.items():
            if key == "pages" and isinstance(child, list):
                for entry in child:
                    if isinstance(entry, str):
                        pages.append(entry)
                    else:
                        walk_pages(entry)
            else:
                walk_pages(child)
    elif isinstance(value, list):
        for child in value:
            walk_pages(child)

walk_pages(config.get("navigation", {}))

def page_file(page):
    """Resolve a Mintlify page path (no extension, no leading slash)."""
    p = page.strip()
    if p.startswith("/"):
        p = p[1:]
    for suffix in (".mdx", ".md"):
        cand = root / (p + suffix)
        if cand.is_file():
            return cand
    cand = root / p
    return cand if cand.is_file() else None

if not pages:
    errors.append("docs/docs.json: navigation lists no pages")

seen = {}
for page in pages:
    if page.startswith(("http://", "https://")):
        continue
    if page in seen:
        errors.append(f"docs/docs.json: page {page!r} is listed twice ({seen[page]} and navigation)")
        continue
    seen[page] = "navigation"
    if page_file(page) is None:
        errors.append(f"docs/docs.json: navigation page {page!r} has no docs/{page.lstrip('/')}.mdx")

for redirect in config.get("redirects", []) or []:
    if not isinstance(redirect, dict):
        continue
    dest = redirect.get("destination")
    if isinstance(dest, str) and dest.startswith("/"):
        if page_file(dest) is None:
            errors.append(f"docs/docs.json: redirect {redirect.get('source')!r} -> {dest!r} has no page")

# Images and logos declared in docs.json (paths relative to docs/).
def check_asset(where, value):
    if not isinstance(value, str) or not value.startswith("/") or value.startswith("//"):
        return
    path = root / value.lstrip("/").split("#", 1)[0].split("?", 1)[0]
    if value.split("#", 1)[0].split("?", 1)[0].endswith("/"):
        return
    if not path.exists():
        errors.append(f"docs/docs.json: {where} {value!r} does not exist")

check_asset("favicon", config.get("favicon"))
for mode, logo in (config.get("logo") or {}).items():
    if mode in ("light", "dark"):
        check_asset(f"logo.{mode}", logo)

# Validate local links in Markdown/MDX and static asset attributes in JSX.
md_files = sorted(p for p in root.rglob("*") if p.is_file() and p.suffix in (".md", ".mdx"))
link_re = re.compile(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
asset_attr_re = re.compile(r'\b(?:src|poster)\s*=\s*"([^"]+)"')
asset_ext = (".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg", ".mp4", ".webm")

def resolve_local(source, target):
    target = target.split()[0].strip("<>")
    if not target or target.startswith(("#", "http://", "https://", "mailto:", "tel:", "data:")):
        return None
    raw = target.split("#", 1)[0].split("?", 1)[0]
    if not raw:
        return None
    if raw.startswith("/"):
        base = root
        raw = raw.lstrip("/")
    else:
        base = source.parent
    cand = base / raw
    candidates = [cand]
    if cand.suffix == "":
        candidates += [cand.with_suffix(".mdx"), cand.with_suffix(".md")]
    return target, candidates

link_count = 0
for source in md_files:
    text = source.read_text(errors="replace")
    for m in link_re.finditer(text):
        target = m.group(1)
        resolved = resolve_local(source, target)
        if resolved is None:
            continue
        link_count += 1
        original, candidates = resolved
        if not any(c.is_file() for c in candidates):
            errors.append(f"{source}: link {original!r} does not resolve")
    for m in asset_attr_re.finditer(text):
        target = m.group(1)
        if not target.startswith("/") or target.startswith("//") or not target.split("?", 1)[0].lower().endswith(asset_ext):
            continue
        link_count += 1
        path = root / target.lstrip("/").split("#", 1)[0].split("?", 1)[0]
        if not path.is_file():
            errors.append(f"{source}: asset {target!r} does not exist")

# A navigation page has to be valid MDX with frontmatter if it is an MDX page.
for page in pages:
    f = page_file(page)
    if f is None or f.suffix != ".mdx":
        continue
    first = f.read_text(errors="replace").splitlines()[:1]
    if first != ["---"]:
        errors.append(f"{f}: navigation .mdx page must start with YAML frontmatter")

if errors:
    for e in errors:
        print(f"doc-lint: {e}", file=sys.stderr)
    print(f"doc-lint: {len(errors)} problem(s)", file=sys.stderr)
    sys.exit(1)

print(f"doc-lint: ok ({len(pages)} navigation pages, {link_count} local links/assets, {len(md_files)} markdown files)")
PY
