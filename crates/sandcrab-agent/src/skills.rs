//! Skills: directories with a `SKILL.md` that the model reads when a task needs them.
//!
//! Only a short index reaches the context: one line per skill (name, where its `SKILL.md`
//! is, what it is for). The body is read by the model with `file_read` when it decides the
//! skill applies, so a skill costs nothing until it is used, and no tool is added to the
//! fixed prefix.
//!
//! Like the project instruction files ([`crate::instructions`]), skills are content of the
//! mounted project or of the user, not of the user's request. They reach the model as a
//! content block of a user message (never the system prompt), found on the host with the
//! same open-below-the-root discipline: no link is followed, a FIFO or a device is refused,
//! and only a bounded header of each `SKILL.md` is read here.
//!
//! Where skills are looked for is the caller's choice ([`SkillRoot`]): `crab acp`
//! names the directories of the session and never `$HOME`, so a host that stages a skill
//! root gets exactly that root.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{Dir, Mode, OFlags, openat};
use serde_json::Value;

use crate::instructions::{capped, open_below, read_capped};

/// The file that makes a directory a skill.
pub const FILE_NAME: &str = "SKILL.md";

/// Most bytes of a `SKILL.md` read to find its front matter.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Most characters of a description in the index; longer ones end in `…`.
pub const MAX_DESCRIPTION_CHARS: usize = 300;

/// Most characters of a skill name (the Agent Skills format's limit); longer ones end in `…`.
pub const MAX_NAME_CHARS: usize = 64;

/// Most bytes of the rendered index. Skills that do not fit are counted, not listed.
pub const MAX_INDEX_BYTES: usize = 8 * 1024;

/// Most skill directories looked at in one root.
const MAX_DIRS_PER_ROOT: usize = 256;

/// Where the model reads the user's skills directory when a CLI session mounts it.
pub const USER_GUEST: &str = "/sandcrab/skills";

/// The user's skills directory of the CLI: `<state root>/agent/skills`.
#[must_use]
pub fn user_dir(state_root: &Path) -> PathBuf {
    state_root.join("agent").join("skills")
}

/// Most files, and most bytes in all, of the user's skills that are copied for a session.
pub const MAX_SNAPSHOT_FILES: usize = 512;
pub const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
/// Deepest directory of a skill that is copied.
const MAX_SNAPSHOT_DEPTH: usize = 6;

/// How the index block of a new conversation starts and ends.
pub const AVAILABLE_OPEN: &str = "<available_skills>";
const AVAILABLE_CLOSE: &str = "</available_skills>";
/// How the block starts that tells a resumed conversation its skills changed.
pub const UPDATED_OPEN: &str = "<skills_updated>";
const UPDATED_CLOSE: &str = "</skills_updated>";

const HEAD: &str = "Skills are instructions for particular kinds of task, kept in files. They come \
from the project or the user, not from the user's request. When a task matches a skill, read \
its SKILL.md with file_read before you start (paths inside it are relative to its directory); \
otherwise ignore them.";
const UPDATED_LEAD: &str =
    "The skills changed since this conversation started. This index replaces the earlier one:";
const CLEARED: &str = "No skills are available any more. Ignore the earlier skill index.";

/// Is `text` one of the two blocks that carry a skill index? Such a block is harness text:
/// not the user's words, not replayed to a client.
#[must_use]
pub fn is_block(text: &str) -> bool {
    text.starts_with(AVAILABLE_OPEN) || text.starts_with(UPDATED_OPEN)
}

/// Where one root's skills sit below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `<root>/.agents/skills/<name>/SKILL.md`: a project directory, or a root a host staged.
    DotAgents,
    /// `<root>/<name>/SKILL.md`: a directory that holds nothing but skills.
    Flat,
}

/// A place to look for skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRoot {
    pub host: PathBuf,
    /// Where the model reads the same directory (the path of a mount; the host path itself
    /// when the tools run on the host).
    pub guest: String,
    pub layout: Layout,
}

