---
name: site-reference
description: Turn a public website into a DESIGN-S visual direction — extract its palette, type, spacing, section order and imagery, then rebuild the system with variables, text styles and a frame. Use for "make it like this site", "look at this URL", "сними палитру и шрифты", "extract the design system".
---

# Skill: Site reference

A site is a reference, not a file to clone. Take its system — proportions, palette, type scale,
section order — and make something original with the user's content. Never copy its copy, logo,
trademark or unlicensed images.

## Two modes: reference or full copy

- **Reference** (the default): take the system and make something new with the user's content.
- **Full copy**: only when the user says the site is theirs and explicitly asks for a copy or to
  transfer the page into the canvas. Then use `site_copy` — it lays the rendered page down
  mechanically instead of redrawing it by eye. Say what became editable text/shapes and what stayed
  a pixel clip. Never run it on a site the user has not said they own.

The rest of this skill is the reference workflow.

## Get the page

1. Turn on the tools for this run: `enable_tools` with `["browser", "net"]`.
2. `browser` with `action: "extract"` and the public URL. Read the screenshot, then the extracted
   `variables`, `fonts` and `images`. Never open a private, authenticated or local address.
3. If Chrome is unavailable or the page blocks a headless render, use `webfetch` for the text and
   say plainly that you could not see the layout. Do not invent a screenshot.

## Decide what is worth taking

Write a short table before building. Keep it to decisions, not a dump:

```
Palette:   surface / surface-2 / ink / muted / accent     (5-7 colours, hex or OKLCH)
Type:      display face + text face, display/body sizes, weights
Spacing:   4/8 base, section gap, content width
Shape:     radii, border weight, elevation rule
Structure: the section order and what leads in each one
```

- Prefer the page's **relationships** over its exact hex values: contrast, scale ratios, density.
- Use fonts the app reports as available with `run_command text.fonts`. If the reference face is not
  installed, pick the closest available family and say what changed.
- Take the palette into **variables**, not per-layer colours: `variable.create` for surface, ink,
  muted, accent and their hover/focus steps; `style.create` for display/title/body/caption.
- One accent, one leading element per section. If the site breaks the house defaults, break them on
  purpose, not by accident.

## Rebuild in the canvas

1. Create a frame for the breakpoint you need: 1440x900 desktop, 390x844 phone. Give it a surface
   fill from the palette.
2. Follow the reference's **section order**, not its content: header, hero, proof, feature,
   detail, closing action, footer — whatever the page actually uses.
3. Build with layers, auto layout containers and an 8 px rhythm. Display type is at least 2.5x body.
4. Write original copy in the user's language. No lorem ipsum, no borrowed headlines.
5. Download an image only when it is needed and the user approved it: `asset_download` with
   `confirm: true`. If the image is the site's brand asset, do not take it; use a shape, gradient or
   the user's own file instead.
6. Name the layers after the section they belong to ("Hero / headline", "Proof / logos").

## Verify

- Take a `screenshot` of the frame and look at it. Compare against the reference's density, scale
  and contrast, not its pixels.
- Run `design_audit`; fix unambiguous findings with `design_fix`.
- Say what you took from the reference (palette, type ratio, section order) and what you changed.
  "Not verified" is better than claiming a pass you did not see.

## Refuse

- Login walls, private dashboards, localhost and intranet pages.
- Copying a competitor's copy, logo, illustrations, photography or fonts without a licence.
- Rebuilding an existing brand's page one-to-one when the user asked for "the same".
