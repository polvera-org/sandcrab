---
section: Other
issues: [152]
---
New template `general`: one image that covers most agent work without root. It is `ts-dev` plus a C toolchain,
`pip`, `uv`, Chromium with Playwright and `agent-browser`, `ffmpeg`, `sqlite3`, `ssh`, `wget`, `zip`, `tree`, `vim`
and `nano`. A plain `pip install` works and installs into `$HOME/.local`, which is on `PATH`. It is 1 GB compressed
on amd64 (`ts-dev`: 291 MB). Build it with `templates/build.sh base ts-dev general`; `templates/build.sh` without
names now builds it too.