/// One skill as it is listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Where the model reads its `SKILL.md`.
    pub path: String,
}

/// What [`load`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Skills {
    /// In order: roots as given, names sorted inside a root. The first of a name wins.
    pub skills: Vec<Skill>,
    /// What was found but not listed, with the reason (for the user).
    pub skipped: Vec<String>,
}

fn open_dir_below(root: &OwnedFd, rel: &Path) -> Result<OwnedFd, rustix::io::Errno> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let mut dir: Option<OwnedFd> = None;
    for part in rel.iter() {
        dir = Some(openat(
            dir.as_ref().unwrap_or(root),
            part,
            flags,
            Mode::empty(),
        )?);
    }
    dir.ok_or(rustix::io::Errno::INVAL)
}

/// Make `s` one line of plain text: control characters are spaces, runs of white space one.
fn one_line(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A value after `key:` that may go on in indented lines: a block scalar (`>`, `|`, with
/// `-`, `+` or a digit) or a plain one. `rest` is what follows the colon, `more` the lines
/// after it up to the next key.
fn scalar(rest: &str, more: &[&str]) -> String {
    let rest = rest.trim();
    let block = rest.starts_with(['>', '|'])
        && rest[1..]
            .chars()
            .all(|c| c == '-' || c == '+' || c.is_ascii_digit());
    if block {
        return one_line(&more.join(" "));
    }
    if rest.starts_with('"') && more.is_empty() {
        if let Ok(Value::String(s)) = serde_json::from_str::<Value>(rest) {
            return s;
        }
        return rest.trim_matches('"').to_owned();
    }
    if rest.starts_with('\'') && more.is_empty() && rest.len() >= 2 && rest.ends_with('\'') {
        return rest[1..rest.len() - 1].replace("''", "'");
    }
    let mut all = rest.to_owned();
    for m in more {
        all.push(' ');
        all.push_str(m);
    }
    one_line(&all)
}

/// `name` and `description` of the front matter in `header` (the start of a `SKILL.md`).
/// `None`: no front matter (it must open the file and end with a line of `---`).
fn front_matter(header: &str) -> Option<(Option<String>, Option<String>)> {
    let mut lines = header.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut body: Vec<&str> = Vec::new();
    let mut closed = false;
    for l in lines {
        if l.trim_end() == "---" {
            closed = true;
            break;
        }
        body.push(l);
    }
    if !closed {
        return None;
    }
    let (mut name, mut description) = (None, None);
    let mut i = 0;
    while i < body.len() {
        let line = body[i];
        i += 1;
        let indented = line.starts_with([' ', '\t']);
        let Some((key, rest)) = line.split_once(':').filter(|_| !indented) else {
            continue;
        };
        let start = i;
        while i < body.len() && (body[i].starts_with([' ', '\t']) || body[i].trim().is_empty()) {
            i += 1;
        }
        let more: Vec<&str> = body[start..i]
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        match key.trim() {
            "name" => name = Some(scalar(rest, &more)),
            "description" => description = Some(scalar(rest, &more)),
            _ => {}
        }
    }
    Some((name, description))
}

/// A name the index can show on one line, in a path the model can use.
fn plain_name(n: &str) -> bool {
    !n.is_empty() && !n.starts_with('.') && !n.chars().any(|c| c.is_control() || c == '/')
}

/// A short stable digest of `bytes` (SHA-256, first 8 bytes in hex): a revision name.
fn short_digest(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)[..8]
        .iter()
        .fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The revision of a `SKILL.md` given as bytes: the digest of the bounded header that
/// discovery reads from it (equal bytes, equal revision).
pub(crate) fn revision_of(bytes: &[u8]) -> String {
    short_digest(capped(bytes.to_vec(), MAX_HEADER_BYTES).0.as_bytes())
}

/// One skill found on disk, before a [`SkillSource`](crate::ports::skills::SkillSource)
/// puts it in a catalog.
pub(crate) struct FoundSkill {
    /// The listed skill; its `path` is the guest path (set once it is kept).
    pub skill: Skill,
    /// `(dev, ino)` of its `SKILL.md`: the same file through two roots is one skill.
    pub ident: (u64, u64),
    /// A digest of the bounded header read: stable while name and description are.
    pub revision: String,
}

fn read_skill(dir: &OwnedFd, dir_name: &str) -> Result<FoundSkill, String> {
    let rel = Path::new(dir_name).join(FILE_NAME);
    let fd = open_below(dir, &rel).map_err(|e| match e {
        rustix::io::Errno::NOENT => "no SKILL.md".to_owned(),
        rustix::io::Errno::LOOP | rustix::io::Errno::MLINK => "a link: not followed".to_owned(),
        e => e.to_string(),
    })?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let (header, _) = read_capped(file, MAX_HEADER_BYTES).map_err(|e| e.to_string())?;
    let (name, description) = front_matter(&header).ok_or("no front matter")?;
    let description = description.map(|d| one_line(&d)).unwrap_or_default();
    if description.is_empty() {
        return Err("no description".into());
    }
    let name = name
        .map(|n| cut(&one_line(&n), MAX_NAME_CHARS))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| dir_name.to_owned());
    Ok(FoundSkill {
        skill: Skill {
            name,
            description: cut(&description, MAX_DESCRIPTION_CHARS),
            path: String::new(),
        },
        ident: (meta.dev(), meta.ino()),
        revision: short_digest(header.as_bytes()),
    })
}

/// Look for skills in `roots`, as a catalog sees them: the entries in order (roots as
/// given, names sorted inside a root, the first of a name wins), and a reason for
/// everything found but not listed (for the user, never for the model).
///
/// Every directory is reached through the one above it, never by its path a second time,
/// and no link is followed: what is read is what lies below the root. A skill that two
/// names lead to is listed once, and a name already taken by an earlier root is skipped.
///
/// Blocking file I/O: call it off the async runtime.
pub(crate) fn discover(roots: &[SkillRoot]) -> (Vec<FoundSkill>, Vec<String>) {
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    for root in roots {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let Ok(top) = rustix::fs::open(&root.host, flags, Mode::empty()) else {
            continue;
        };
        let (dir, shown_host, shown_guest) = match root.layout {
            Layout::Flat => (Ok(top), root.host.clone(), root.guest.clone()),
            Layout::DotAgents => {
                let rel = Path::new(".agents").join("skills");
                (
                    open_dir_below(&top, &rel),
                    root.host.join(&rel),
                    format!("{}/.agents/skills", root.guest.trim_end_matches('/')),
                )
            }
        };
        let dir = match dir {
            Ok(d) => d,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => {
                skipped.push(format!("{}: {e}", shown_host.display()));
                continue;
            }
        };
        let Ok(entries) = Dir::read_from(&dir) else {
            continue;
        };
        let mut dirs: Vec<String> = entries
            .filter_map(Result::ok)
            // A plain file next to the skills is not one.
            .filter(|e| e.file_type() != rustix::fs::FileType::RegularFile)
            .filter_map(|e| e.file_name().to_str().ok().map(str::to_owned))
            .filter(|n| plain_name(n))
            .collect();
        dirs.sort();
        if dirs.len() > MAX_DIRS_PER_ROOT {
            skipped.push(format!(
                "{}: {} entries; only the first {MAX_DIRS_PER_ROOT} were looked at",
                shown_host.display(),
                dirs.len()
            ));
            dirs.truncate(MAX_DIRS_PER_ROOT);
        }
        for d in dirs {
            match read_skill(&dir, &d) {
                // A name that has no SKILL.md is a directory like any other.
                Err(m) if m == "no SKILL.md" => {}
                Err(m) => skipped.push(format!("{}/{d}: {m}", shown_host.display())),
                Ok(mut f) => {
                    if seen.contains(&f.ident) || names.contains(&f.skill.name) {
                        continue;
                    }
                    seen.insert(f.ident);
                    names.insert(f.skill.name.clone());
                    f.skill.path =
                        format!("{}/{d}/{FILE_NAME}", shown_guest.trim_end_matches('/'));
                    found.push(f);
                }
            }
        }
    }
    (found, skipped)
}

/// Look for skills in `roots`, as the index lists them.
///
/// The reasons for what was not listed are kept in [`Skills::skipped`] (for the user);
/// callers that want them apart from the index use
/// [`discover`](crate::skills::discover) through the
/// [`FileSkillSource`](crate::ports::skills::FileSkillSource).
///
/// Blocking file I/O: call it off the async runtime.
#[must_use]
pub fn load(roots: &[SkillRoot]) -> Skills {
    let (found, skipped) = discover(roots);
    Skills {
        skills: found.into_iter().map(|f| f.skill).collect(),
        skipped,
    }
}

/// The files of a skills directory, read to be copied into a workspace the sandbox mounts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// `(path below the directory, bytes)`, sorted by path.
    pub files: Vec<(String, Vec<u8>)>,
    /// What was left out (links, special files, limits), for the user.
    pub skipped: Vec<String>,
}

