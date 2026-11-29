# Sources

Every vendored skill, with the commit it was taken from.

| Source | Repository | Licence | Commit | Skills |
|---|---|---|---|---|
| `anthropics/` | https://github.com/anthropics/skills | Apache-2.0 | `e4bb5d960d87126ff3b3a8af1a104b7db67560ba` | 7 |
| `emilkowalski/` | https://github.com/emilkowalski/skills | MIT | `64eb3deb9a5fbfa041faf783e0bc3fd635872e9c` | 20 |
| `cuellarfr/` | https://github.com/cuellarfr/design-skills | MIT | `7e25e66e87f64f9d3dea22198f9e29937e7c48f5` | 10 |
| `ehmo/` | https://github.com/ehmo/platform-design-skills | MIT | `dc2be825d8b439caea78e9eaa8fb3ac23b0ff3e9` | 8 |
| `ibelick/` | https://github.com/ibelick/ui-skills | MIT | `49289efa4ce27c3c174f9c90731c6ce4013830eb` | 12 |
| `hamen/` | https://github.com/hamen/material-3-skill | MIT | `14385f2bf3804d8779f8b4db2604211f1e70b4c1` | 1 |
| `plugin87/` | https://github.com/plugin87/ux-ui-agent-skills | MIT | `d0ee2fa38edea5eba0b3d3a4a43f6b7e9ab923a6` | 26 |
| `impeccable/` | https://github.com/pbakaus/impeccable | Apache-2.0 | `2fc5e1459efbbf06d92c7306517c286bf12490cf` | 1 |
| `vercel/` | https://github.com/vercel-labs/web-interface-guidelines | MIT | `434b7f91364665f2f733b310ec54809bf8f37937` | 1 |
| `design-s/` | Original, written for DESIGN-S | Same as DESIGN-S | — | 1 |

Each skill folder carries its own `PROVENANCE.md` with the upstream path and the list of
files copied. `cargo xtask assets` accepts a file under `design-skills/` when an ancestor
folder has a `PROVENANCE.md`.
