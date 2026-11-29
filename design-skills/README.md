# Design skills

The agent's built-in design knowledge: **87 skills: 86 from nine permissive open-source collections and one original skill**,
vendored here so they work offline and cannot change under us.

Read [`SOURCES.md`](SOURCES.md) for the repositories, commits and licences, and
[`index.toml`](index.toml) for the routing table the agent uses.

## Layout

```
design-skills/
  SOURCES.md              sources, commits, licences
  index.toml              routing: id, group, core, manual_only, description
  <source>/LICENSE        the upstream licence, one copy per source
  <source>/<skill>/
    SKILL.md              the skill itself (frontmatter + body)
    PROVENANCE.md         upstream path, commit, licence, list of files copied
    reference/…           extra pages some skills carry
```

## What is and is not copied

**Markdown only.** `SKILL.md`, its `reference/` pages, and the source's `LICENSE`. No scripts, no
binaries, no fonts, no images, no PDFs, no generated data — those stay upstream at the recorded
commit.

This matters for two reasons. First, size: `anthropics/skills → canvas-design` alone is 5.5 MB of
fonts, and the fonts belong in `craft-fonts`, not here. Second, safety: a vendored script is code
the agent could be talked into running; a vendored page is text it reads.

Where a skill's prose points at a file that was not copied, the advice still reads as advice.
`PROVENANCE.md` in each folder lists exactly what was taken.

## Status: verbatim, then adapted

Every skill is currently **verbatim**: the upstream text, unedited. The frontmatter still says
things like `license: Complete terms in LICENSE.txt` and `disable-model-invocation: true` — we keep
those because they are true of the copy.

A later pass (spec R3, section 8) rewrites web-only specifics into rules this app can execute:
`gap-4` becomes "16px grid step", `clamp()` becomes "a scale between the mobile and desktop size",
`npx` recipes are dropped. That pass edits each `SKILL.md` and sets `Status: adapted` in its
`PROVENANCE.md`. Until then, the agent is told in its prompt that some skills speak in web terms
and that its tools are the ones in the catalog, not CSS.

## How a skill is chosen

`index.toml` is the routing table; `tools/gen-skill-index.py` regenerates it from the frontmatter.
Three tiers (spec R29):

1. **Core (24)** — one line each in the prompt's always-visible index, ~3k characters total. The
   agent sees these names on every turn.
2. **Reachable (62)** — not in the prompt; found with `skill_search` and read with `skill_read`.
3. **Manual only (17)** — upstream marks them `disable-model-invocation: true`. The agent never
   loads them on its own, even if a trigger matches; only an explicit request does.

## Adding a skill

1. Take it from a permissive source (MIT, Apache-2.0, public domain). No licence means no.
2. Copy markdown only, keep the upstream `LICENSE` next to it.
3. Write `PROVENANCE.md` with URL, path, commit, licence and the file list.
4. Run `python3 tools/gen-skill-index.py` to add it to `index.toml`.
5. `cargo xtask assets` must pass: a file under `design-skills/` needs a `PROVENANCE.md` in its
   folder or an ancestor.

## What is deliberately absent

- **Brand identities.** `VoltAgent/awesome-design-md` (87 "interpretations" of Stripe, Apple, BMW)
  and `plugin87`'s 31 MB `design-systems/` library are not vendored: MIT on a repository does not
  grant rights to another company's identity, fonts or trademarks.
- **Unlicensed collections.** `tommyjepsen/awesome-ux-skills` and `bendc/frontend-guidelines` have
  no licence file at all.
- **Anthropic's `brand-guidelines`.** It is Apache-2.0 text describing Anthropic's own palette and
  type — useless here and a trademark in the bundle.
