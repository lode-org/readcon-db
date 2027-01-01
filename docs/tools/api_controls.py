"""Give Rust API readers the same controls as the Sphinx manual."""

import os
import re
import sys
import xml.etree.ElementTree as ET
from html import escape, unescape
from pathlib import Path
from urllib.parse import quote

from jinja2 import Environment, FileSystemLoader, StrictUndefined
from meerkat.sphinx_discoverability import antics_head_tags, snapper_head_tags

PARTIALS = Path(__file__).resolve().parents[1] / "source" / "_templates" / "partials"
REDIRECT = re.compile(r"""<meta\b[^>]*http-equiv=["']?refresh\b""", re.I)
ANTICS_TOKEN = "88458903362b447b9d15f3efba48d0f9"


BASE = "https://lode-org.github.io/readcon-db/"
PREVIEW = BASE + "_static/preview.png"


def api_head(html: str, url: str) -> str:
    """Keep the Rust item description and give it a stable address and preview."""
    heading = re.search(r"<title>(.*?)</title>", html, re.S)
    if not heading:
        raise ValueError(f"missing title at {url}")
    title = unescape(heading[1]).strip()
    meta = re.search(r'<meta name="description" content="(.*?)"', html, re.S)
    text = unescape(meta[1]) if meta else f"{title} in the readcon-db Rust reference."
    tags = [f'<link rel="canonical" href="{escape(url)}">']
    if not meta:
        tags.append(f'<meta name="description" content="{escape(text)}">')
    for field, value in {
        "og:title": title,
        "og:description": text,
        "og:url": url,
        "og:image": PREVIEW,
        "og:type": "article",
        "og:image:width": "1200",
        "og:image:height": "630",
        "og:image:alt": "Searching collections of atomic structures with readcon-db",
        "twitter:card": "summary_large_image",
        "twitter:title": title,
        "twitter:description": text,
        "twitter:image": PREVIEW,
        "twitter:image:alt": "Searching collections of atomic structures with readcon-db",
    }.items():
        attr = "name" if field.startswith("twitter:") else "property"
        tags.append(f'<meta {attr}="{field}" content="{escape(value)}">')
    return "\n".join(tags)


def include_api(path: Path, urls: list[str]) -> None:
    """Add the public Rust reference to the Sphinx sitemap."""
    ns = "http://www.sitemaps.org/schemas/sitemap/0.9"
    ET.register_namespace("", ns)
    tree = ET.parse(path)
    root = tree.getroot()
    existing = {node.text for node in root.findall(f".//{{{ns}}}loc")}
    for url in sorted(set(urls) - existing):
        item = ET.SubElement(root, f"{{{ns}}}url")
        ET.SubElement(item, f"{{{ns}}}loc").text = url
    tree.write(path, encoding="utf-8", xml_declaration=True)


def publish(api: Path) -> None:
    templates = Environment(
        loader=FileSystemLoader(PARTIALS), autoescape=True, undefined=StrictUndefined
    )
    extra_head_tmpl = templates.get_template("extra-head.html")
    scripts = antics_head_tags(token=ANTICS_TOKEN) + snapper_head_tags(engine="wasm")
    footer = templates.get_template("reader-controls.html")
    urls = []
    for page in sorted(api.rglob("*.html")):
        html = page.read_text(encoding="utf-8")
        if REDIRECT.search(html):
            continue
        if html.count("</head>") != 1 or html.count("</body>") != 1:
            raise ValueError(f"unexpected API page structure in {page}")
        if 'class="meerkat-services"' in html:
            raise ValueError(f"duplicate reader controls in {page}")

        def pathto(asset: str, resource: int, folder: Path = page.parent) -> str:
            target = api.parent / asset
            if not resource or not target.is_file():
                raise ValueError(f"missing Sphinx asset {asset}")
            return quote(Path(os.path.relpath(target, folder)).as_posix())

        extra_head = extra_head_tmpl.render(pathto=pathto)
        style = f'<link rel="stylesheet" href="{pathto("_static/meerkat-services.css", 1)}">\n'
        path = page.relative_to(api.parent).as_posix()
        if page.name == "index.html":
            path = path.removesuffix("index.html")
        url = BASE + quote(path)
        head = extra_head + scripts + style + api_head(html, url)
        controls = footer.render(pathto=pathto)
        end = "</main>" if "</main>" in html else "</body>"
        html = html.replace("</head>", head + "</head>", 1)
        html = html.replace(end, "<footer>" + controls + "</footer>" + end, 1)
        page.write_text(html, encoding="utf-8")
        urls.append(url)
    if not urls:
        raise ValueError(f"no API pages found under {api}")
    include_api(api.parent / "sitemap.xml", urls)
    print(f"Added reader controls to {len(urls)} API pages")


if __name__ == "__main__":
    publish(Path(sys.argv[1]).resolve())