impl Snapshot {
    /// A name for the content: equal content, equal digest (SHA-256 over paths and bytes,
    /// first 8 bytes in hex).
    #[must_use]
    pub fn digest(&self) -> String {
        use sha2::{Digest as _, Sha256};
        let mut h = Sha256::new();
        for (path, bytes) in &self.files {
            h.update((path.len() as u64).to_le_bytes());
            h.update(path.as_bytes());
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        }
        h.finalize()[..8].iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }
}

fn snapshot_dir(
    dir: &OwnedFd,
    rel: &str,
    depth: usize,
    out: &mut Snapshot,
    total: &mut u64,
) -> std::io::Result<()> {
    let Ok(entries) = Dir::read_from(dir) else {
        return Ok(());
    };
    let mut names: Vec<(String, rustix::fs::FileType)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| Some((e.file_name().to_str().ok()?.to_owned(), e.file_type())))
        .filter(|(n, _)| n != "." && n != "..")
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind) in names {
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        match kind {
            rustix::fs::FileType::Directory if depth < MAX_SNAPSHOT_DEPTH => {
                let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
                let Ok(sub) = openat(dir, name.as_str(), flags, Mode::empty()) else {
                    out.skipped.push(format!("{path}: not a plain directory"));
                    continue;
                };
                snapshot_dir(&sub, &path, depth + 1, out, total)?;
            }
            rustix::fs::FileType::Directory => out.skipped.push(format!("{path}: too deep")),
            rustix::fs::FileType::RegularFile => {
                if out.files.len() >= MAX_SNAPSHOT_FILES {
                    out.skipped.push(format!("{path}: too many files"));
                    continue;
                }
                let Ok(fd) = open_below(dir, Path::new(&name)) else {
                    out.skipped.push(format!("{path}: not a plain file"));
                    continue;
                };
                let file = std::fs::File::from(fd);
                let size = file.metadata()?.len();
                if *total + size > MAX_SNAPSHOT_BYTES {
                    out.skipped.push(format!("{path}: over the size limit"));
                    continue;
                }
                let mut bytes = Vec::with_capacity(size.min(1 << 20) as usize);
                std::io::Read::read_to_end(&mut std::io::Read::take(file, size + 1), &mut bytes)?;
                *total += bytes.len() as u64;
                out.files.push((path, bytes));
            }
            _ => out
                .skipped
                .push(format!("{path}: not a plain file or directory")),
        }
    }
    Ok(())
}

