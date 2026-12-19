//! The skill source port: what a session may see of the host's skills, and where its index
//! comes from.
//!
//! This is the skills boundary of `docs/agent-ports.md` (port 2): discovery over the
//! authorized roots. The front end decides the roots ([`SkillScope`]) and a [`SkillSource`]
//! turns them into a [`SkillCatalog`]: a stable identity, the display fields, the guest
//! path and a revision per skill, plus diagnostics for the user. The prompt side stays in
//! [`crate::skills`]: [`SkillCatalog::index`] hands the entries to the existing index
//! block, resume updates and `file_read` body path.
//!
//! Two sources ship: [`FileSkillSource`], the native filesystem discovery, and
//! [`FakeSkillSource`], a fixed catalog for tests. Staging a catalog's files where the
//! model reads them is a separate, optional capability ([`SkillStager`]): a front end
//! without one (ACP, whose host mounts its own roots) simply does not stage.
//!
//! Everything here is blocking file I/O (plain `std::fs` and `rustix`, like the discovery
//! it wraps): call it off the async runtime.

use crate::skills::{self, Skill, SkillRoot, Skills};

/// The roots one session is allowed to see, in precedence order (the first root of a name
/// wins).
///
/// The front end decides them: nothing is added here, so `$HOME` and the state root are
/// read only when a caller names them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillScope {
    pub roots: Vec<SkillRoot>,
}

impl SkillScope {
    #[must_use]
    pub fn new(roots: Vec<SkillRoot>) -> Self {
        Self { roots }
    }
}

/// A stable identity of one skill, opaque to the caller: the file it comes from, not its
/// name (a renamed skill is the same skill). The filesystem adapter uses `dev:ino` in hex.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkillId(String);

impl SkillId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SkillId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One skill of a catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub id: SkillId,
    /// What the index shows.
    pub name: String,
    /// One line, already cut to the index's limit.
    pub description: String,
    /// Where the model reads its `SKILL.md` (never a host path).
    pub guest_path: String,
    /// A stable digest of what this entry was made from (the bounded header, or the
    /// staged content): equal revision, equal skill.
    pub revision: String,
}

/// What a [`SkillSource`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    pub entries: Vec<SkillEntry>,
    /// What was found but not listed, or could not be read, with the host path: for the
    /// user, never for the model.
    pub diagnostics: Vec<String>,
}

impl SkillCatalog {
    /// What the prompt side renders: the entries in order, and no diagnostics (host paths
    /// are not model-facing).
    #[must_use]
    pub fn index(&self) -> Skills {
        Skills {
            skills: self
                .entries
                .iter()
                .map(|e| Skill {
                    name: e.name.clone(),
                    description: e.description.clone(),
                    path: e.guest_path.clone(),
                })
                .collect(),
            skipped: Vec::new(),
        }
    }
}

/// Where a session's skill index comes from.
///
/// Implementations are shared (`Send + Sync`), so one source serves concurrent sessions
/// with different scopes: the scope, not the source, says what a session sees.
///
/// Blocking file I/O: call it off the async runtime.
pub trait SkillSource: Send + Sync {
    /// Everything `scope` authorizes, in precedence order, with diagnostics for the user.
    fn discover(&self, scope: &SkillScope) -> SkillCatalog;
}

/// The native [`SkillSource`]: the host's filesystem, through the bounded header parser
/// and the safe traversal of [`crate::skills`] (no link followed, no special file read).
#[derive(Debug, Clone, Copy, Default)]
pub struct FileSkillSource;

impl SkillSource for FileSkillSource {
    fn discover(&self, scope: &SkillScope) -> SkillCatalog {
        let (found, diagnostics) = skills::discover(&scope.roots);
        SkillCatalog {
            entries: found
                .into_iter()
                .map(|f| SkillEntry {
                    id: SkillId(format!("{:x}:{:x}", f.ident.0, f.ident.1)),
                    name: f.skill.name,
                    description: f.skill.description,
                    guest_path: f.skill.path,
                    revision: f.revision,
                })
                .collect(),
            diagnostics,
        }
    }
}

/// A [`SkillSource`] that answers with a catalog it was given: for tests, and for a host
/// that hands the index over itself.
#[derive(Debug, Clone, Default)]
pub struct FakeSkillSource {
    catalog: SkillCatalog,
}

impl FakeSkillSource {
    #[must_use]
    pub fn new(catalog: SkillCatalog) -> Self {
        Self { catalog }
    }
}

impl SkillSource for FakeSkillSource {
    fn discover(&self, _scope: &SkillScope) -> SkillCatalog {
        self.catalog.clone()
    }
}

