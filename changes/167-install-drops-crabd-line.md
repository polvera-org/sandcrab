---
section: Release
---
`scripts/install.sh` no longer tells you to set `SANDCRAB_CRABD`: 0.5.7 and later find their own `crabd`. An
existing line in your shell profile that names `dist/current/crabd` does no harm. If you install a version before
0.5.7 by name, you still need it.
