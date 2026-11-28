---
name: design-screen
description: 'Design or build a page, screen, landing page, website, app or UI from a request - the whole job, end to end. Use this for "design a landing page", "build a settings screen", "make me a website", "design the onboarding", "ออกแบบหน้าเว็บ", "ทำหน้า landing", "ออกแบบ UI", "ทำแอป". It runs the pipeline no single skill covers: the house doctrine, a written Brief Inference so the result is not the statistical mean, a committed visual direction, tokens, build, the objective gates, then an adversarial critic. Hands off to data-dashboard for dense data screens, redesign for existing UI, and image-to-code when a reference image is given.'
---

# Skill: Design a screen

DESIGN-S is a canvas, not a code editor. A screen here is one or more frames built from layers,
text, auto layout, components and variables. There is no HTML, CSS, Tailwind, browser or file to
produce: every build step below is an app command or a core tool.

## Do this first: the Brief Inference block

Write this block into your reply before the first layer and before the first mutating tool call.
Not after the layout is clearer, not in your head.

```
Domain:           fintech | editorial | dev-tool | healthcare | consumer | ...
Audience & tone:  expert vs first-time, calm vs energetic, premium vs utilitarian
Mood:             the one adjective the result must earn: "expensive", "precise", "warm", "brutal"
Motion depth:     none | subtle feedback | expressive choreography
Layout family:    the section sequence you will use, named, varied per section
Reference anchor: an archetype or named system you are aiming at
```

Fill every line with a decision. "Mood: clean" is not a decision; "Mood: expensive" is. If you
cannot name the mood and the layout family, you have not decided anything yet.

The brief is not the deliverable. After the block, start building in the same turn. A turn that
only describes a design is unfinished.

## Before the first layer

- Read the document with `design_context`; map a non-empty file with `inspect_document`.
- Look for a matching skill only if it changes a decision. Keep at most two skill bodies loaded.
- If the request already says what the screen is for, do not interview the user for a style:
  decide, write the brief, build. Ask only when a missing fact blocks the work.
- If the document is empty, create the first frame yourself. Do not wait for one.

## Choose the canvas

- Desktop: a frame 1440 x 900. Phone: 390 x 844.
- A request that covers both widths gets two frames, phone first when the content is
  consumer-facing; name them "Home / phone" and "Home / desktop".
- Place frames at 0, 0 with a gap of 160 between screens. One page can hold several frames.
- A landing page is a frame, not a page of loose layers.

## Taste preflight

These are defects, not starting points. Break each one deliberately.

- Three or four identical equal-weight cards. **One thing leads**: more size, more weight, or its
  own row. A grid of equals gives the eye nowhere to land.
- Everything centered. Use asymmetry and a real grid; center sparingly.
- The same left-text / right-image row repeated. Vary composition per section.
- A heading that is only bold body text. Display type is at least 2.5x body, short, on an 18-24ch
  measure.
- A drop shadow on every box. Most things are flat; elevation is layered and rare.
- Pure #000 on #fff. Use off-black on warm-white from the theme.
- More than one accent. Neutrals carry the weight.
- A colour strip on one side of a card, alert or callout. Use a full hairline border or surface
  separation; status is icon plus text, never colour alone.
- Emoji anywhere. Use a shape or plain words.
- Em-dashes in UI copy, marketing filler ("elevate", "seamless", "unlock"), hollow triads, fake
  labels ("SECTION 01"), lorem ipsum. Write the concrete thing or write nothing.

## Direction into tokens

Decide the palette, type scale and spacing before styling individual layers.

- Create text styles with `style.create` and colour variables with `variable.create`; apply them
  with `style.apply` and `variable.bind`. One theme, one source of truth.
- If the document already has styles or variables, reuse them instead of inventing a second set.
- Every interactive element needs eight states: default, hover, focus, active, disabled, loading
  (if async), error (if input), selected (if selectable). Build a "States" frame beside the screen
  showing each state, named, so the design is reviewable.

## Build

Create the frame, then build top-down inside it:

1. Background surface from a token.
2. Header: brand, navigation, one primary action.
3. Hero: the one thing that leads, a short display headline, supporting copy, one primary and at
   most one secondary action.
4. Content sections: a varied sequence, not the same row repeated; each section earns its place.
5. Footer: the concrete details a buyer needs.

Rules while building:

- Use auto layout (`props: {"layout": "vertical"}` on containers) and an 8 px rhythm: 8, 16, 24,
  32, 48, 64. Generous space between sections.
- Every text layer gets a named style or explicit size, weight, line height and fill.
- If an element truly repeats, make it a component; a single button or card on a one-off screen is
  styled directly. Do not turn the screen into a component-library exercise before it is finished.
  If you convert a layer, place its instance back in the layout in the same batch.
- Name every meaningful layer in the user's language: "Hero / headline", "Plan / price". Leave no
  "Frame 427" or "Rectangle 18" that a person would have to decode.
- Realistic copy in the user's language. No lorem ipsum, no "Your headline here".
- Placeholder images are not a finished screen: use a shape or a gradient block with a named
  purpose, or an image the user supplied.

## Verify, then look

The app's gate is a screenshot plus `design_audit`, not a node script.

1. Do this as soon as the sections exist, before any polish: if the screenshot shows overlap or
   clipping, fix it before component or style cleanup.
2. Run `design_audit`. Fix the unambiguous findings with `design_fix`; report the rest.
3. If the model accepts images, take a `screenshot` of each frame and look at it: overlap, clipped
   text, misalignment, cramped spacing, contrast, the one thing that should lead.
4. If it does not accept images, inspect the layers and the audit output and say plainly that you
   could not see the picture.
5. Re-check after every fix. Never claim a contrast ratio or a pass you did not observe.

## Critique before finishing

Load `design-critique` only if the result needs a second opinion. Be adversarial on your own work:
name the weakest section, the layer that carries no information, and the spacing that looks
default-generated. Fix what you can; list what you chose not to change.

## What you deliver

The Brief Inference block, the frames and layers in the document, the audit result and the
screenshot check, and one honest line about what was not verified. No files, no HTML, no gate
scripts.
