use crate::{digest, read, storage::Storage};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

pub const LOCK: &str = ".template-engine/lock.json";

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum Input {
    Local {
        path: String,
    },
    Git {
        git: String,
        #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
    },
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    source: Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    schema: u8,
    pub sources: BTreeMap<String, Pin>,
}

impl Lock {
    pub fn empty() -> Self {
        Self {
            schema: 1,
            sources: BTreeMap::new(),
        }
    }

    pub fn load(store: Storage) -> Result<Self> {
        let Some(data) = store.read(LOCK)? else {
            return Ok(Self::empty());
        };
        let lock: Self = serde_json::from_slice(&data).context(LOCK)?;
        ensure!(lock.schema == 1, "unsupported lock schema");
        Ok(lock)
    }

    pub fn save(&self, store: Storage) -> Result<()> {
        let old = store.read(LOCK)?;
        if self.sources.is_empty() && old.is_none() {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        if old.as_ref() != Some(&bytes) {
            let mut file = tempfile::NamedTempFile::new_in(".template-engine")?;
            file.write_all(&store.encode(LOCK, &bytes)?)?;
            file.persist(store.path(LOCK))?;
        }
        Ok(())
    }
}

pub enum Source {
    Local(PathBuf),
    Git(PathBuf, String),
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "--no-replace-objects"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?;
    ensure!(result.status.success(), "git {} failed", args[0]);
    Ok(result.stdout)
}

fn is_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Input {
    pub fn local_root(&self, parent: &Path) -> Result<PathBuf> {
        let Self::Local { path } = self else {
            anyhow::bail!("expected local path")
        };
        ensure!(
            !path.is_empty() && Path::new(path).is_relative(),
            "expected relative source"
        );
        let mut root = parent.to_path_buf();
        for part in Path::new(path).components() {
            root.push(part);
            ensure!(
                root.symlink_metadata()?.is_dir(),
                "not a directory: {}",
                root.display()
            );
        }
        Ok(root.canonicalize()?)
    }

    pub fn open(&self, parent: &Path, pin: Option<&Pin>, command: &str) -> Result<Source> {
        if command != "update" {
            ensure!(
                pin.is_some_and(|p| p.source == *self),
                "missing or stale pin; run update"
            );
        }
        match self {
            Self::Local { .. } => Ok(Source::Local(self.local_root(parent)?)),
            Self::Git {
                git: url,
                reference,
            } => {
                ensure!(
                    ["https://", "ssh://", "file:///"]
                        .iter()
                        .any(|s| url.starts_with(s))
                        && !url.chars().any(char::is_control),
                    "expected HTTPS, SSH or local file URL"
                );
                ensure!(
                    !url.starts_with("https://")
                        || !url[8..].split('/').next().unwrap().contains('@'),
                    "use a credential helper, not HTTPS userinfo"
                );
                let cache = env::var_os("XDG_CACHE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
                    .context("no cache directory")?
                    .join("template-engine");
                ensure!(cache.is_absolute(), "expected absolute cache path");
                let repo = cache.join(digest(url.as_bytes()));
                let mut rev = if command == "update" {
                    let selector = reference.as_deref().unwrap_or("HEAD");
                    ensure!(
                        selector == "HEAD"
                            || is_sha(selector)
                            || ((selector.starts_with("refs/heads/")
                                || selector.starts_with("refs/tags/"))
                                && !selector.contains([':', '*'])
                                && !selector.chars().any(char::is_whitespace)),
                        "expected HEAD, a full branch/tag ref or commit SHA"
                    );
                    selector.to_owned()
                } else {
                    let sha = pin
                        .and_then(|p| p.rev.as_ref())
                        .context("missing Git revision")?;
                    ensure!(is_sha(sha), "invalid locked revision");
                    sha.clone()
                };
                if matches!(command, "fetch" | "update") {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(&cache)?;
                    if !repo.exists() {
                        let tmp = tempfile::tempdir_in(&cache)?;
                        git(tmp.path(), &["init", "--bare", "--quiet"])?;
                        fs::rename(tmp.path(), &repo)?;
                    }
                    let writer = fs::File::open(&repo)?;
                    writer.try_lock().context("Git cache in use; retry")?;
                    // A fresh run directory shares each moving ref across inventory updates.
                    let snapshot = if command == "update" {
                        env::var_os("TEMPLATE_ENGINE_RUN_DIR").map(|dir| {
                            PathBuf::from(dir).join(digest(format!("{url}\n{rev}").as_bytes()))
                        })
                    } else {
                        None
                    };
                    if let Some(path) = &snapshot {
                        ensure!(path.is_absolute(), "expected absolute run directory");
                        if path.try_exists()? {
                            rev = fs::read_to_string(path)?;
                            ensure!(is_sha(&rev), "invalid run snapshot");
                        }
                    }
                    git(
                        &repo,
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-recurse-submodules",
                            "--depth=1",
                            url,
                            &rev,
                        ],
                    )?;
                    if command == "update" {
                        rev = String::from_utf8(git(
                            &repo,
                            &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
                        )?)?
                        .trim()
                        .to_owned();
                        if let Some(path) = &snapshot {
                            if !path.try_exists()? {
                                fs::File::create_new(path)?.write_all(rev.as_bytes())?;
                            }
                        }
                    }
                }
                ensure!(repo.is_dir(), "missing Git input; run fetch");
                ensure!(
                    is_sha(&rev) && git(&repo, &["cat-file", "-t", &rev])? == b"commit\n",
                    "expected commit"
                );
                Ok(Source::Git(repo, rev))
            }
        }
    }
}

impl Source {
    pub fn location(&self, path: &str) -> String {
        match self {
            Source::Local(root) => root.join(path).display().to_string(),
            Source::Git(_, rev) => format!("{path} @ {rev}"),
        }
    }

    pub fn pin(&self, source: Input, files: BTreeMap<String, String>) -> Pin {
        let rev = match self {
            Self::Local(_) => None,
            Self::Git(_, rev) => Some(rev.clone()),
        };
        Pin { source, rev, files }
    }

    pub fn read(&self, file: &str) -> Result<Vec<u8>> {
        match self {
            Self::Local(root) => {
                read(root, file)?.with_context(|| format!("missing input file: {file}"))
            }
            Self::Git(repo, rev) => {
                let entry = git(
                    repo,
                    &["ls-tree", "-z", rev, "--", &format!(":(literal){file}")],
                )?;
                ensure!(
                    entry.starts_with(b"100644 blob ") || entry.starts_with(b"100755 blob "),
                    "expected regular Git file: {file}"
                );
                git(repo, &["cat-file", "blob", &format!("{rev}:{file}")])
            }
        }
    }
}
