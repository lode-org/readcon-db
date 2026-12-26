# readcon-db documentation map

## User-facing sources (author in Org)

| Topic | Org source | Published |
|----|----|----|
| Dual tier / RCSO | [cooked-soa.org](cooked-soa.md) | Sphinx `architecture.md` + `api_*.md` summaries; this map |
| Install / overview | Org under `docs/orgmode/` (tutorial, howto, explanation, reference) | `docs/export.el` then `sphinx-build` |
| CPC companion / freeze | [paper/cpc/readme.org](../../paper/cpc/readme.md) | Sphinx `cpc.md`; TeX from `gen_fair_table.py` |
| Marketing site | `website/index.html` | static |
| Logo | `assets/logo/` |  |

## Tier rules (do not contradict in Sphinx)

1.  `frames` CON text is authoritative for hash, dedup, join/split, `reindex`.
2.  `frames_soa` RCSO is opt-in POD numerics only — non-authoritative, not a full CON stand-in.
3.  Numeric getters prefer valid cooked (no CON parse on hit); corrupt/missing → parse CON.
4.  CPU DLPack / in-process SoA are not LMDB payloads.

## Engineer notes

`docs/orgmode/explanation/design.org` expands Heed rationale and index tables; it must stay consistent with `cooked-soa.org` on authority.