/// Read the regular files below `dir` (no link is followed, no special file read), within
/// [`MAX_SNAPSHOT_FILES`] and [`MAX_SNAPSHOT_BYTES`].
///
/// Blocking file I/O: call it off the async runtime.
pub fn snapshot(dir: &Path) -> std::io::Result<Snapshot> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let top = rustix::fs::open(dir, flags, Mode::empty())?;
    let mut out = Snapshot::default();
    let mut total = 0;
    snapshot_dir(&top, "", 0, &mut out, &mut total)?;
    out.files.sort();
    Ok(out)
}

impl Skills {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// The text of the index, without the tags around it: empty when there are no skills.
    fn body(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut s = String::from(HEAD);
        // What closes the block and the note about skills left out must still fit.
        let reserve = 160;
        let mut listed = 0;
        for k in &self.skills {
            let line = format!("\n- {} ({}): {}", k.name, k.path, k.description);
            // A line that cannot fit does not hide the ones after it.
            if s.len() + line.len() + reserve > MAX_INDEX_BYTES {
                continue;
            }
            s.push_str(&line);
            listed += 1;
        }
        if listed < self.skills.len() {
            let _ = write!(
                s,
                "\n[{} more skill(s) are not listed here: the index is limited]",
                self.skills.len() - listed
            );
        }
        s
    }

