//! What the agent works on: a deterministic fixture project written into the session's
//! directory, and the scripted tasks the fake model plays through it.
//!
//! Every prompt carries a `[task N]` marker and every tool call id `toolu_bench_N_K`, so
//! that the fake model can tell from any request (also after a compaction) where in the
//! script it is.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use crate::rng::Rng;

/// One tool call the model makes.
#[derive(Debug, Clone)]
pub struct Call {
    pub tool: &'static str,
    pub input: Value,
}

/// One user prompt: the calls the model makes for it, one per response, then its answer.
#[derive(Debug, Clone)]
pub struct Turn {
    pub prompt: String,
    pub calls: Vec<Call>,
    pub answer: String,
}

/// A scripted task.
#[derive(Debug, Clone)]
pub struct Script {
    pub name: &'static str,
    pub turns: Vec<Turn>,
}

fn call(tool: &'static str, input: Value) -> Call {
    Call { tool, input }
}

/// The task marker of turn `n`, as it appears in its prompt.
#[must_use]
pub fn marker(n: usize) -> String {
    format!("[task {n}]")
}

/// The tool use id of call `k` of turn `n`.
#[must_use]
pub fn call_id(n: usize, k: usize) -> String {
    format!("toolu_bench_{n}_{k}")
}

/// Fixture modules `src/mod_00.rs` ...
pub const MODULES: usize = 50;
/// Size of `logs/big.log`.
pub const BIG_LOG_BYTES: usize = 1 << 20;
/// `seq 1 SEQ_N` in the large-output task.
pub const SEQ_N: usize = 200_000;
/// Size of each `src/mod_NN.rs` (about 4.5k o200k tokens).
pub const MODULE_BYTES: usize = 16 * 1024;

/// Write the fixture project under `root`.
pub fn write_fixtures(root: &Path) -> std::io::Result<()> {
    let src = root.join("src");
    std::fs::create_dir_all(&src)?;
    std::fs::create_dir_all(root.join("logs"))?;
    let mut rng = Rng::new(0x00C0_FFEE);
    for i in 0..MODULES {
        std::fs::write(
            src.join(format!("mod_{i:02}.rs")),
            module(&mut rng, i, MODULE_BYTES),
        )?;
    }
    std::fs::write(src.join("parser.rs"), PARSER)?;
    std::fs::write(root.join("run_tests.sh"), RUN_TESTS)?;
    std::fs::write(
        root.join("README.md"),
        "# fixture\n\nA small parser crate the bench agent works on.\n",
    )?;
    std::fs::write(root.join("logs/big.log"), big_log(&mut rng, BIG_LOG_BYTES))?;
    Ok(())
}

const VERBS: [&str; 10] = [
    "parse", "load", "render", "check", "merge", "split", "encode", "decode", "index", "flush",
];
const NOUNS: [&str; 10] = [
    "header", "record", "batch", "frame", "token", "entry", "chunk", "packet", "range", "block",
];
const TYPES: [&str; 6] = ["Input", "Frame", "Buffer", "Record", "Batch", "Table"];
const FIELDS: [&str; 6] = ["len", "offset", "weight", "count", "stamp", "size"];

/// Rust-like source of about `bytes` bytes: documented functions with loops, errors and
/// arithmetic, so that it tokenizes like real code.
fn module(rng: &mut Rng, i: usize, bytes: usize) -> String {
    let mut s = format!(
        "//! Module {i}: generated fixture code for the agent bench.\n\nuse crate::error::Error;\n\n"
    );
    let mut j = 0;
    while s.len() < bytes {
        let (v, n) = (VERBS[rng.below(VERBS.len())], NOUNS[rng.below(NOUNS.len())]);
        let (t, t2) = (TYPES[rng.below(TYPES.len())], TYPES[rng.below(TYPES.len())]);
        let f = FIELDS[rng.below(FIELDS.len())];
        let k = 2 + rng.below(97);
        let _ = write!(
            s,
            "/// {v_cap}s every {n} of `input` up to `limit`, scaling `{f}` by {k}.\n\
             ///\n\
             /// Fails with [`Error::TooLarge`] when an item's `{f}` exceeds the limit.\n\
             pub fn {v}_{n}_{i}_{j}(input: &{t}, limit: usize) -> Result<{t2}, Error> {{\n\
             \x20   let mut out = Vec::with_capacity(input.items.len().min(limit));\n\
             \x20   for (idx, item) in input.items.iter().enumerate().take(limit) {{\n\
             \x20       if item.{f} > limit as u64 {{\n\
             \x20           return Err(Error::TooLarge {{ idx, value: item.{f} }});\n\
             \x20       }}\n\
             \x20       out.push(item.{f}.saturating_mul({k}));\n\
             \x20   }}\n\
             \x20   Ok({t2}::from(out))\n\
             }}\n\n",
            v_cap = capitalize(v),
        );
        j += 1;
    }
    s
}