/// Optional capability of a front end: put a catalog's files where the model reads them.
///
/// The CLI stages the user's skills directory as a read-only managed workspace at
/// [`crate::skills::USER_GUEST`]; ACP has nothing to stage (its host mounts the roots it
/// authorized). The staged copy is tied to the catalog it was made from: an entry whose
/// file the copy does not hold is not advertised, and only the stager's own resources are
/// released afterwards.
pub trait SkillStager {
    /// Stage `catalog` and say what can be served.
    fn stage(&self, catalog: &SkillCatalog) -> StagedSkills;

    /// Release a session's staged mount. The builder calls this once, even
    /// when opening is abandoned. Implementations should enqueue slow cleanup.
    fn release(&self, _mount: &StagedMount) {}
}

/// What [`SkillStager::stage`] produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedSkills {
    /// The catalog, without entries the staged copy does not hold.
    pub catalog: SkillCatalog,
    /// The read-only mount of the staged copy, when something was staged.
    pub mount: Option<StagedMount>,
    /// What was left out or failed, for the user.
    pub diagnostics: Vec<String>,
}

/// Where a staged copy is mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedMount {
    /// The workspace that holds the copy.
    pub workspace: String,
    /// Where the model reads it.
    pub guest_path: String,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;
    use crate::skills::Layout;

    fn skill(root: &Path, dir: &str, text: &str) {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(skills::FILE_NAME), text).unwrap();
    }

    fn dot(host: &Path, guest: &str) -> SkillRoot {
        SkillRoot {
            host: host.to_path_buf(),
            guest: guest.to_owned(),
            layout: Layout::DotAgents,
        }
    }

    fn flat(host: &Path, guest: &str) -> SkillRoot {
        SkillRoot {
            layout: Layout::Flat,
            ..dot(host, guest)
        }
    }

    fn scope(roots: Vec<SkillRoot>) -> SkillScope {
        SkillScope::new(roots)
    }

    fn triples(c: &SkillCatalog) -> Vec<(&str, &str, &str)> {
        c.entries
            .iter()
            .map(|e| {
                (
                    e.name.as_str(),
                    e.description.as_str(),
                    e.guest_path.as_str(),
                )
            })
            .collect()
    }

    fn entry(name: &str, description: &str, guest_path: &str) -> SkillEntry {
        SkillEntry {
            id: SkillId::new(format!("fake:{name}")),
            name: name.to_owned(),
            description: description.to_owned(),
            guest_path: guest_path.to_owned(),
            revision: format!("rev-{name}"),
        }
    }

    fn user(blocks: &[&str]) -> Value {
        json!({"role": "user", "content": blocks.iter().map(|t| json!({"type": "text", "text": t})).collect::<Vec<_>>()})
    }

    /// The fixture both sources are compared on: two roots, a duplicate name (the first
    /// root wins), a duplicate file (the same root listed twice) and a malformed skill.
    fn fixture(dir: &Path) -> (SkillScope, SkillCatalog) {
        let (proj, user) = (dir.join("proj"), dir.join("user"));
        skill(
            &proj.join(".agents/skills"),
            "zeta",
            "---\ndescription: last by name\n---\n",
        );
        skill(
            &proj.join(".agents/skills"),
            "deploy",
            "---\ndescription: Ship it.\n---\n",
        );
        skill(&user, "notes", "---\ndescription: Take notes.\n---\n");
        // A name already taken by the project: not listed again.
        skill(
            &user,
            "deploy",
            "---\ndescription: The user's deploy.\n---\n",
        );
        // No description: skipped (a diagnostic, not an entry).
        skill(&user, "broken", "---\nname: broken\n---\n");
        let s = scope(vec![
            dot(&proj, "/work/proj/"),
            flat(&user, "/sandcrab/skills"),
            // The same directory a second time: one entry per file, not two.
            flat(&user, "/sandcrab/skills"),
        ]);
        let expected = SkillCatalog {
            entries: vec![
                entry(
                    "deploy",
                    "Ship it.",
                    "/work/proj/.agents/skills/deploy/SKILL.md",
                ),
                entry(
                    "zeta",
                    "last by name",
                    "/work/proj/.agents/skills/zeta/SKILL.md",
                ),
                entry("notes", "Take notes.", "/sandcrab/skills/notes/SKILL.md"),
            ],
            diagnostics: Vec::new(),
        };
        (s, expected)
    }

    #[test]
    fn the_fake_and_filesystem_catalogs_render_the_same_index() {
        let dir = tempfile::tempdir().unwrap();
        let (scope, expected) = fixture(dir.path());

        let fs = FileSkillSource.discover(&scope);
        let fake = FakeSkillSource::new(expected.clone()).discover(&scope);

        // Same entries, same order, same dedupe: name, description and guest path.
        assert_eq!(triples(&fs), triples(&expected));
        assert_eq!(triples(&fake), triples(&expected));
        // And the prompt block is byte for byte the same.
        assert_eq!(fs.index().render(), fake.index().render());
        assert_eq!(fs.index().render(), expected.index().render());
        // The diagnostic of the broken skill is kept apart from the index.
        assert_eq!(fs.entries.len(), 3);
        assert!(
            fs.diagnostics
                .iter()
                .any(|d| d.ends_with("broken: no description"))
        );
        assert_eq!(fs.index().skipped, Vec::<String>::new());
        assert!(
            !fs.index()
                .render()
                .unwrap()
                .contains(dir.path().to_str().unwrap())
        );
    }

    #[test]
    fn order_precedence_and_duplicate_names_are_the_existing_index() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        for n in ["zeta", "alpha", "mid"] {
            skill(&a, n, &format!("---\ndescription: from a {n}\n---\n"));
        }
        skill(&b, "mid", "---\ndescription: from b\n---\n");
        skill(&b, "other", "---\nname: alpha\ndescription: from b\n---\n");
        skill(&b, "own", "---\ndescription: from b own\n---\n");
        let c = FileSkillSource.discover(&scope(vec![flat(&a, "/a"), flat(&b, "/b")]));
        let names: Vec<&str> = c.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "mid", "zeta", "own"]);
        assert_eq!(c.entries[1].description, "from a mid");
    }

    #[test]
    fn identities_are_stable_and_revisions_follow_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        skill(&root, "a", "---\ndescription: one\n---\n");
        let s = scope(vec![flat(&root, "/s")]);
        let before = FileSkillSource.discover(&s);
        let again = FileSkillSource.discover(&s);
        assert_eq!(before.entries[0].id, again.entries[0].id);
        assert_eq!(before.entries[0].revision, again.entries[0].revision);
        assert!(!before.entries[0].id.as_str().contains('/'), "dev:ino hex");
        // Only the bounded header is read: a change past the cap does not move it.
        skill(
            &root,
            "a",
            &format!("---\ndescription: one\n---\n{}", "x".repeat(20 * 1024)),
        );
        let bounded = FileSkillSource.discover(&s).entries[0].revision.clone();
        skill(
            &root,
            "a",
            &format!(
                "---\ndescription: one\n---\n{}{}",
                "x".repeat(9 * 1024),
                "y".repeat(11 * 1024)
            ),
        );
        assert_eq!(FileSkillSource.discover(&s).entries[0].revision, bounded);
        // The description does.
        skill(&root, "a", "---\ndescription: two\n---\n");
        let after = FileSkillSource.discover(&s);
        assert_ne!(after.entries[0].revision, before.entries[0].revision);
        assert_eq!(after.entries[0].id, before.entries[0].id);
    }

    #[test]
    fn a_staged_file_is_recognized_by_its_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        skill(&root, "a", "---\ndescription: one\n---\n");
        let c = FileSkillSource.discover(&scope(vec![flat(&root, "/s")]));
        let bytes = std::fs::read(root.join("a").join(skills::FILE_NAME)).unwrap();
        // What discovery read and what staging would copy agree.
        assert_eq!(skills::revision_of(&bytes), c.entries[0].revision);
        // Another header is another revision.
        assert_ne!(
            skills::revision_of(b"---\ndescription: two\n---\n"),
            c.entries[0].revision
        );
        // Past the bounded header, bytes do not move it.
        let mut a = bytes.clone();
        a.extend_from_slice(&"x".repeat(20 * 1024).into_bytes());
        let mut b = bytes;
        b.extend_from_slice(&"x".repeat(9 * 1024).into_bytes());
        b.extend_from_slice(&"y".repeat(11 * 1024).into_bytes());
        assert_eq!(skills::revision_of(&a), skills::revision_of(&b));
    }

    #[test]
    fn unsafe_links_fifos_missing_mounts_and_empty_roots() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, out) = (dir.path().join("root"), dir.path().join("out"));
        std::fs::create_dir_all(&root).unwrap();
        skill(&out, "secret", "---\ndescription: outside\n---\n");
        // A skill directory that is a link, a SKILL.md that is a link, a FIFO.
        symlink(out.join("secret"), root.join("dirlink")).unwrap();
        std::fs::create_dir(root.join("filelink")).unwrap();
        symlink(
            out.join("secret").join(skills::FILE_NAME),
            root.join("filelink").join(skills::FILE_NAME),
        )
        .unwrap();
        std::fs::create_dir(root.join("fifo")).unwrap();
        // `mkfifo(1)`: rustix has no `mkfifoat` on Apple targets.
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("fifo").join(skills::FILE_NAME))
            .status()
            .unwrap();
        assert!(made.success());
        skill(&root, "ok", "---\ndescription: fine\n---\n");

        let c = FileSkillSource.discover(&scope(vec![
            flat(&root, "/s"),
            flat(&dir.path().join("missing"), "/gone"),
            flat(&dir.path().join("empty"), "/empty"),
        ]));
        let names: Vec<&str> = c.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ok"]);
        assert_eq!(c.diagnostics.len(), 3, "{:?}", c.diagnostics);
        // Host paths are diagnostics only; the index shows guest paths.
        let text = c.index().render().unwrap();
        assert!(text.contains("- ok (/s/ok/SKILL.md): fine"));
        assert!(!text.contains(root.to_str().unwrap()));
        assert!(!text.contains("secret"));

        // Nothing authorized: no entries, no text.
        let none = FileSkillSource.discover(&scope(Vec::new()));
        assert!(none.entries.is_empty() && none.diagnostics.is_empty());
        assert_eq!(none.index().render(), None);
    }

    #[test]
    fn resume_updates_replace_and_clear_like_before() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        skill(&root, "a", "---\ndescription: one\n---\n");
        let s = scope(vec![flat(&root, "/s")]);
        let first = FileSkillSource.discover(&s).index();
        let history = vec![user(&[&first.render().unwrap(), "hi"])];
        assert_eq!(
            FileSkillSource.discover(&s).index().update_since(&history),
            None
        );

        // Replaced.
        skill(&root, "a", "---\ndescription: two\n---\n");
        let edited = FileSkillSource.discover(&s).index();
        let upd = edited.update_since(&history).unwrap();
        assert!(upd.starts_with("<skills_updated>") && upd.contains("two"));
        let mut next = history.clone();
        next.push(user(&[&upd, "again"]));
        assert_eq!(edited.update_since(&next), None);

        // Removed: said once, then nothing.
        std::fs::remove_dir_all(&root).unwrap();
        let gone = FileSkillSource.discover(&s).index();
        let cleared = gone.update_since(&next).unwrap();
        assert!(cleared.contains("No skills are available"));
        next.push(user(&[&cleared, "third"]));
        assert_eq!(gone.update_since(&next), None);
        assert_eq!(skills::active_block(&next), None);
        // Added again after that: told again.
        skill(&root, "b", "---\ndescription: back\n---\n");
        assert!(
            FileSkillSource
                .discover(&s)
                .index()
                .update_since(&next)
                .is_some()
        );
    }

    #[test]
    fn the_index_cap_is_the_same_for_both_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let long = "d".repeat(skills::MAX_DESCRIPTION_CHARS);
        let mut expected = SkillCatalog::default();
        for i in 0..200 {
            let name = format!("skill-{i:04}");
            skill(&root, &name, &format!("---\ndescription: {long}\n---\n"));
            expected
                .entries
                .push(entry(&name, &long, &format!("/s/{name}/SKILL.md")));
        }
        let fs = FileSkillSource.discover(&scope(vec![flat(&root, "/s")]));
        let fake = FakeSkillSource::new(expected).discover(&scope(Vec::new()));
        let (a, b) = (fs.index().render().unwrap(), fake.index().render().unwrap());
        assert_eq!(a, b);
        assert!(a.len() <= skills::MAX_INDEX_BYTES, "{}", a.len());
        assert!(a.contains("more skill(s)"));
    }

    #[test]
    fn host_owned_is_an_empty_catalog() {
        let dir = tempfile::tempdir().unwrap();
        skill(&dir.path().join("root"), "a", "---\ndescription: d\n---\n");
        // The host-owned path uses the default catalog: nothing is looked for, even when
        // roots would be authorized.
        let s = scope(vec![flat(&dir.path().join("root"), "/s")]);
        let catalog = SkillCatalog::default();
        assert!(catalog.entries.is_empty() && catalog.diagnostics.is_empty());
        assert_eq!(catalog.index().render(), None);
        assert_eq!(catalog.index().update_since(&[]), None);
        // A fake source can stand for a host that supplies its own index.
        let supplied = FakeSkillSource::new(SkillCatalog {
            entries: vec![entry("host", "From the host.", "/host/SKILL.md")],
            diagnostics: Vec::new(),
        })
        .discover(&s);
        assert_eq!(supplied.entries.len(), 1);
    }

    #[test]
    fn two_sessions_with_different_scopes_do_not_share_skills() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        skill(&a, "only-a", "---\ndescription: a\n---\n");
        skill(&b, "only-b", "---\ndescription: b\n---\n");
        let run = |root: std::path::PathBuf| {
            std::thread::spawn(move || {
                let source = FileSkillSource;
                let c = source.discover(&scope(vec![flat(&root, "/s")]));
                c.entries.into_iter().map(|e| e.name).collect::<Vec<_>>()
            })
        };
        let (ta, tb) = (run(a), run(b));
        assert_eq!(ta.join().unwrap(), ["only-a"]);
        assert_eq!(tb.join().unwrap(), ["only-b"]);
    }
}
