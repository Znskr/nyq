//! Shared argv parsing for file-manipulation utilities.
//!
//! GNU utilities accept bundled short options and unambiguous long-option
//! abbreviations. Permission review and provenance propagation both need the
//! same argv model: diverging from the real parser either approves a write the
//! reviewer did not mean to cover or loses track of copied bytes.

#[derive(Clone, Copy)]
pub(crate) struct FileCommandSpec {
    pub long_bool: &'static [&'static str],
    pub long_value: &'static [&'static str],
    pub long_path: &'static [&'static str],
    pub short_bool: &'static [u8],
    pub short_value: &'static [u8],
    pub short_path: &'static [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileOption {
    Long(&'static str),
    Short(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileValueKind {
    Value,
    Path,
}

#[derive(Default)]
pub(crate) struct ParsedFileCommand<'a> {
    operands: Vec<&'a str>,
    bools: Vec<FileOption>,
    values: Vec<(FileOption, &'a str, FileValueKind)>,
}

impl<'a> ParsedFileCommand<'a> {
    pub(crate) fn operands(&self) -> &[&'a str] {
        &self.operands
    }

    pub(crate) fn has_bool_long(&self, name: &str) -> bool {
        self.bools
            .iter()
            .any(|option| matches!(option, FileOption::Long(long) if *long == name))
    }

    pub(crate) fn has_bool_short(&self, option: u8) -> bool {
        self.bools.contains(&FileOption::Short(option))
    }

    pub(crate) fn has_path_value_short(&self, option: u8) -> bool {
        self.values
            .iter()
            .any(|(opt, _, kind)| *kind == FileValueKind::Path && *opt == FileOption::Short(option))
    }

    pub(crate) fn path_values(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.values
            .iter()
            .filter_map(|(_, value, kind)| (*kind == FileValueKind::Path).then_some(*value))
    }

    /// The effective `--target-directory`/`-t` value for the coreutils-style
    /// file utilities. As with repeated singular GNU options, the last one wins.
    pub(crate) fn target_directory(&self) -> Option<&'a str> {
        self.values
            .iter()
            .filter(|(option, _, _)| {
                matches!(
                    option,
                    FileOption::Long("target-directory") | FileOption::Short(b't')
                )
            })
            .last()
            .map(|(_, value, _)| *value)
    }
}

#[derive(Clone, Copy)]
enum LongKind {
    Bool,
    Value,
    Path,
}

fn resolve_long(spec: FileCommandSpec, name: &str) -> Option<(&'static str, LongKind)> {
    if name.is_empty() {
        return None;
    }
    for (kind, options) in [
        (LongKind::Bool, spec.long_bool),
        (LongKind::Value, spec.long_value),
        (LongKind::Path, spec.long_path),
    ] {
        if let Some(exact) = options.iter().find(|option| **option == name) {
            return Some((*exact, kind));
        }
    }

    // GNU getopt_long accepts any non-empty unambiguous prefix of a known long
    // option. Exact matches were handled first so one option being a prefix of
    // another does not make its full spelling ambiguous.
    let mut found = None;
    for (kind, options) in [
        (LongKind::Bool, spec.long_bool),
        (LongKind::Value, spec.long_value),
        (LongKind::Path, spec.long_path),
    ] {
        for option in options {
            if option.starts_with(name) {
                if found.is_some() {
                    return None;
                }
                found = Some((*option, kind));
            }
        }
    }
    found
}

fn flag_word(w: &str) -> bool {
    w.starts_with('-') && w.len() > 1
}

/// Parse `args` (the words after argv[0]) using the same small subset model as
/// permission review, including GNU's clustered short options and unique long
/// prefixes. Unknown, ambiguous or malformed options return None rather than a
/// partial parse.
pub(crate) fn parse_file_command<'a>(
    args: &[&'a str],
    spec: FileCommandSpec,
) -> Option<ParsedFileCommand<'a>> {
    let mut out = ParsedFileCommand::default();
    let mut past_dd = false;
    let mut i = 0;
    while i < args.len() {
        let w = args[i];
        if past_dd {
            out.operands.push(w);
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            let Some((canonical, kind)) = resolve_long(spec, name) else {
                return None;
            };
            match kind {
                LongKind::Bool => {
                    if attached.is_some() {
                        return None;
                    }
                    out.bools.push(FileOption::Long(canonical));
                }
                LongKind::Value | LongKind::Path => {
                    let value = if let Some(value) = attached {
                        value
                    } else {
                        let Some(value) = args.get(i + 1).copied() else {
                            return None;
                        };
                        i += 1;
                        value
                    };
                    let kind = match kind {
                        LongKind::Value => FileValueKind::Value,
                        LongKind::Path => FileValueKind::Path,
                        LongKind::Bool => unreachable!(),
                    };
                    out.values.push((FileOption::Long(canonical), value, kind));
                }
            }
        } else if flag_word(w) {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                let option = bytes[j];
                if spec.short_bool.contains(&option) {
                    out.bools.push(FileOption::Short(option));
                    j += 1;
                    continue;
                }
                let kind = if spec.short_value.contains(&option) {
                    FileValueKind::Value
                } else if spec.short_path.contains(&option) {
                    FileValueKind::Path
                } else {
                    return None;
                };
                let value = if j + 1 < bytes.len() {
                    &w[j + 1..]
                } else {
                    let Some(value) = args.get(i + 1).copied() else {
                        return None;
                    };
                    i += 1;
                    value
                };
                out.values.push((FileOption::Short(option), value, kind));
                j = bytes.len();
            }
        } else {
            out.operands.push(w);
        }
        i += 1;
    }
    Some(out)
}