fn capitalize(w: &str) -> String {
    let mut c = w.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// A service log of about `bytes` bytes, one request per line, some of them errors.
fn big_log(rng: &mut Rng, bytes: usize) -> String {
    let mut s = String::with_capacity(bytes + 256);
    let mut n = 0u64;
    while s.len() < bytes {
        let (level, status) = if rng.below(20) == 0 {
            ("ERROR", 500)
        } else {
            ("INFO ", 200)
        };
        let _ = writeln!(
            s,
            "2026-12-08T12:{:02}:{:02}.{:03}Z {level} worker-{} request id={:016x} path=/api/v1/items/{} status={status} ms={}",
            (n / 60_000) % 60,
            (n / 1000) % 60,
            n % 1000,
            rng.below(8),
            rng.next_u64(),
            rng.below(100_000),
            1 + rng.below(400),
        );
        n += 1;
    }
    s.truncate(bytes);
    s
}

const PARSER: &str = r#"//! A tiny header parser.

/// A parsed `Key: value` header.
#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    pub key: String,
    pub value: String,
}

/// Parses one `Key: value` line. The key is trimmed; so is the value.
pub fn parse_header(line: &str) -> Option<Header> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    Some(Header {
        key: key.to_owned(),
        value: value.to_owned(),
    })
}

/// Parses every header line of `text`, skipping blank lines.
pub fn parse_headers(text: &str) -> Vec<Header> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(parse_header)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_the_value() {
        assert_eq!(parse_header("Host:  example.org ").unwrap().value, "example.org");
    }

    #[test]
    fn needs_a_key() {
        assert!(parse_header(": nothing").is_none());
    }
}
"#;

const RUN_TESTS: &str = r#"#!/bin/sh
# Stand-in for `cargo test`: prints what a small test run prints.
echo "   Compiling fixture v0.1.0 (/work)"
echo "    Finished test profile [unoptimized + debuginfo] target(s) in 1.84s"
echo "     Running unittests src/lib.rs (target/debug/deps/fixture-3f2a)"
echo ""
echo "running 2 tests"
if grep -q 'value: value.trim()' src/parser.rs; then
  echo "test tests::needs_a_key ... ok"
  echo "test tests::trims_the_value ... ok"
  echo ""
  echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
else
  echo "test tests::needs_a_key ... ok"
  echo "test tests::trims_the_value ... FAILED"
  echo ""
  echo "failures:"
  echo ""
  echo "---- tests::trims_the_value stdout ----"
  echo "thread 'tests::trims_the_value' panicked at src/parser.rs:38:9:"
  echo "assertion \`left == right\` failed"
  echo "  left: \"  example.org \""
  echo " right: \"example.org\""
  echo ""
  echo "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out"
  exit 101
fi
"#;

/// A plausible final answer of about `bytes` bytes.
fn answer(n: usize, what: &str, bytes: usize) -> String {
    let mut s = format!("Done with task {n}: {what}.");
    let filler = " I checked the result against the files in the workspace and nothing else needed to change.";
    while s.len() + filler.len() <= bytes {
        s.push_str(filler);
    }
    s
}

/// The typical task: find and fix a small bug, run the tests (5 tool calls).
#[must_use]
pub fn typical() -> Script {
    Script {
        name: "typical",
        turns: vec![Turn {
            prompt: format!(
                "{} The header parser keeps the spaces around values. Find the bug, fix it and run ./run_tests.sh.",
                marker(0)
            ),
            calls: vec![
                call("list_dir", json!({"path": ".", "depth": 2})),
                call("grep", json!({"pattern": "fn parse_header", "root": "src"})),
                call("file_read", json!({"path": "src/parser.rs"})),
                call(
                    "file_edit",
                    json!({
                        "path": "src/parser.rs",
                        "old_string": "value: value.to_owned(),",
                        "new_string": "value: value.trim().to_owned(),",
                    }),
                ),
                call("bash", json!({"command": "sh run_tests.sh"})),
            ],
            answer: answer(
                0,
                "`parse_header` now trims the value; both tests pass",
                400,
            ),
        }],
    }
}

