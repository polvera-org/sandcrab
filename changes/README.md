# Changelog entries

A pull request with a change someone using or running Sandcrab would notice adds one file here,
`changes/<issue>-<short-slug>.md`. Use the issue's number, or the pull request's when there is no
issue; the slug is lower case words joined by `-`. Each pull request adds its own file and never
edits a shared one, so two open pull requests never conflict on the changelog. Do not add lines to
[CHANGELOG.md](../CHANGELOG.md): it holds released versions only, and
`node scripts/changelog.mjs check` refuses a pull request that adds lines to it outside a release.

At release, `node scripts/changelog.mjs release <version>` puts every entry under
`## [<version>] - <date>` in CHANGELOG.md ([Keep a Changelog](https://keepachangelog.com/en/1.1.0/)),
grouped by section in the order below (within a section, by file name), and deletes the files.
`node scripts/changelog.mjs preview` prints what that would write.

The format is the same as polvo-bot's `changes/`, so one habit works in both repositories; only
the section names differ.

## An entry

```markdown
---
section: sandcrab-agent (formerly crabagent)
issues: [24]
---
A command-line session's sandbox has no TTL: it lives until the session ends, instead of being removed under an
idle session after the 30-minute default (`crabagent acp` already set none).
```

- `section`: one of the sections below, as written there.
- `issues`: optional. The issues the entry closes, shown at its end as `(#24)` (`[15, 17]` gives
  `(#15, #17)`); leave out a number the text already names.
- The text: one paragraph, no blank line, no leading `- ` (the release adds it and indents the
  rest by two spaces), lines of at most 118 characters (CHANGELOG.md wraps at 120). Write it in
  the same voice as CHANGELOG.md: what changed, in the reader's terms.

## Sections

- `Breaking changes (upgrade notes)`: what an upgrade needs from the reader.
- `Release`: release archives, packaging and installing.
- `sandcrab-agent (formerly crabagent)`: the coding agent harness and its ACP mode.
- `Backends`: Docker, libkrun, Firecracker, Vercel and the backend boundary.
- `Rootfs (libkrun, Firecracker)`: microVM root file systems and their cache.
- `Protocol and server API`: the `crabd` protocol and `sandcrab server`'s API.
- `CLI`: the `sandcrab` command line.
- `SDK`: the Rust and TypeScript SDKs.
- `Benchmarks`: `sandcrab-bench` and published numbers.
- `Security`: what protects the host, the sandboxes and their secrets.
- `Fixed`: fixes of what did not work as it should.
- `Docs`: documentation.
- `Other`: anything else worth a line.
