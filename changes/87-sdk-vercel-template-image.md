---
section: SDK
issues: [87]
---
`VercelConfig::images` maps a template to a `TemplateImage` (`image` and the image's recorded `env`) instead of an
`ImageRef`; `ImageRef::parse(..)?.into()` gives the entry without an `ENV`.