/// The large-output task: four calls whose raw output is far larger than a tool result
/// may be (a 1 MiB log read twice, a 1.3 MB `seq`, a grep with about 440 matching lines).
#[must_use]
pub fn large_output() -> Script {
    Script {
        name: "large-output",
        turns: vec![Turn {
            prompt: format!(
                "{} The service log is in logs/big.log. Show me what is in it and how many requests failed.",
                marker(0)
            ),
            calls: vec![
                call("bash", json!({"command": "cat logs/big.log"})),
                call("file_read", json!({"path": "logs/big.log"})),
                call("grep", json!({"pattern": "ERROR", "root": "logs"})),
                call("bash", json!({"command": format!("seq 1 {SEQ_N}")})),
            ],
            answer: answer(0, "about 5% of the requests failed with status 500", 400),
        }],
    }
}

/// The long session: `turns` prompts, one tool call each: mostly reads of a 16 KiB module,
/// with a search and a shell command in between.
#[must_use]
pub fn long_session(turns: usize) -> Script {
    let turns = (0..turns)
        .map(|n| {
            let module = format!("src/mod_{:02}.rs", n % MODULES);
            let (prompt, c) = match n % 5 {
                3 => (
                    format!("{} List the functions of module {}.", marker(n), n % MODULES),
                    call("grep", json!({"pattern": format!("fn [a-z]+_[a-z]+_{}_[0-9]+\\(", n % MODULES), "root": "src"})),
                ),
                4 => (
                    format!("{} How big are the modules now?", marker(n)),
                    call("bash", json!({"command": format!("wc -l src/mod_{:02}.rs src/parser.rs", n % MODULES)})),
                ),
                _ => (
                    format!("{} Read {module} and tell me what it does.", marker(n)),
                    call("file_read", json!({"path": module})),
                ),
            };
            Turn {
                prompt,
                calls: vec![c],
                answer: answer(n, "here is what I found", 300),
            }
        })
        .collect();
    Script {
        name: "long-session",
        turns,
    }
}

/// A one-prompt script with no tool call: the request that measures the fixed prefix.
#[must_use]
pub fn hello() -> Script {
    Script {
        name: "prefix",
        turns: vec![Turn {
            prompt: format!("{} Say hello.", marker(0)),
            calls: Vec::new(),
            answer: "Hello.".into(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_are_deterministic_and_sized() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_fixtures(a.path()).unwrap();
        write_fixtures(b.path()).unwrap();
        for f in [
            "src/mod_00.rs",
            "src/mod_49.rs",
            "logs/big.log",
            "src/parser.rs",
        ] {
            let (x, y) = (
                std::fs::read(a.path().join(f)).unwrap(),
                std::fs::read(b.path().join(f)).unwrap(),
            );
            assert_eq!(x, y, "{f} differs between two runs");
        }
        let m = std::fs::metadata(a.path().join("src/mod_07.rs"))
            .unwrap()
            .len() as usize;
        assert!((MODULE_BYTES..MODULE_BYTES + 1024).contains(&m), "{m}");
        let log = std::fs::read_to_string(a.path().join("logs/big.log")).unwrap();
        assert_eq!(log.len(), BIG_LOG_BYTES);
        assert!(log.lines().filter(|l| l.contains("ERROR")).count() > 300);
    }

    #[test]
    fn the_fixed_parser_is_what_the_test_script_checks() {
        let edit = &typical().turns[0].calls[3].input;
        let fixed = PARSER.replace(
            edit["old_string"].as_str().unwrap(),
            edit["new_string"].as_str().unwrap(),
        );
        assert_ne!(fixed, PARSER);
        assert!(fixed.contains("value: value.trim()"));
        assert!(RUN_TESTS.contains("value: value.trim()"));
    }

    #[test]
    fn long_session_has_one_marked_prompt_per_turn() {
        let s = long_session(50);
        assert_eq!(s.turns.len(), 50);
        for (n, t) in s.turns.iter().enumerate() {
            assert!(t.prompt.starts_with(&marker(n)));
            assert_eq!(t.calls.len(), 1);
        }
        let reads = s
            .turns
            .iter()
            .filter(|t| t.calls[0].tool == "file_read")
            .count();
        assert_eq!(reads, 30);
    }
}