pub(crate) fn file_command_spec(base: &str) -> Option<FileCommandSpec> {
    Some(match base {
        "cp" => FileCommandSpec {
            long_bool: &[
                "archive",
                "copy-contents",
                "dereference",
                "force",
                "interactive",
                "link",
                "no-clobber",
                "no-dereference",
                "parents",
                "recursive",
                "remove-destination",
                "strip-trailing-slashes",
                "symbolic-link",
                "update",
                "verbose",
                "one-file-system",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"abdfilnprRsuvxPLH",
            short_value: b"",
            short_path: b"t",
        },
        "mv" => FileCommandSpec {
            long_bool: &[
                "force",
                "interactive",
                "no-clobber",
                "strip-trailing-slashes",
                "update",
                "verbose",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"bfinuvZ",
            short_value: b"",
            short_path: b"t",
        },
        "ln" => FileCommandSpec {
            long_bool: &[
                "force",
                "interactive",
                "logical",
                "no-dereference",
                "physical",
                "relative",
                "symbolic",
                "verbose",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"bfiLnPrsv",
            short_value: b"",
            short_path: b"t",
        },
        "install" => FileCommandSpec {
            long_bool: &[
                "compare",
                "directory",
                "preserve-timestamps",
                "strip",
                "verbose",
            ],
            long_value: &["group", "mode", "owner"],
            long_path: &["target-directory"],
            short_bool: b"bCcDdpTvZ",
            short_value: b"gmo",
            short_path: b"t",
        },
        "rm" => FileCommandSpec {
            long_bool: &[
                "dir",
                "force",
                "interactive",
                "one-file-system",
                "no-preserve-root",
                "preserve-root",
                "recursive",
                "verbose",
            ],
            long_value: &[],
            long_path: &[],
            short_bool: b"dfiIrRv",
            short_value: b"",
            short_path: b"",
        },
        "touch" => FileCommandSpec {
            long_bool: &["no-create", "no-dereference"],
            long_value: &["date", "time"],
            long_path: &["reference"],
            short_bool: b"achm",
            short_value: b"dt",
            short_path: b"r",
        },
        "mkdir" => FileCommandSpec {
            long_bool: &["parents", "verbose"],
            long_value: &["mode"],
            long_path: &[],
            short_bool: b"pvZ",
            short_value: b"m",
            short_path: b"",
        },
        "rmdir" => FileCommandSpec {
            long_bool: &["ignore-fail-on-non-empty", "parents", "verbose"],
            long_value: &[],
            long_path: &[],
            short_bool: b"pv",
            short_value: b"",
            short_path: b"",
        },
        "chmod" => FileCommandSpec {
            long_bool: &[
                "changes",
                "dereference",
                "no-preserve-root",
                "preserve-root",
                "quiet",
                "recursive",
                "silent",
                "verbose",
            ],
            long_value: &[],
            long_path: &["reference"],
            short_bool: b"Rcfhv",
            short_value: b"",
            short_path: b"",
        },
        "chown" | "chgrp" => FileCommandSpec {
            long_bool: &[
                "changes",
                "dereference",
                "no-dereference",
                "no-preserve-root",
                "preserve-root",
                "quiet",
                "recursive",
                "silent",
                "verbose",
            ],
            long_value: &["from"],
            long_path: &["reference"],
            short_bool: b"RcfhvLHP",
            short_value: b"",
            short_path: b"",
        },
        "tee" => FileCommandSpec {
            long_bool: &["append", "ignore-interrupts"],
            long_value: &[],
            long_path: &[],
            short_bool: b"aip",
            short_value: b"",
            short_path: b"",
        },
        "truncate" => FileCommandSpec {
            long_bool: &["no-create"],
            long_value: &["size"],
            long_path: &["reference"],
            short_bool: b"c",
            short_value: b"s",
            short_path: b"r",
        },
        "mkfifo" | "mknod" => FileCommandSpec {
            long_bool: &[],
            long_value: &["mode"],
            long_path: &[],
            short_bool: b"Z",
            short_value: b"m",
            short_path: b"",
        },
        "mktemp" => FileCommandSpec {
            long_bool: &["quiet", "dry-run"],
            long_value: &[],
            long_path: &["tmpdir"],
            short_bool: b"qu",
            short_value: b"",
            short_path: b"p",
        },
        "unzip" => FileCommandSpec {
            long_bool: &["help", "license", "version"],
            long_value: &[],
            long_path: &[],
            short_bool: b"ZltpcfunoqjDKMCvx",
            short_value: b"",
            short_path: b"d",
        },
        "zip" => FileCommandSpec {
            long_bool: &[],
            long_value: &[],
            long_path: &[],
            short_bool: b"qrud9",
            short_value: b"P",
            short_path: b"",
        },
        "rsync" => FileCommandSpec {
            long_bool: &[
                "archive",
                "acls",
                "backup",
                "checksum",
                "copy-links",
                "copy-unsafe-links",
                "delete",
                "dry-run",
                "existing",
                "executability",
                "hard-links",
                "human-readable",
                "ignore-existing",
                "inplace",
                "itemize-changes",
                "links",
                "one-file-system",
                "owner",
                "partial",
                "perms",
                "progress",
                "quiet",
                "recursive",
                "relative",
                "safe-links",
                "sparse",
                "times",
                "update",
                "verbose",
                "whole-file",
                "xattrs",
            ],
            long_value: &[
                "bwlimit",
                "compress-level",
                "contimeout",
                "exclude",
                "include",
                "max-size",
                "min-size",
                "out-format",
                "protocol",
                "timeout",
            ],
            long_path: &[
                "backup-dir",
                "compare-dest",
                "copy-dest",
                "exclude-from",
                "files-from",
                "include-from",
                "link-dest",
                "log-file",
                "partial-dir",
                "temp-dir",
            ],
            short_bool: b"aAbcdDEghHiIkKlLnNoOpPqrRSstuvwxXz",
            short_value: b"",
            short_path: b"T",
        },
        _ => return None,
    })
}