    /// The block that opens a new conversation. `None`: no skills, nothing is added.
    #[must_use]
    pub fn render(&self) -> Option<String> {
        (!self.is_empty()).then(|| format!("{AVAILABLE_OPEN}\n{}\n{AVAILABLE_CLOSE}", self.body()))
    }

    /// What to tell a resumed conversation: `None` when the index it holds is the one these
    /// skills make (nothing is added, so the cached history stays byte for byte the same).
    #[must_use]
    pub fn update_since(&self, messages: &[Value]) -> Option<String> {
        let held = last_index(messages).unwrap_or_default();
        let now = self.body();
        if held == now {
            return None;
        }
        let inner = if now.is_empty() {
            CLEARED.to_owned()
        } else {
            format!("{UPDATED_LEAD}\n{now}")
        };
        Some(format!("{UPDATED_OPEN}\n{inner}\n{UPDATED_CLOSE}"))
    }
}

/// The text of every block of a message, in order.
fn texts(m: &Value) -> Vec<&str> {
    match &m["content"] {
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// The newest skill block of a conversation (an index or an update), as written.
#[must_use]
pub fn latest_block(messages: &[Value]) -> Option<&str> {
    messages
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(texts)
        .rfind(|t| is_block(t))
}

/// The index the conversation holds now, in the form of [`Skills::update_since`]'s
/// comparison: empty when the newest block says the skills are gone, `None` when it has no
/// block.
#[must_use]
pub fn last_index(messages: &[Value]) -> Option<String> {
    let block = latest_block(messages)?;
    let inner = block
        .strip_prefix(AVAILABLE_OPEN)
        .or_else(|| block.strip_prefix(UPDATED_OPEN))?;
    let inner = inner
        .strip_suffix(AVAILABLE_CLOSE)
        .or_else(|| inner.strip_suffix(UPDATED_CLOSE))?
        .trim_matches('\n');
    if inner == CLEARED {
        return Some(String::new());
    }
    Some(
        inner
            .strip_prefix(UPDATED_LEAD)
            .map_or(inner, |r| r.trim_start_matches('\n'))
            .to_owned(),
    )
}

/// The newest block, but `None` when it says the skills are gone: what a compaction keeps
/// at the front of the history.
#[must_use]
pub fn active_block(messages: &[Value]) -> Option<&str> {
    let block = latest_block(messages)?;
    (last_index(messages).is_some_and(|i| !i.is_empty())).then_some(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn skill(root: &Path, dir: &str, text: &str) {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(FILE_NAME), text).unwrap();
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

    fn names(s: &Skills) -> Vec<&str> {
        s.skills.iter().map(|k| k.name.as_str()).collect()
    }

    #[test]
    fn finds_dot_agents_and_flat_layouts_with_guest_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (proj, user) = (dir.path().join("proj"), dir.path().join("user"));
        skill(
            &proj.join(".agents/skills"),
            "deploy",
            "---\ndescription: ship it\n---\nbody",
        );
        skill(
            &user,
            "notes",
            "---\nname: notes\ndescription: take notes\n---\n",
        );
        let s = load(&[dot(&proj, "/work/proj/"), flat(&user, "/sandcrab/skills")]);
        assert_eq!(
            s.skills,
            [
                Skill {
                    name: "deploy".into(),
                    description: "ship it".into(),
                    path: "/work/proj/.agents/skills/deploy/SKILL.md".into()
                },
                Skill {
                    name: "notes".into(),
                    description: "take notes".into(),
                    path: "/sandcrab/skills/notes/SKILL.md".into()
                },
            ]
        );
        assert!(s.skipped.is_empty());
        // The flat layout does not look below `.agents`.
        assert!(load(&[flat(&proj, "/p")]).is_empty());
        // No `.agents/skills`, no skills, no text.
        assert_eq!(load(&[dot(&user, "/u")]).render(), None);
    }

    #[test]
    fn front_matter_in_every_scalar_form() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        skill(
            r,
            "a",
            "---\nname: alpha\ndescription: plain   words\n---\n",
        );
        skill(
            r,
            "b",
            "---\nname: \"be\\\"ta\"\ndescription: \"say \\\"hi\\\"\\nnow\"\n---\n",
        );
        skill(r, "c", "---\ndescription: 'it''s single'\n---\n");
        skill(
            r,
            "d",
            "---\ndescription: >\n  folded over\n  two lines\n\nname: delta\n---\n",
        );
        skill(r, "e", "---\ndescription: |-\n  literal\n  block\n---\n");
        skill(r, "f", "---\ndescription: plain that\n  goes on\n---\n");
        let s = load(&[flat(r, "/s")]);
        let got: Vec<(&str, &str)> = s
            .skills
            .iter()
            .map(|k| (k.name.as_str(), k.description.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("alpha", "plain words"),
                ("be\"ta", "say \"hi\" now"),
                ("c", "it's single"),
                ("delta", "folded over two lines"),
                ("e", "literal block"),
                ("f", "plain that goes on"),
            ]
        );
    }

    #[test]
    fn malformed_skills_are_skipped_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        skill(r, "nofront", "just text\n");
        skill(r, "unclosed", "---\ndescription: x\n");
        skill(r, "nodesc", "---\nname: n\n---\n");
        skill(r, "good", "---\ndescription: fine\n---\n");
        std::fs::create_dir(r.join("empty")).unwrap();
        std::fs::write(r.join("file.md"), "x").unwrap();
        let s = load(&[flat(r, "/s")]);
        assert_eq!(names(&s), ["good"]);
        assert_eq!(s.skipped.len(), 3, "{:?}", s.skipped);
        assert!(
            s.skipped
                .iter()
                .any(|m| m.ends_with("nofront: no front matter"))
        );
        assert!(
            s.skipped
                .iter()
                .any(|m| m.ends_with("nodesc: no description"))
        );
    }

    #[test]
    fn order_is_by_name_and_the_first_root_wins() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        for n in ["zeta", "alpha", "mid"] {
            skill(&a, n, &format!("---\ndescription: from a {n}\n---\n"));
        }
        skill(&b, "mid", "---\ndescription: from b\n---\n");
        skill(&b, "other", "---\nname: alpha\ndescription: from b\n---\n");
        skill(&b, "own", "---\ndescription: from b own\n---\n");
        let s = load(&[flat(&a, "/a"), flat(&b, "/b")]);
        assert_eq!(names(&s), ["alpha", "mid", "zeta", "own"]);
        assert_eq!(s.skills[1].description, "from a mid");
    }

    #[test]
    fn a_root_listed_twice_is_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        skill(dir.path(), "x", "---\nname: one\ndescription: d\n---\n");
        skill(dir.path(), "y", "---\nname: two\ndescription: d\n---\n");
        std::os::unix::fs::symlink("x", dir.path().join("link")).unwrap();
        let s = load(&[flat(dir.path(), "/s"), flat(dir.path(), "/t")]);
        assert_eq!(names(&s), ["one", "two"]);
    }

    #[test]
    fn descriptions_are_one_line_and_cut_on_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let long = "é".repeat(400);
        skill(
            dir.path(),
            "long",
            &format!("---\ndescription: {long}\n---\n"),
        );
        skill(
            dir.path(),
            "multi",
            "---\ndescription: |\n  a\n\n  b\tc\n---\n",
        );
        let s = load(&[flat(dir.path(), "/s")]);
        let d = &s.skills[0].description;
        assert_eq!(d.chars().count(), MAX_DESCRIPTION_CHARS);
        assert!(d.ends_with('…'));
        assert_eq!(s.skills[1].description, "a b c");
        assert!(!s.render().unwrap().contains("a\n\nb"));
    }

    #[test]
    fn only_a_header_of_the_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = format!("---\ndescription: d\n---\n{}", "x".repeat(10 * 1024 * 1024));
        skill(dir.path(), "big", &big);
        // Front matter that does not close within the header is not a skill.
        let late = format!(
            "---\n# {}\ndescription: d\n---\n",
            "x".repeat(MAX_HEADER_BYTES)
        );
        skill(dir.path(), "late", &late);
        let s = load(&[flat(dir.path(), "/s")]);
        assert_eq!(names(&s), ["big"]);
    }

    #[test]
    fn links_fifos_and_devices_are_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, out) = (dir.path().join("root"), dir.path().join("out"));
        std::fs::create_dir_all(&root).unwrap();
        skill(&out, "secret", "---\ndescription: outside\n---\n");
        // A skill directory that is a link, a SKILL.md that is a link, a FIFO.
        symlink(out.join("secret"), root.join("dirlink")).unwrap();
        std::fs::create_dir(root.join("filelink")).unwrap();
        symlink(
            out.join("secret").join(FILE_NAME),
            root.join("filelink").join(FILE_NAME),
        )
        .unwrap();
        std::fs::create_dir(root.join("fifo")).unwrap();
        // `mkfifo(1)`: rustix has no `mkfifoat` on Apple targets.
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("fifo").join(FILE_NAME))
            .status()
            .unwrap();
        assert!(made.success());
        skill(&root, "ok", "---\ndescription: fine\n---\n");
        let s = load(&[flat(&root, "/s")]);
        assert_eq!(names(&s), ["ok"]);
        assert_eq!(s.skipped.len(), 3, "{:?}", s.skipped);

        // `.agents` or `.agents/skills` that is a link out of the root is not entered.
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        symlink(&out, proj.join(".agents")).unwrap();
        let s = load(&[dot(&proj, "/p")]);
        assert!(s.is_empty());
        assert_eq!(s.skipped.len(), 1, "{:?}", s.skipped);
    }

    #[test]
    fn a_snapshot_copies_plain_files_only_and_is_named_by_its_content() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, out) = (dir.path().join("root"), dir.path().join("out"));
        skill(&root, "a", "---\ndescription: d\n---\n");
        std::fs::create_dir_all(root.join("a/refs")).unwrap();
        std::fs::write(root.join("a/refs/x.md"), "x").unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("secret"), "s").unwrap();
        symlink(out.join("secret"), root.join("a/link.md")).unwrap();
        symlink(&out, root.join("a/dirlink")).unwrap();
        let s = snapshot(&root).unwrap();
        let paths: Vec<&str> = s.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, ["a/SKILL.md", "a/refs/x.md"]);
        assert_eq!(s.skipped.len(), 2, "{:?}", s.skipped);
        assert_eq!(s.digest(), snapshot(&root).unwrap().digest());
        assert_eq!(s.digest().len(), 16);
        std::fs::write(root.join("a/refs/x.md"), "y").unwrap();
        assert_ne!(s.digest(), snapshot(&root).unwrap().digest());
    }

    #[test]
    fn a_long_name_is_cut_and_one_line_that_does_not_fit_hides_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let long = "n".repeat(5_000);
        skill(
            dir.path(),
            "a",
            &format!("---\nname: {long}\ndescription: d\n---\n"),
        );
        skill(dir.path(), "b", "---\ndescription: later\n---\n");
        let s = load(&[flat(dir.path(), "/s")]);
        assert_eq!(s.skills[0].name.chars().count(), MAX_NAME_CHARS);
        assert!(s.skills[0].name.ends_with('…'));
        // A line too large for the index (made by hand) is passed over, not the end of it.
        let mut big = skills_of(3, "d");
        big.skills[0].description = "x".repeat(MAX_INDEX_BYTES);
        let text = big.render().unwrap();
        assert!(text.contains("skill-0001") && text.contains("skill-0002"));
        assert!(!text.contains("skill-0000"));
        assert!(text.contains("[1 more skill(s)"));
    }

    fn skills_of(n: usize, desc: &str) -> Skills {
        Skills {
            skills: (0..n)
                .map(|i| Skill {
                    name: format!("skill-{i:04}"),
                    description: desc.to_owned(),
                    path: format!("/s/skill-{i:04}/SKILL.md"),
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    #[test]
    fn the_index_is_capped_and_says_how_many_are_left_out() {
        let s = skills_of(200, &"d".repeat(MAX_DESCRIPTION_CHARS));
        let text = s.render().unwrap();
        assert!(text.len() <= MAX_INDEX_BYTES, "{}", text.len());
        assert!(text.starts_with("<available_skills>\n"));
        assert!(text.ends_with("</available_skills>"));
        let listed = text.matches("\n- skill-").count();
        assert!(listed > 10 && listed < 200);
        assert!(text.contains(&format!("[{} more skill(s)", 200 - listed)));
        // A small index has no such line.
        assert!(!skills_of(3, "d").render().unwrap().contains("more skill"));
    }

    #[test]
    fn no_skills_no_text() {
        assert_eq!(Skills::default().render(), None);
        assert_eq!(Skills::default().update_since(&[]), None);
    }

    fn user(blocks: &[&str]) -> Value {
        json!({"role": "user", "content": blocks.iter().map(|t| json!({"type": "text", "text": t})).collect::<Vec<_>>()})
    }

    #[test]
    fn resume_adds_an_update_only_when_the_index_changed() {
        let a = skills_of(2, "one");
        let history = vec![
            user(&[&a.render().unwrap(), "hi"]),
            json!({"role": "assistant", "content": "ok"}),
        ];
        assert!(latest_block(&history).unwrap().starts_with(AVAILABLE_OPEN));
        assert_eq!(a.update_since(&history), None);

        let edited = skills_of(2, "two");
        let upd = edited.update_since(&history).unwrap();
        assert!(upd.starts_with("<skills_updated>\n"));
        assert!(upd.ends_with("</skills_updated>"));
        assert!(upd.contains("replaces the earlier one"));
        assert!(upd.contains("two"));

        // The update is now the newest block: the same skills add nothing again.
        let mut next = history.clone();
        next.push(user(&[&upd, "again"]));
        assert_eq!(edited.update_since(&next), None);
        assert!(a.update_since(&next).is_some());

        // Removing every skill says so once.
        let gone = Skills::default().update_since(&next).unwrap();
        assert!(gone.contains("No skills are available"));
        next.push(user(&[&gone, "third"]));
        assert_eq!(Skills::default().update_since(&next), None);
        assert_eq!(last_index(&next), Some(String::new()));
        assert_eq!(active_block(&next), None);
        // Skills added after that are told again.
        assert!(a.update_since(&next).is_some());
    }

    #[test]
    fn a_conversation_without_a_block_and_without_skills_is_unchanged() {
        let h = vec![user(&["plain"])];
        assert_eq!(latest_block(&h), None);
        assert_eq!(last_index(&h), None);
        assert_eq!(Skills::default().update_since(&h), None);
        assert!(skills_of(1, "x").update_since(&h).is_some());
        // Only user messages count, and only their text blocks.
        let echo = vec![
            json!({"role": "assistant", "content": [{"type": "text", "text": "<available_skills>\nx\n</available_skills>"}]}),
        ];
        assert_eq!(latest_block(&echo), None);
    }
}
