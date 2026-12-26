import sys
from pathlib import Path

import meerkat
from meerkat.sphinx_discoverability import ecosystem_nav_links

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from crate_version import crate_version

project = "readcon-db"
copyright = "2026, LODE developers"
author = "LODE developers"
release = crate_version()
version = release

autodoc_default_options = {
    "members": True,
    "undoc-members": True,
}
autodoc_typehints = "description"

extensions = [
    "sphinx.ext.autodoc",
    "sphinx.ext.napoleon",
    "sphinx.ext.intersphinx",
    "sphinx_copybutton",
    "sphinx_design",
    "sphinx_sitemap",
    "meerkat.sphinx_discoverability",
]

templates_path = ["_templates"]
exclude_patterns = []

source_suffix = {".rst": "restructuredtext"}
master_doc = "index"

_MEERKAT_STATIC = str(
    Path(meerkat.__file__).resolve().parent / "sphinx_site" / "static"
)

html_theme = "shibuya"
html_static_path = ["_static", _MEERKAT_STATIC]
html_favicon = "_static/favicon.svg"
html_title = "readcon-db documentation"
html_baseurl = "https://lode-org.github.io/readcon-db/"
sitemap_url_scheme = "{link}"
html_extra_path = ["llms.txt", "llms-full.txt", "robots.txt"]

meerkat_antics_token = "88458903362b447b9d15f3efba48d0f9"
meerkat_snapper_enable = True
meerkat_snapper_engine = "wasm"

html_context = {
    "source_type": "github",
    "source_user": "lode-org",
    "source_repo": "readcon-db",
    "source_version": "main",
    "source_docs_path": "/docs/orgmode/",
}

html_sidebars = {
    "**": [
        "sidebars/localtoc.html",
        "sidebars/repo-stats.html",
        "sidebars/edit-this-page.html",
    ],
}

html_theme_options = {
    "github_url": "https://github.com/lode-org/readcon-db",
    "accent_color": "teal",
    "dark_code": True,
    "globaltoc_expand_depth": 1,
    "light_logo": "_static/logo-nav-light.svg",
    "dark_logo": "_static/logo-nav-dark.svg",
    "nav_links": [
        {"title": "Start", "url": "tutorials/getting-started"},
        {
            "title": "Learn",
            "children": [
                {
                    "title": "Tutorial: first corpus",
                    "url": "tutorials/tutorial",
                    "summary": "Open, ingest a fixture, select, hash",
                },
                {
                    "title": "How-to by language",
                    "url": "howto/howto",
                    "summary": "Rust, Python, C, Fortran recipes",
                },
                {
                    "title": "Streaming append",
                    "url": "howto/streaming",
                    "summary": "64-frame commits, StoredFrame, compressed CON",
                },
                {
                    "title": "Migrating to 0.2.1",
                    "url": "howto/migration",
                    "summary": "get_frame and append commits",
                },
                {
                    "title": "Campaign ops",
                    "url": "howto/campaign",
                    "summary": "Shards, drain, join, compact",
                },
            ],
        },
        ecosystem_nav_links(exclude={"https://lode-org.github.io/readcon-db/"}),
        {"title": "Architecture", "url": "explanation/architecture"},
    ],
}

copybutton_prompt_text = r">>> |\.\.\. |\$ |In \[\d*\]: | {2,5}\.\.\.: | {5,8}: "
copybutton_prompt_is_regexp = True
copybutton_exclude = ".linenos, .gp, .go"
copybutton_line_continuation_character = "\\"
copybutton_here_doc_delimiter = "EOF"

intersphinx_mapping = {
    "python": ("https://docs.python.org/3", None),
    "readcon-core": ("https://lode-org.github.io/readcon-core/", None),
}
intersphinx_timeout = 5


def _edit_org_source(app, pagename, templatename, context, doctree):
    # The rst under docs/source is generated and untracked; edits belong in the Org file.
    if context.get("page_source_suffix"):
        context["page_source_suffix"] = ".org"


def _manual_preview(app, pagename, templatename, context, doctree):
    """Give generated reference pages and the manual a shared preview."""
    import html
    import re

    from docutils import nodes

    meta = dict(context.get("meta") or {})
    if not meta.get("cover") and not meta.get("image"):
        meta["cover"] = html_baseurl + "_static/preview.png"
    if pagename == "index":
        meta["description"] = "Store CON and convel frames in a memory-mapped database. Select structures by their properties and recover the original frames."
    elif not meta.get("description"):
        title = context.get("title") or pagename.rsplit("/", 1)[-1]
        title = html.unescape(re.sub("<[^>]*>", "", title))
        meta["description"] = f"{title} in the {project} manual."
        if doctree is not None:
            for para in doctree.findall(nodes.paragraph):
                text = " ".join(para.astext().split())
                if len(text) >= 45:
                    if len(text) > 160:
                        text = text[:157].rsplit(" ", 1)[0] + "..."
                    meta["description"] = text
                    break
    context["meta"] = meta


def setup(app):
    app.connect("html-page-context", _manual_preview, priority=620)
    app.add_css_file("meerkat-services.css")
    app.add_css_file("custom.css")
    app.connect("html-page-context", _edit_org_source)
