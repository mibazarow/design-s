# Parity checklist

> **Generated:** 2026-11-29 by `cargo xtask parity`. Do not edit by hand.

FigCraft commands registered for the incumbent's main menu and toolbar (618 commands in the engine).

**209 / 209 menu items (100.0%)**

Every catalog item has a command.

## Headless

**Headless ([RFC-0052](https://github.com/storytold/craft-contrib/blob/main/rfcs/0052-headless-reach.md)): 209 yes, 0 no (window 0, os 0, engine-gap 0), 0 partial, 0 unknown.**

An item is `headless: yes` when its id is in the engine registry that `figcraft-cli` and the MCP server load. The UI-layer ids that light up a menu item above don't count. Other values are the hand marks in `HEADLESS` (`crates/engine/src/catalog.rs`), or `unknown`.

Menu coverage measures breadth only; the agent's functional parity rules are in LLM_IN_APP.md (R6).
