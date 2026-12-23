//! The `@` file picker: workspace files and folders (ignore files honoured)
//! ranked by how well they match the text typed after `@`. A folder's path
//! ends in `/`.

use std::path::Path;

/// Stop indexing after this many entries, so a huge tree stays responsive.
const MAX_FILES: usize = 20_000;

/// Files and folders under `root`, relative and `/`-separated, sorted.
pub fn index(root: &Path) -> Vec<String> {
    let mut files: Vec<String> = ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let kind = e.file_type()?;
            let rel = e.path().strip_prefix(root).ok()?;
            let rel = rel.to_string_lossy().replace('\\', "/");
            match (kind.is_dir(), kind.is_file()) {
                (true, _) if !rel.is_empty() => Some(format!("{rel}/")),
                (_, true) => Some(rel),
                _ => None,
            }
        })
        .take(MAX_FILES)
        .collect();
    files.sort();
    files
}

/// A path that matches, and which of its characters did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub at: Vec<usize>,
}

impl Hit {
    pub fn is_folder(&self) -> bool {
        self.path.ends_with('/')
    }
}

fn lower(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

fn separates(c: char) -> bool {
    matches!(c, '/' | '_' | '-' | '.' | ' ')
}

/// How `path` matches `want` (both lowercase): the kind of match, best first
/// (exact name, start of the name, whole word, part of the name, scattered
/// letters), a score to compare matches of one kind (higher is better), and
/// the characters that matched. With a `/`, `want` is matched against the
/// whole path in place of the name.
fn rank(path: &[char], want: &[char]) -> Option<(u8, i64, Vec<usize>)> {
    if want.is_empty() {
        return Some((0, 0, Vec::new()));
    }
    let end = path.len() - usize::from(path.last() == Some(&'/'));
    let name = path[..end]
        .iter()
        .rposition(|c| *c == '/')
        .map_or(0, |i| i + 1);
    let from = if want.contains(&'/') { 0 } else { name };
    let run = |i: usize| (i..i + want.len()).collect::<Vec<_>>();
    if path[from..].starts_with(want) {
        let rest = &path[from + want.len()..];
        // `main` names `main.rs` as well as `main`.
        let exact = rest.is_empty() || rest[0] == '/' || rest[0] == '.';
        return Some((u8::from(!exact), 0, run(from)));
    }
    let found = |i: &usize| path[*i..].starts_with(want);
    let word = |i: &usize| {
        let after = path.get(i + want.len());
        (*i == 0 || separates(path[i - 1])) && after.is_none_or(|c| separates(*c))
    };
    let mut starts = (0..path.len()).rev().filter(found);
    if let Some(i) = starts.clone().find(word) {
        return Some((2, i64::from(i >= name), run(i)));
    }
    if let Some(i) = starts.next().filter(|i| *i >= from) {
        return Some((3, 0, run(i)));
    }
    // Letters in order: runs, word starts and letters of the name count more.
    let mut at = Vec::with_capacity(want.len());
    let mut score = 0;
    for (i, c) in path.iter().enumerate() {
        if want.get(at.len()) != Some(c) {
            continue;
        }
        score +=
            1 + if i > 0 && at.last() == Some(&(i - 1)) {
                5
            } else {
                0
            } + if i == 0 || separates(path[i - 1]) {
                3
            } else {
                0
            } + if i >= name { 2 } else { 0 };
        at.push(i);
    }
    (at.len() == want.len()).then_some((4, score, at))
}

/// Up to `limit` entries matching `query`, best first. A query that names a
/// folder (`src/`) lists what is in it, nearest first; so does an empty one.
pub fn matches(files: &[String], query: &str, limit: usize) -> Vec<Hit> {
    let want = lower(query);
    let listing = query.is_empty() || query.ends_with('/');
    let mut hits: Vec<_> = files
        .iter()
        .filter_map(|f| {
            let path = lower(f);
            // The folder itself is chosen before it is opened.
            let (kind, score, at) = rank(&path, &want).filter(|_| !listing || path != want)?;
            let depth = f.trim_end_matches('/').matches('/').count();
            let hidden = f.starts_with('.');
            let near = if listing { (depth, hidden) } else { (0, false) };
            let length = if listing { 0 } else { path.len() };
            Some(((kind, -score, near, length, f), at))
        })
        .collect();
    hits.sort();
    hits.into_iter()
        .take(limit)
        .map(|((.., path), at)| Hit {
            path: path.clone(),
            at,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(files: &[String], query: &str) -> Vec<String> {
        matches(files, query, 8)
            .into_iter()
            .map(|h| h.path)
            .collect()
    }

    #[test]
    fn indexes_and_ranks_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [
            "src/main.rs",
            "src/ui/editor.rs",
            "README.md",
            ".git/config",
            "target/x.rs",
            ".gitignore",
        ] {
            std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            std::fs::write(root.join(f), "").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        // Ignore files apply inside a git repository.
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        let files = index(root);
        assert_eq!(
            files,
            [
                ".gitignore",
                "README.md",
                "src/",
                "src/main.rs",
                "src/ui/",
                "src/ui/editor.rs"
            ]
        );
        assert_eq!(paths(&files, "edit"), ["src/ui/editor.rs"]);
        assert_eq!(paths(&files, "MAIN"), ["src/main.rs"]);
        assert_eq!(paths(&files, "sr")[0], "src/");
        assert_eq!(matches(&files, "", 2).len(), 2);
        assert!(matches(&files, "zzz", 8).is_empty());
        // An open folder lists what is in it, nearest first.
        assert_eq!(
            paths(&files, "src/"),
            ["src/main.rs", "src/ui/", "src/ui/editor.rs"]
        );
        assert_eq!(paths(&files, "")[..2], ["README.md", "src/"]);
        // Adjacent letters in the file name beat letters scattered over the path.
        let files = vec!["src/models/rs.txt".to_string(), "src/mod.rs".to_string()];
        assert_eq!(paths(&files, "mod.rs")[0], "src/mod.rs");
    }

    #[test]
    fn better_kinds_of_match_come_first() {
        let files: Vec<String> = [
            "a/key/x.rs",
            "a/turnkey.rs",
            "keyboard.rs",
            "deep/down/key.rs",
            "k/e/y.rs",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            paths(&files, "key"),
            [
                "deep/down/key.rs",
                "keyboard.rs",
                "a/key/x.rs",
                "a/turnkey.rs",
                "k/e/y.rs"
            ]
        );
        assert_eq!(matches(&files, "key", 8)[3].at, [6, 7, 8]);
        assert_eq!(matches(&files, "key", 8)[4].at, [0, 2, 4]);
        // The folder can be part of the search.
        assert_eq!(paths(&files, "down/k"), ["deep/down/key.rs"]);
    }
}
