import sys
from pathlib import Path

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
]
try:
    import sphinx_sitemap  # noqa: F401

    extensions.append("sphinx_sitemap")
except ImportError:
    pass

templates_path = ["_templates"]
exclude_patterns = []

source_suffix = {".rst": "restructuredtext"}
master_doc = "index"

html_theme = "shibuya"
html_static_path = ["_static"]
html_favicon = "_static/favicon.svg"
html_title = "readcon-db documentation"
html_baseurl = "https://lode-org.github.io/readcon-db/"
sitemap_url_scheme = "{link}"
html_extra_path = ["robots.txt", "llms.txt", "llms-full.txt"]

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
        {
            "title": "Ecosystem",
            "children": [
                {
                    "title": "eOn",
                    "url": "https://eondocs.org",
                    "summary": "Long-timescale saddle search",
                },
                {
                    "title": "rgpot",
                    "url": "https://rgpot.rgoswami.me",
                    "summary": "Potential evaluation",
                },
                {
                    "title": "rgmin",
                    "url": "https://omnipotentrpc.github.io/rgmin",
                    "summary": "Geometry optimization",
                },
                {
                    "title": "rgsaddle",
                    "url": "https://omnipotentrpc.github.io/rgsaddle",
                    "summary": "Saddle searches",
                },
                {
                    "title": "cpmdc",
                    "url": "https://cpmdc.rgoswami.me",
                    "summary": "CPMD frontend",
                },
                {
                    "title": "rgpycrumbs",
                    "url": "https://rgpycrumbs.rgoswami.me",
                    "summary": "Python helpers",
                },
                {
                    "title": "minimage",
                    "url": "https://lode-org.github.io/minimage",
                    "summary": "Minimum-image distances",
                },
                {
                    "title": "linkcell",
                    "url": "https://docs.rs/linkcell",
                    "summary": "Cell lists",
                },
                {
                    "title": "readcon",
                    "url": "https://lode-org.github.io/readcon-core",
                    "summary": "CON interchange",
                },
                {
                    "title": "readcon-ops",
                    "url": "https://github.com/lode-org/readcon-ops",
                    "summary": "Campaign operations",
                },
            ],
        },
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


def setup(app):
    app.add_css_file("custom.css")
    app.connect("html-page-context", _edit_org_source)
